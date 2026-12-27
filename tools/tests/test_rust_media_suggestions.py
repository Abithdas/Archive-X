"""Python's answers to GET /api/media/suggestions, which the Rust front door also gives.

`crates/ax-server/src/native_media_suggestions.rs` answers the route itself. Its end-to-end test (`native_route.rs`) loads the scene review's
rows (`crates/ax-server/tests/scene_review.sql`) and compares every answer (status and body) with `media_suggestions_expected.json`. This test
runs Python's own route over the same rows, behind Python's own `ContentFilterMiddleware`, in both modes, and checks that file still holds
Python's answers.

Run this file directly to write the file again after a deliberate change: python3 tools/tests/test_rust_media_suggestions.py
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
FIXTURE = TESTS / "scene_review.sql"
EXPECTED = TESTS / "media_suggestions_expected.json"

# Asked in both modes; the Rust test asks the same and compares status and body.
PATHS = [f"/api/media/suggestions?channel_id={c}&message_id={m}" for c, m in [
    ("-501", 101), ("-501", 102), ("-501", 103), ("-502", 104), ("-501", 105), ("-503", 106), ("-501", 107), ("-504", 108), ("-502", 109),
    ("-501", 110), ("-501", 111), ("-501", 112), ("-501", 113), ("-505", 114), ("-501", 116), ("-501", 117), ("-501", 999),
]] + [
    "/api/media/suggestions?channel_id=%20-501%20&message_id=101",
    "/api/media/suggestions?channel_id=-501&message_id=0",
    "/api/media/suggestions?channel_id=-501&message_id=-0",
    "/api/media/suggestions?channel_id=-501&message_id=",
    "/api/media/suggestions?channel_id=-501",
    "/api/media/suggestions?channel_id=%20&message_id=101",
    "/api/media/suggestions?message_id=101",
    "/api/media/suggestions",
    "/api/media/suggestions?channel_id=-501&message_id=abc",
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
    from telegram_archive.web.routes import SCENE_MATCH_FIELD_STATUS_CTE, _scene_match_review_unresolved_catalog
    from telegram_archive.web.routes_media import register_media_routes

    snapshot = json.loads((ROOT / "crates" / "ax-db" / "schema" / "schema.json").read_text(encoding="utf-8"))
    out: dict = {"sfw": {}, "nsfw": {}}
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "archive.db"
        plain = sqlite3.connect(path, check_same_thread=False)
        plain.row_factory = sqlite3.Row
        for table, cols in snapshot.items():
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

        given = dict(db=db, require_auth=lambda request: None, config=Config, SCENE_MATCH_FIELD_STATUS_CTE=SCENE_MATCH_FIELD_STATUS_CTE,
                     _scene_match_review_unresolved_catalog=_scene_match_review_unresolved_catalog)
        _register(register_media_routes, router, **given)
        app = FastAPI()
        app.include_router(router)
        with TestClient(ContentFilterMiddleware(app, db=db), raise_server_exceptions=False) as client:   # a 500 is an answer too: Rust leaves it to Python
            for mode in ("sfw", "nsfw"):
                plain.execute("UPDATE settings SET value=? WHERE key='content_mode'", (json.dumps(mode),))
                plain.commit()
                content_guard._cache.clear()
                for p in PATHS:
                    r = client.get(p)
                    out[mode][p] = [r.status_code, r.content.decode("utf-8")]
        plain.close()
        filtered.close()
    return out


def test_the_rust_answers_are_still_pythons():
    assert json.loads(EXPECTED.read_text(encoding="utf-8")) == _answers(), "run this file directly to write the new answers"


def test_the_modes_are_kept_apart():
    answers = _answers()
    adult = "/api/media/suggestions?channel_id=-502&message_id=104"
    assert answers["sfw"][adult] == [200, "[]"]
    assert answers["nsfw"][adult][0] == 200 and "Adult Scene" in answers["nsfw"][adult][1]
    safe = "/api/media/suggestions?channel_id=-501&message_id=101"
    assert answers["sfw"][safe][0] == 200 and "Scene One" in answers["sfw"][safe][1] and answers["nsfw"][safe] == [200, "[]"]


if __name__ == "__main__":
    EXPECTED.write_text(json.dumps(_answers(), indent=1, ensure_ascii=False) + "\n", encoding="utf-8")
    print("wrote", EXPECTED)
