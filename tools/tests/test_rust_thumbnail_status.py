"""Python's answers to GET /api/operations/thumbnails/status, which the Rust front door also gives (`crates/ax-server/src/native_operations.rs`).

Each scenario is a set of `jobs` rows. This test runs Python's own route over each, in both modes, and checks that
`crates/ax-server/tests/thumbnail_status_expected.json` (the rows and the answers) is still Python's; the Rust end-to-end test (`native_route.rs`)
loads the same rows and compares status and body.

Run this file directly to write the file again after a deliberate change: python3 tools/tests/test_rust_thumbnail_status.py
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
EXPECTED = ROOT / "crates" / "ax-server" / "tests" / "thumbnail_status_expected.json"

COLS = "id,job_type,status,completed,total,current_item,error,created_at,updated_at"


def job(id, status="RUNNING", completed=3, total=10, current="'Main Archive'", error="''", created="'2026-01-02'", job_type="'THUMBNAIL_INDEXER'"):
    return f"INSERT INTO jobs({COLS}) VALUES ({id},{job_type},'{status}',{completed},{total},{current},{error},{created},'t');"


SCENARIOS = [
    "",
    job("'j1'"),
    job("'j1'", status="QUEUED", completed="NULL", total="NULL", current="NULL", error="NULL"),
    job("'j1'", status="PAUSED", completed="2.9", total="-0.5", current="0", error="7"),
    job("'j1'", status="CANCEL_REQUESTED", completed="''", current="'Émile ☕'", error="'boom: \"x\"'"),
    job("'j1'", status="COMPLETED") + job("'j2'", status="FAILED"),
    job("'j1'", status="COMPLETED") + job("'j2'", status="RECOVERING", created="'2026-01-03'"),
    job("'j1'", created="'2026-01-05'") + job("'j2'", status="INTERRUPTED", created="'2026-01-04'"),
    job("'j2'", created="'2026-01-05'", current="'second'") + job("'j1'", created="'2026-01-05'", current="'first'"),
    job("'j1'", job_type="'THUMBNAILS'") + job("'j2'", job_type="'thumbnail_indexer'"),
    job("'j1'", status="PAUSING", created="NULL") + job("'j2'", created="'2026-01-01'"),
    job("42", completed="9223372036854775807", total="-3"),
    job("NULL"),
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
    from telegram_archive.web.routes_telegram import register_telegram_routes

    snapshot = json.loads((ROOT / "crates" / "ax-db" / "schema" / "schema.json").read_text(encoding="utf-8"))
    out: list = []
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "archive.db"
        plain = sqlite3.connect(path, check_same_thread=False)
        plain.row_factory = sqlite3.Row
        for table, cols in snapshot.items():
            if "_fts" in table:
                continue
            plain.execute(f'CREATE TABLE "{table}" ({", ".join(chr(34) + c["name"] + chr(34) + " " + c["type"] for c in cols)})')
        plain.execute("INSERT INTO settings(key,value) VALUES ('content_mode','\"sfw\"')")
        plain.commit()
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
            active_jobs = Database.active_jobs

            def _load_persistent_metadata_keys(self):
                pass

            @contextlib.contextmanager
            def reading(self):
                yield filtered if FILTER_ACTIVE.get() else plain

            @contextlib.contextmanager
            def reading_unfiltered(self):
                yield plain

            def log(self, *args, **kwargs):
                pass

        db = DB()
        router = APIRouter()

        class Config:
            DATA_DIR = CACHE_DIR = Path(tmp)

        _register(register_telegram_routes, router, db=db, require_auth=lambda request: None, config=Config)
        app = FastAPI()
        app.include_router(router)
        with TestClient(ContentFilterMiddleware(app, db=db)) as client:
            for sql in SCENARIOS:
                plain.execute("DELETE FROM jobs")
                plain.executescript(sql)
                answers = {}
                for mode in ("sfw", "nsfw"):
                    plain.execute("UPDATE settings SET value=? WHERE key='content_mode'", (json.dumps(mode),))
                    plain.commit()
                    content_guard._cache.clear()
                    r = client.get("/api/operations/thumbnails/status")
                    answers[mode] = [r.status_code, r.content.decode("utf-8")]
                out.append({"sql": sql, **answers})
        plain.close()
        filtered.close()
    return {"scenarios": out}


def test_the_rust_answers_are_still_pythons():
    assert json.loads(EXPECTED.read_text(encoding="utf-8")) == _answers(), "run this file directly to write the new answers"


def test_the_answers_cover_what_matters():
    got = [json.loads(s["sfw"][1]) for s in _answers()["scenarios"]]
    assert got[0] == {"running": False, "status": "idle", "id": None, "completed": 0, "total": 0, "current": "", "error": ""}
    assert got[3]["completed"] == 2 and got[3]["current"] == "0" and got[3]["error"] == "7"   # int() truncates; TEXT columns keep 0 as "0"
    assert got[5]["running"] is False and got[6]["status"] == "RECOVERING" and got[7]["id"] == "j2"  # history is never shown; the oldest first
    assert all(s["sfw"] == s["nsfw"] for s in _answers()["scenarios"])                                # jobs have no mode view


if __name__ == "__main__":
    EXPECTED.write_text(json.dumps(_answers(), indent=1, ensure_ascii=False) + "\n", encoding="utf-8")
    print("wrote", EXPECTED)
