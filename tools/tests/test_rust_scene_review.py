"""Python's answers to GET /api/metadata/scene-match-review, which the Rust front door also gives.

`crates/ax-server/src/native_scene_review.rs` answers the route itself. Its end-to-end test (`native_route.rs`) loads
`crates/ax-server/tests/scene_review.sql` and compares every answer with `scene_review_expected.json`. This test runs Python's own route
(the real handler, the real mode views of `core/content_mode.py`) over the same rows, in both modes, and checks that file still holds
Python's answers, so a change on the Python side cannot leave the Rust copy behind unnoticed.

Run this file directly to write the file again after a deliberate change: python3 tools/tests/test_rust_scene_review.py
"""
from __future__ import annotations

import contextlib
import json
import sqlite3
import sys
import tempfile
import threading
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
TESTS = ROOT / "crates" / "ax-server" / "tests"
FIXTURE = TESTS / "scene_review.sql"
EXPECTED = TESTS / "scene_review_expected.json"

# Each is asked in both modes; the Rust test asks the same and compares the bodies byte for byte.
QUERIES = [
    "",
    "limit=2&offset=1",
    "limit=abc&offset=x&unresolved_limit=zz&unresolved_offset=-",
    "limit=0&offset=-5&unresolved_limit=0&unresolved_offset=-3",
    "limit=9999&unresolved_limit=9999&offset=2000000&unresolved_offset=2000000",
    "limit=&offset=&unresolved_limit=&unresolved_offset=",
    "unresolved_limit=1&unresolved_offset=1",
    "unresolved_channel_id=-501",
    "unresolved_channel_id=%20-501%20&unresolved_missing_field=%20STUDIO%20",
    "unresolved_missing_field=performer",
    "unresolved_missing_field=nope",
    "unresolved_channel_id=-999",
    "other=1&limit=3",
]


def _answers() -> dict:
    sys.path.insert(0, str(ROOT))
    from fastapi import APIRouter, FastAPI
    from fastapi.testclient import TestClient

    from telegram_archive.core.content_mode import install_views
    from telegram_archive.web.routes import SCENE_MATCH_FIELD_STATUS_CTE, _scene_match_review_unresolved_catalog
    from telegram_archive.web.routes_media import register_media_routes

    snapshot = json.loads((ROOT / "crates" / "ax-db" / "schema" / "schema.json").read_text(encoding="utf-8"))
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

            @contextlib.contextmanager
            def reading(self):
                yield filtered

        router = APIRouter()
        register_media_routes(
            router, db=DB(), config=None, jobs=None, require_auth=lambda request: None,
            SCENE_MATCH_FIELD_STATUS_CTE=SCENE_MATCH_FIELD_STATUS_CTE, _queue_catalogue_caption_sync=None,
            _scene_match_review_unresolved_catalog=_scene_match_review_unresolved_catalog, _sync_catalogue_caption=None,
        )
        app = FastAPI()
        app.include_router(router)
        out: dict = {}
        with TestClient(app) as client:
            for mode in ("sfw", "nsfw"):
                plain.execute("UPDATE settings SET value=? WHERE key='content_mode'", (json.dumps(mode),))
                plain.commit()
                out[mode] = {}
                for q in QUERIES:
                    r = client.get("/api/metadata/scene-match-review" + (f"?{q}" if q else ""))
                    assert r.status_code == 200, (mode, q, r.text)
                    out[mode][q] = r.content.decode("utf-8")
        plain.close()
        filtered.close()
    return out


def test_the_rust_answers_are_still_pythons():
    assert json.loads(EXPECTED.read_text(encoding="utf-8")) == _answers(), "run this file directly to write the new answers"


def test_both_modes_have_rows_and_differ():
    answers = _answers()
    for mode in ("sfw", "nsfw"):
        body = json.loads(answers[mode][""])
        assert body["items"] and body["unresolved_items"] and body["unresolved_channels"], mode
    assert answers["sfw"][""] != answers["nsfw"][""]
    assert "Adult" not in answers["sfw"][""], "nothing of the other mode is shown in SFW"


if __name__ == "__main__":
    EXPECTED.write_text(json.dumps(_answers(), indent=1, ensure_ascii=False) + "\n", encoding="utf-8")
    print("wrote", EXPECTED)
