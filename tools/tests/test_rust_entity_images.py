"""Python's answers to GET /api/performers/{id}/image and /api/studios/{id}/image, which the Rust front door also gives
(`crates/ax-server/src/native_entity_images.rs`).

`crates/ax-server/tests/entity_images.sql` holds the performers, studios and their stored pictures; this test adds the smaller copies
`image_derivatives.derive` keeps on disk, runs Python's own routes behind its content filter in both modes, and checks that
`crates/ax-server/tests/entity_images_expected.json` (the copies and the answers) is still Python's. The Rust end-to-end test
(`native_route.rs`) loads the same rows and copies, and checks for each request whether the front door answers it and, when it does,
that it answers as Python did.

Run this file directly to write the file again after a deliberate change: python3 tools/tests/test_rust_entity_images.py
"""
from __future__ import annotations

import contextlib
import hashlib
import inspect
import json
import sqlite3
import sys
import tempfile
import threading
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
TESTS = ROOT / "crates" / "ax-server" / "tests"
EXPECTED = TESTS / "entity_images_expected.json"

P10 = bytes.fromhex("ffd8ff31302d6d6173746572")
S1 = bytes.fromhex("89504e47733161636d65")

# Smaller copies already made: (stored picture, width, extension, size). derive() takes one only when it is more than 64 bytes.
COPIES = [
    (P10, 240, "jpg", 100),
    (P10, 320, "jpg", 64),     # too small: the .png is taken
    (P10, 320, "png", 80),
    (P10, 480, "png", 30),     # too small, and no .jpg: Python makes one (here it cannot decode the bytes and sends the stored picture)
    (P10, 640, "jpg", 70),     # both usable: the .jpg is taken
    (P10, 640, "png", 90),
    (S1, 240, "jpg", 90),
]

# (request, Rust answers it in SFW, Rust answers it in NSFW). Every other mode's entity is hidden by the view, and goes to Python.
REQUESTS = [
    ("/api/performers/1/image", True, False),
    ("/api/performers/1/image?w=96", True, False),            # not an allowed width: the stored picture
    ("/api/performers/1/image?w=abc", False, False),          # int() spellings are Python's
    ("/api/performers/1/image?w=240&w=320", False, False),    # a repeated name
    ("/api/performers/2/image", False, True),                 # no URL: whatever is stored, typed image/jpeg
    ("/api/performers/3/image", True, False),                 # the URL is stripped before the compare
    ("/api/performers/4/image", True, False),                 # nothing stored and no URL: the 404
    ("/api/performers/5/image", False, False),                # a URL but nothing stored: Python looks on disk
    ("/api/performers/6/image", False, False),                # stored for another URL
    ("/api/performers/7/image", True, False),                 # stored bytes that are empty, no URL: the 404
    ("/api/performers/8/image", False, False),                # a text type: Starlette adds a charset
    ("/api/performers/9/image", False, False),                # stored text, not bytes
    ("/api/performers/10/image", True, False),                # an empty type: image/jpeg
    ("/api/performers/10/image?w=240", True, False),
    ("/api/performers/10/image?v=x&w=0240", True, False),
    ("/api/performers/10/image?w=320", True, False),
    ("/api/performers/10/image?w=480", False, False),
    ("/api/performers/10/image?w=640", True, False),
    ("/api/performers/10/image?w=", True, False),
    ("/api/performers/11/image", False, True),                # no rating counts as NSFW
    ("/api/performers/12/image?w=240", False, False),         # no copy yet
    ("/api/performers/13/image", True, False),
    ("/api/performers/999/image", False, False),
    ("/api/studios/1/image", True, False),
    ("/api/studios/1/image?w=240", True, False),
    ("/api/studios/2/image", False, True),
    ("/api/studios/3/image", False, False),                   # nothing stored: a studio tries its providers
    ("/api/studios/4/image", False, False),
    ("/api/studios/5/image", True, False),
]


def copy_path(master: bytes, width: int, ext: str) -> str:
    digest = hashlib.sha1(master).hexdigest()
    return f"image_derivatives/{digest[:2]}/{digest}.w{width}.{ext}"


def copy_bytes(width: int, ext: str, size: int) -> bytes:
    return (f"{ext}-{width}-copy:".encode() * size)[:size]


def _register(register, router, **given):
    names = [n for n in inspect.signature(register).parameters if n != "router"]
    register(router, **{n: given.get(n) for n in names})


def _answers() -> dict:
    sys.path.insert(0, str(ROOT))
    from fastapi import APIRouter, FastAPI
    from fastapi.testclient import TestClient

    from telegram_archive import config
    from telegram_archive.app import ContentFilterMiddleware
    from telegram_archive.core import content_guard
    from telegram_archive.core.content_mode import FILTER_ACTIVE, install_views
    from telegram_archive.core.database import Database
    from telegram_archive.web.routes_entity_pages import register_entity_page_routes

    snapshot = json.loads((ROOT / "crates" / "ax-db" / "schema" / "schema.json").read_text(encoding="utf-8"))
    files = {copy_path(m, w, e): copy_bytes(w, e, n).hex() for m, w, e, n in COPIES}
    out: list = []
    saved_cache = config.CACHE_DIR
    with tempfile.TemporaryDirectory() as tmp:
        cache = Path(tmp) / "cache"
        for rel, data in files.items():
            (cache / rel).parent.mkdir(parents=True, exist_ok=True)
            (cache / rel).write_bytes(bytes.fromhex(data))
        config.CACHE_DIR = cache
        path = Path(tmp) / "archive.db"
        plain = sqlite3.connect(path, check_same_thread=False)
        plain.row_factory = sqlite3.Row
        for table, cols in snapshot.items():
            if "_fts" in table:
                continue
            plain.execute(f'CREATE TABLE "{table}" ({", ".join(chr(34) + c["name"] + chr(34) + " " + c["type"] for c in cols)})')
        plain.execute("INSERT INTO settings(key,value) VALUES ('content_mode','\"sfw\"')")
        plain.executescript((TESTS / "entity_images.sql").read_text(encoding="utf-8"))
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
        _register(register_entity_page_routes, router, db=db, require_auth=lambda request: None, _provider_page_url=lambda *a, **k: "",
                  tag_taxonomy_cache={})
        app = FastAPI()
        app.include_router(router)
        try:
            with TestClient(ContentFilterMiddleware(app, db=db), raise_server_exceptions=False) as client:
                for request, rust_sfw, rust_nsfw in REQUESTS:
                    answers = {}
                    for mode, rust in (("sfw", rust_sfw), ("nsfw", rust_nsfw)):
                        plain.execute("UPDATE settings SET value=? WHERE key='content_mode'", (json.dumps(mode),))
                        plain.commit()
                        content_guard._cache.clear()
                        r = client.get(request)
                        answers[mode] = {"rust": rust, "status": r.status_code, "type": r.headers.get("content-type"),
                                         "cache": r.headers.get("cache-control"), "body": r.content.hex()}
                    out.append({"request": request, **answers})
            # Python makes no copy for any of these requests (none of the stored bytes decode), so the folder is as it was.
            made = sorted(str(p.relative_to(cache)).replace("\\", "/") for p in cache.rglob("*") if p.is_file())
            assert made == sorted(files), made
        finally:
            config.CACHE_DIR = saved_cache
            plain.close()
            filtered.close()
    return {"copies": files, "requests": out}


def test_the_rust_answers_are_still_pythons():
    assert json.loads(EXPECTED.read_text(encoding="utf-8")) == _answers(), "run this file directly to write the new answers"


def test_the_answers_cover_what_matters():
    got = {a["request"]: a for a in _answers()["requests"]}
    body = lambda req, mode="sfw": bytes.fromhex(got[req][mode]["body"])
    assert body("/api/performers/1/image") == bytes.fromhex("89504e470d0a1a0a6f6e65") and got["/api/performers/1/image"]["sfw"]["type"] == "image/png"
    assert body("/api/performers/10/image?w=240") == copy_bytes(240, "jpg", 100)
    assert body("/api/performers/10/image?w=320") == copy_bytes(320, "png", 80) and got["/api/performers/10/image?w=320"]["sfw"]["type"] == "image/png"
    assert body("/api/performers/10/image?w=640") == copy_bytes(640, "jpg", 70)
    assert body("/api/performers/10/image?w=480") == P10                          # no usable copy: the stored picture
    assert got["/api/performers/4/image"]["sfw"]["status"] == 404
    assert got["/api/performers/2/image"]["nsfw"]["type"] == "image/jpeg" and got["/api/performers/2/image"]["sfw"]["status"] == 404
    assert got["/api/performers/8/image"]["sfw"]["type"] == "text/plain; charset=utf-8"
    assert got["/api/studios/1/image"]["sfw"]["cache"] == "private,no-cache,must-revalidate"
    assert got["/api/performers/1/image"]["sfw"]["cache"] == "public,max-age=86400"
    # SFW never shows an NSFW picture, and NSFW never an SFW one
    assert got["/api/performers/1/image"]["nsfw"]["status"] == 404 and got["/api/studios/2/image"]["sfw"]["status"] == 404


if __name__ == "__main__":
    EXPECTED.write_text(json.dumps(_answers(), indent=1, ensure_ascii=False) + "\n", encoding="utf-8")
    print("wrote", EXPECTED)
