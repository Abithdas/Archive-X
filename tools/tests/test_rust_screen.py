"""Python's answers to GET /api/screen/of-media, /api/screen/calendar.ics and /api/screen/review, which the Rust front door also gives.

`crates/ax-server/src/native_screen.rs` answers these routes itself. Its end-to-end test (`native_route.rs`) loads `crates/ax-server/tests/screen.sql`
and compares every answer (status, type, attachment name and body) with `screen_expected.json`. This test runs Python's own routes over the same
rows, behind Python's own `ContentFilterMiddleware` (which gives a library request the mode's `media` view), in both modes, and checks that file
still holds Python's answers. The fixture's air dates are relative to today, so each of those days is written `<D+n>` in the file.

Run this file directly to write the file again after a deliberate change: python3 tools/tests/test_rust_screen.py
"""
from __future__ import annotations

import inspect
import contextlib
import json
import sqlite3
import sys
import tempfile
import threading
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
TESTS = ROOT / "crates" / "ax-server" / "tests"
FIXTURE = TESTS / "screen.sql"
EXPECTED = TESTS / "screen_expected.json"

# The days the fixture's episodes air on, relative to today (the Rust test writes them the same way).
OFFSETS = [-1, 0, 1, 2, 3, 4, 5, 6, 10, 20, 30, 60, 91, 200, 366]

# Asked in both modes; the Rust test asks the same and compares.
PATHS = [
    "/api/screen/of-media?ids=1,2,3,4,5,6,7,8,99",
    "/api/screen/of-media?ids=%201,%202%20,x,,3,3,007,-1,0,1.5",
    "/api/screen/of-media?ids=7,8",
    "/api/screen/of-media?ids=13,14,11,12",
    "/api/screen/of-media?ids=8,3,2",
    "/api/screen/of-media?ids=5,4",
    "/api/screen/of-media?ids=",
    "/api/screen/of-media",
    "/api/screen/of-media?ids=abc",
    "/api/screen/calendar.ics",
    "/api/screen/calendar.ics?days=1",
    "/api/screen/calendar.ics?days=0",
    "/api/screen/calendar.ics?days=-3",
    "/api/screen/calendar.ics?days=4",
    "/api/screen/calendar.ics?days=30",
    "/api/screen/calendar.ics?days=90",
    "/api/screen/calendar.ics?days=91",
    "/api/screen/calendar.ics?days=365",
    "/api/screen/calendar.ics?days=4000",
    "/api/screen/calendar.ics?days=007",
    "/api/screen/review",
]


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
    from telegram_archive.web.routes_screen import register_screen_routes

    snapshot = json.loads((ROOT / "crates" / "ax-db" / "schema" / "schema.json").read_text(encoding="utf-8"))
    out: dict = {"sfw": {}, "nsfw": {}}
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
        days = {plain.execute("SELECT strftime('%Y%m%d','now',?)", (f"{n:+d} day",)).fetchone()[0]: f"<D{n:+d}>" for n in OFFSETS}
        filtered = sqlite3.connect(path, check_same_thread=False)
        filtered.row_factory = sqlite3.Row
        install_views(filtered)

        class DB:
            lock = threading.RLock()
            conn = plain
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
        _register(register_screen_routes, router, db=db, require_auth=lambda request: None)
        app = FastAPI()
        app.include_router(router)
        with TestClient(ContentFilterMiddleware(app, db=db)) as client:
            for mode in ("sfw", "nsfw"):
                plain.execute("UPDATE settings SET value=? WHERE key='content_mode'", (json.dumps(mode),))
                plain.commit()
                content_guard._cache.clear()
                for p in PATHS:
                    r = client.get(p)
                    text = r.content.decode("utf-8")
                    for day, token in days.items():
                        text = text.replace(day, token)
                    out[mode][p] = [r.status_code, r.headers.get("content-type", ""), r.headers.get("content-disposition", ""), text]
        plain.close()
        filtered.close()
    return out


def test_the_rust_answers_are_still_pythons():
    assert json.loads(EXPECTED.read_text(encoding="utf-8")) == _answers(), "run this file directly to write the new answers"


def test_the_modes_are_kept_apart():
    answers = _answers()
    of = {m: json.loads(answers[m]["/api/screen/of-media?ids=1,2,3,4,5,6,7,8,99"][3]) for m in ("sfw", "nsfw")}
    # sorted by the lower-cased title, None as "none"; Alpha and alpha keep the order the rows came in
    assert [t["title"] for t in of["sfw"]["titles"]] == ["Alpha", "alpha", "breaking Bad", None, "The Matrix"] and of["sfw"]["loose"] == [7, 8, 99]
    assert [(t["title"], t["videos"]) for t in of["nsfw"]["titles"]] == [("Adult Show", 1), ("breaking Bad", 1)]   # an SFW show named only for the NSFW copy
    cal = {m: answers[m]["/api/screen/calendar.ics"][3] for m in ("sfw", "nsfw")}
    assert "Adult" not in cal["sfw"] and "SUMMARY:Adult Show S1E1" in cal["nsfw"] and "Too far" not in cal["sfw"] and "Past" not in cal["sfw"]
    assert all(len(line.encode()) <= 75 for line in cal["sfw"].split("\r\n"))
    review = {m: [i["id"] for i in json.loads(answers[m]["/api/screen/review"][3])["items"]] for m in ("sfw", "nsfw")}
    assert review == {"sfw": [18, 16, 22, 20, 19, 17, 23], "nsfw": [25]}   # REVIEW before UNMATCHED, then by file name (NULL first)


if __name__ == "__main__":
    EXPECTED.write_text(json.dumps(_answers(), indent=1, ensure_ascii=False) + "\n", encoding="utf-8")
    print("wrote", EXPECTED)
