"""Python's answers to GET /api/telegram/channel-marks, /api/channels/{id}/edit, /api/local-folders/settings and /api/media/snapshot-suggestions,
which the Rust front door also gives.

`crates/ax-server/src/native_marks.rs` answers these routes itself. Its end-to-end test (`native_route.rs`) loads `crates/ax-server/tests/marks.sql`
and compares every answer (status and body) with `marks_expected.json`. This test runs Python's own routes over the same rows, behind Python's own
`ContentFilterMiddleware` (which decides whether a request reads the mode's views or the real tables, and answers a link to the other mode's item
"Not found"), in both modes, and checks that file still holds Python's answers.

Run this file directly to write the file again after a deliberate change: python3 tools/tests/test_rust_marks.py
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
FIXTURE = TESTS / "marks.sql"
EXPECTED = TESTS / "marks_expected.json"

# Asked in both modes; the Rust test asks the same and compares status and body.
PATHS = [
    "/api/telegram/channel-marks",
    "/api/channels/-701/edit",
    "/api/channels/-702/edit",
    "/api/channels/-703/edit",
    "/api/channels/-705/edit",
    "/api/channels/-799/edit",
    "/api/local-folders/settings",
    "/api/media/snapshot-suggestions?channel_id=-702&message_id=201",
    "/api/media/snapshot-suggestions?channel_id=%20-702%20&message_id=201",
    "/api/media/snapshot-suggestions?channel_id=-701&message_id=202",
    "/api/media/snapshot-suggestions?channel_id=-701&message_id=203",
    "/api/media/snapshot-suggestions?channel_id=-702&message_id=999",
    "/api/media/snapshot-suggestions?message_id=201",
    "/api/media/snapshot-suggestions?channel_id=-702&message_id=-0",
    "/api/media/snapshot-suggestions",
    "/api/media/snapshot-suggestions?channel_id=-702&message_id=0",
    "/api/media/snapshot-suggestions?channel_id=-702",
    "/api/media/snapshot-suggestions?channel_id=-702&message_id=205",
]

# The `local_prepare_workers` setting, as the SQL literal stored (None: no row); each is asked in SFW.
WORKERS = [None, "'3'", "'\"3\"'", "'0'", "'\"0\"'", "'9'", "'-2'", "'\"abc\"'", "'true'", "'false'", "'null'", "'[]'", "'[1]'", "'{\"a\": 1}'",
           "'not json'", "'007'", "'02'", "'\"\"'", "''", "NULL", "3", "0", "'18446744073709551615'"]


def _register(register, router, **given):
    names = [n for n in inspect.signature(register).parameters if n != "router"]
    register(router, **{n: given.get(n) for n in names})


def _answers() -> dict:
    sys.path.insert(0, str(ROOT))
    from fastapi import APIRouter, FastAPI
    from fastapi.testclient import TestClient

    from telegram_archive.app import ContentFilterMiddleware
    from telegram_archive.core import content_guard
    from telegram_archive.core.content_mode import FILTER_ACTIVE, install_views
    from telegram_archive.core.database import Database
    from telegram_archive.web.routes_content import register_content_routes
    from telegram_archive.web.routes_local import register_local_routes
    from telegram_archive.web.routes_media import register_media_routes
    from telegram_archive.web.routes_telegram import register_telegram_routes

    snapshot = json.loads((ROOT / "crates" / "ax-db" / "schema" / "schema.json").read_text(encoding="utf-8"))
    out: dict = {"sfw": {}, "nsfw": {}, "workers": {}}
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "archive.db"
        plain = sqlite3.connect(path, check_same_thread=False)
        plain.row_factory = sqlite3.Row
        for table, cols in snapshot.items():
            if "_fts" in table:
                continue
            plain.execute(f'CREATE TABLE "{table}" ({", ".join(chr(34) + c["name"] + chr(34) + " " + c["type"] for c in cols)})')
        for view in ("archive_x_published_media", "archive_x_catalogued_media", "archive_x_library_media"):
            plain.execute(f"CREATE VIEW {view} AS SELECT * FROM media")
        plain.executescript(FIXTURE.read_text(encoding="utf-8"))
        plain.commit()
        filtered = sqlite3.connect(path, check_same_thread=False)
        filtered.row_factory = sqlite3.Row
        install_views(filtered)

        class DB:
            lock = threading.RLock()
            conn = plain   # the writer's connection: no mode views, as in Python's Database
            _PERSISTENT_METADATA_KEYS = Database._PERSISTENT_METADATA_KEYS
            setting = Database.setting
            _setting_one = Database._setting_one
            plain_setting = Database.plain_setting

            def _load_persistent_metadata_keys(self):
                pass

            @contextlib.contextmanager
            def reading(self):
                yield filtered if FILTER_ACTIVE.get() else plain   # as Database.reading: the views only for library requests

            def log(self, *args, **kwargs):
                pass

        db = DB()
        router = APIRouter()
        class Config:   # the folders some routes of these modules keep files in; none is used by the routes asked here
            DATA_DIR = CACHE_DIR = Path(tmp)

        given = dict(db=db, require_auth=lambda request: None, config=Config)
        _register(register_content_routes, router, **given)
        _register(register_telegram_routes, router, **given)
        _register(register_local_routes, router, **given)
        _register(register_media_routes, router, **given)
        app = FastAPI()
        app.include_router(router)
        with TestClient(ContentFilterMiddleware(app, db=db)) as client:
            for mode in ("sfw", "nsfw"):
                plain.execute("UPDATE settings SET value=? WHERE key='content_mode'", (json.dumps(mode),))
                plain.commit()
                content_guard._cache.clear()
                for p in PATHS:
                    r = client.get(p)
                    out[mode][p] = [r.status_code, r.content.decode("utf-8")]
            plain.execute("UPDATE settings SET value='\"sfw\"' WHERE key='content_mode'")
            for literal in WORKERS:
                plain.execute("DELETE FROM settings WHERE key='local_prepare_workers'")
                if literal is not None:
                    plain.execute(f"INSERT INTO settings(key,value) VALUES ('local_prepare_workers',{literal})")
                plain.commit()
                r = client.get("/api/local-folders/settings")
                out["workers"][str(literal)] = [r.status_code, r.content.decode("utf-8")]
        plain.close()
        filtered.close()
    return out


def test_the_rust_answers_are_still_pythons():
    assert json.loads(EXPECTED.read_text(encoding="utf-8")) == _answers(), "run this file directly to write the new answers"


def test_the_modes_are_kept_apart():
    answers = _answers()
    marks = {m: json.loads(answers[m]["/api/telegram/channel-marks"][1]) for m in ("sfw", "nsfw")}
    assert "Adult Chan" not in answers["sfw"]["/api/telegram/channel-marks"][1] and marks["sfw"]["hidden"] == 3
    assert marks["nsfw"]["hidden"] == 0 and len(marks["nsfw"]["channels"]) == 8
    assert answers["sfw"]["/api/channels/-702/edit"] == [404, '{"detail":"Not found"}']
    assert answers["nsfw"]["/api/channels/-702/edit"][0] == 200
    q = "/api/media/snapshot-suggestions?channel_id=-702&message_id=201"
    assert json.loads(answers["sfw"][q][1]) == {"suggestions": []} and json.loads(answers["nsfw"][q][1])["suggestions"]


if __name__ == "__main__":
    EXPECTED.write_text(json.dumps(_answers(), indent=1, ensure_ascii=False) + "\n", encoding="utf-8")
    print("wrote", EXPECTED)
