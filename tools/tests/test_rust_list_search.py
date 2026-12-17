"""Python's answers to the `q` searches of GET /api/library, /api/performers, /api/studios and /api/tags, which the Rust front door also gives.

`crates/ax-server/src/native.rs` and `native_library.rs` answer these routes themselves. Their end-to-end test (`native_route.rs`) loads
`crates/ax-server/tests/list_search.sql` and compares every answer with `list_search_expected.json`. This test runs Python's own routes (the
real handlers, the real mode views of `core/content_mode.py`) over the same rows, in both modes, with the full-text tables and without one of
them (Python's `fts_available` false, the Rust side's four-table check failing), and checks that file still holds Python's answers.

Run this file directly to write the file again after a deliberate change: python3 tools/tests/test_rust_list_search.py
"""
from __future__ import annotations

import contextlib
import inspect
import json
import sqlite3
import sys
import tempfile
import threading
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
TESTS = ROOT / "crates" / "ax-server" / "tests"
FIXTURE = TESTS / "list_search.sql"
EXPECTED = TESTS / "list_search_expected.json"

# Each is asked in both modes, with and without the full-text index; the Rust test asks the same and compares the bodies byte for byte.
QUERIES = [
    "/api/library?q=beach",
    "/api/library?q=each",
    "/api/library?q=walk",
    "/api/library?q=Beach%20Day",
    "/api/library?q=ava",
    "/api/library?q=sun",
    "/api/library?q=outdoor",
    "/api/library?q=caf",
    "/api/library?q=caf%C3%A9",
    "/api/library?q=%25",
    "/api/library?q=100%25",
    "/api/library?q=zzzz-no-match",
    "/api/library?q=%20%20beach%20&sort=name_asc&per=1&page=1",
    "/api/library?q=night&channels=-602",
    "/api/library?q=moon&studio=Moon",
    "/api/library?q=%D0%B6",
    "/api/library?q=a%20b%20c%20d%20e%20f%20g%20h%20beach",
    "/api/library?q=%20",
    "/api/performers?q=Ava",
    "/api/performers?q=ava",
    "/api/performers?q=ava&brief=1",
    "/api/performers?q=Bulk",
    "/api/performers?q=zzz-no-match",
    "/api/performers?q=avalon",
    "/api/performers?q=stone&limit=1",
    "/api/performers?q=zoe",
    "/api/performers?q=Zo%C3%AB",
    "/api/performers?q=ZO%C3%8B",
    "/api/performers?q=R%20B",
    "/api/performers?q=ray%20ban",
    "/api/performers?q=rayban",
    "/api/performers?q=-",
    "/api/performers?q=Unknown",
    "/api/performers?q=%20&limit=3",
    "/api/performers?q=lee",
    "/api/studios?q=sun",
    "/api/studios?q=SUN&brief=1",
    "/api/studios?q=limited",
    "/api/studios?q=creme",
    "/api/studios?q=Cr%C3%A8me",
    "/api/studios?q=CR%C3%88ME",
    "/api/studios?q=unknown",
    "/api/studios?q=zzz",
    "/api/studios?q=sun&limit=1",
    "/api/studios?q=%25",
    "/api/tags?q=out",
    "/api/tags?q=door",
    "/api/tags?q=c",
    "/api/tags?q=outdoor&brief=1",
    "/api/tags?q=caf",
    "/api/tags?q=caf%C3%A9",
    "/api/tags?q=100%25",
    "/api/tags?q=%25",
    "/api/tags?q=unused",
    "/api/tags?q=zzz",
    "/api/tags?q=%20%20",
]


def _register(register, router, **given):
    """Call a route registration with what these routes use; every other argument is None (only other routes read them)."""
    names = [n for n in inspect.signature(register).parameters if n != "router"]
    register(router, **{n: given.get(n) for n in names})


def _answers() -> dict:
    sys.path.insert(0, str(ROOT))
    from fastapi import APIRouter, FastAPI
    from fastapi.testclient import TestClient

    from telegram_archive.core import list_cache
    from telegram_archive.core.content_mode import install_views
    from telegram_archive.web.routes import fts_prefix_query
    from telegram_archive.web.routes_entity_pages import register_entity_page_routes
    from telegram_archive.web.routes_media import register_media_routes
    from telegram_archive.web.routes_settings import register_settings_routes
    from telegram_archive.web.routes_tags_logs import register_tags_logs_routes

    snapshot = json.loads((ROOT / "crates" / "ax-db" / "schema" / "schema.json").read_text(encoding="utf-8"))
    out: dict = {}
    for index in ("fts", "like"):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "archive.db"
            plain = sqlite3.connect(path, check_same_thread=False)
            plain.row_factory = sqlite3.Row
            for table, cols in snapshot.items():
                if "_fts" in table:
                    continue   # the full-text tables are virtual: the fixture makes them
                plain.execute(f'CREATE TABLE "{table}" ({", ".join(chr(34) + c["name"] + chr(34) + " " + c["type"] for c in cols)})')
            for view in ("archive_x_published_media", "archive_x_catalogued_media", "archive_x_library_media"):
                plain.execute(f"CREATE VIEW {view} AS SELECT * FROM media")
            plain.executescript(FIXTURE.read_text(encoding="utf-8"))
            if index == "like":
                plain.execute("DROP TABLE studio_fts")
            plain.commit()
            filtered = sqlite3.connect(path, check_same_thread=False)
            filtered.row_factory = sqlite3.Row
            install_views(filtered)

            class DB:
                lock = threading.RLock()
                conn = plain   # the writer's connection: no mode views, as in Python's Database
                fts_available = index == "fts"
                _norm_search = staticmethod(__import__("telegram_archive.core.database", fromlist=["Database"]).Database._norm_search)

                @contextlib.contextmanager
                def reading(self):
                    yield filtered

                def setting(self, key, default=None):
                    row = plain.execute("SELECT value FROM settings WHERE key=?", (key,)).fetchone()
                    return json.loads(row[0]) if row else default

            db = DB()
            router = APIRouter()
            auth = dict(db=db, require_auth=lambda request: None, fts_prefix_query=fts_prefix_query)
            _register(register_settings_routes, router, **auth)
            _register(register_media_routes, router, **auth)
            _register(register_entity_page_routes, router, **auth)
            _register(register_tags_logs_routes, router, **auth)
            app = FastAPI()
            app.include_router(router)
            out[index] = {}
            with TestClient(app) as client:
                for mode in ("sfw", "nsfw"):
                    plain.execute("UPDATE settings SET value=? WHERE key='content_mode'", (json.dumps(mode),))
                    plain.commit()
                    list_cache.clear()
                    out[index][mode] = {}
                    for q in QUERIES:
                        r = client.get(q)
                        assert r.status_code == 200, (index, mode, q, r.text)
                        out[index][mode][q] = r.content.decode("utf-8")
            plain.close()
            filtered.close()
    return out


def test_the_rust_answers_are_still_pythons():
    assert json.loads(EXPECTED.read_text(encoding="utf-8")) == _answers(), "run this file directly to write the new answers"


def test_the_searches_find_rows_and_keep_to_the_mode():
    answers = _answers()
    for index in ("fts", "like"):
        sfw, nsfw = answers[index]["sfw"], answers[index]["nsfw"]
        assert json.loads(sfw["/api/library?q=beach"])["total"] == 1 and json.loads(nsfw["/api/library?q=beach"])["total"] == 1
        assert "Adult" not in sfw["/api/library?q=beach"] and "Bulk" not in sfw["/api/performers?q=Ava"]
        assert json.loads(sfw["/api/performers?q=Ava"]) and json.loads(sfw["/api/studios?q=sun"]) and json.loads(sfw["/api/tags?q=out"])
        assert sfw["/api/tags?q=out"] != nsfw["/api/tags?q=out"]
    # the index finds word beginnings, LIKE any part of the text, so both ways are really compared
    for q in ("/api/library?q=each", "/api/tags?q=door"):
        assert answers["fts"]["sfw"][q] != answers["like"]["sfw"][q], q
    assert json.loads(answers["fts"]["sfw"]["/api/performers?q=R%20B"]) and json.loads(answers["like"]["sfw"]["/api/performers?q=R%20B"]) == []
    names = [p["name"] for p in json.loads(answers["fts"]["sfw"]["/api/performers?q=ava"])]
    assert names[:2] == ["Ava Stone", "Abe Ava"], "a name that starts with the text comes first"
    assert answers["fts"]["nsfw"]["/api/library?q=sun"] != answers["like"]["nsfw"]["/api/library?q=sun"]


if __name__ == "__main__":
    EXPECTED.write_text(json.dumps(_answers(), indent=1, ensure_ascii=False) + "\n", encoding="utf-8")
    print("wrote", EXPECTED)
