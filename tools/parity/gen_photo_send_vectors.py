"""Record the photo upload job (`engines/photo_uploader.py`, `run`) for `ax_telegram::photo_upload::run_photo_upload`.

Each case is a folder of photos and a destination channel on the fake Telegram (`tools/tests/fake_telegram.py`), with the job's settings and
saved state, and what the app answers (the folder check, the photo cache, the source's delete, the fingerprint of a file at its n-th read,
the job's checkpoint). It records what the job returns or raises, every log, progress report, saved state and job result in order, the
Photos library's rows, the destination's messages and the files left.

A photo whose bytes are a fake document's (`document_bytes`) reads back as that document, so a send, a saved delivery or a document in the
destination's history verifies; any other bytes do not. `client.download_media`, which the fake has not got, reads the document a whole MiB
a request through its `iter_download`.

`crates/ax-telegram/tests/photo_send.rs` replays them.

    python tools/parity/gen_photo_send_vectors.py            # rewrite the cases
    python tools/parity/gen_photo_send_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import contextlib
import copy
import hashlib
import json
import os
import sqlite3
import sys
import tempfile
import threading
import time
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools" / "tests"))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "photo_send_cases.json"

from fake_telegram import ONE_MIB, FakeTelegram, document_bytes, marked  # noqa: E402

from telegram_archive.core import job_results  # noqa: E402
from telegram_archive.engines import photo_cache, uploader  # noqa: E402
from telegram_archive.engines import photo_uploader as pu  # noqa: E402
from telegram_archive.jobs.context import JobCancelled, JobSkipped  # noqa: E402

DST = -1001000000020
MTIME_NS = 1_700_000_000_123_456_789
NOW = "2026-01-02T03:04:05+00:00"
WALL = 1_700_000_100.75
SIZE = 3000
LONG = "IMG_20240101_123456.jpg"

SCHEMA = """CREATE TABLE photo_library_items (
    id INTEGER PRIMARY KEY AUTOINCREMENT, channel_id TEXT NOT NULL, message_id INTEGER NOT NULL, filename TEXT NOT NULL DEFAULT '',
    caption TEXT NOT NULL DEFAULT '', mime_type TEXT NOT NULL DEFAULT 'image/jpeg', size INTEGER NOT NULL DEFAULT 0,
    width INTEGER NOT NULL DEFAULT 0, height INTEGER NOT NULL DEFAULT 0, message_date TEXT,
    source_kind TEXT NOT NULL DEFAULT 'channel_scan', content_hash TEXT NOT NULL DEFAULT '', local_path TEXT NOT NULL DEFAULT '',
    local_sha256 TEXT NOT NULL DEFAULT '', cached_at TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL, UNIQUE(channel_id, message_id))"""
COLUMNS = ("channel_id", "message_id", "filename", "caption", "mime_type", "size", "width", "height", "message_date", "source_kind",
           "content_hash", "local_path", "local_sha256", "cached_at", "created_at", "updated_at")


def doc(name: str, doc_id: int, size: int = SIZE) -> dict:
    """A photo whose bytes are fake document `doc_id`'s."""
    return {"name": name, "doc": doc_id, "size": size}


def other(name: str, size: int = SIZE) -> dict:
    """A photo of bytes no document has."""
    return {"name": name, "size": size}


def held(mid: int, doc_id: int, name: str, size: int = SIZE) -> dict:
    return {"id": mid, "text": "", "document": {"id": doc_id, "name": name, "mime": "image/jpeg", "size": size}}


def saved(mid: int, doc_id: int, name: str = "a.jpg", **more) -> dict:
    return {"message_id": mid, "document_id": str(doc_id), "filename": name, "size": SIZE, "sha256": "{sha:" + name + "}", "mtime_ns": MTIME_NS,
            "sent_at": 1, **more}


A = [doc("a.jpg", 90000)]
CASES = [
    {"label": "one photo sent, verified and deleted", "files": A},
    {"label": "two photos sent", "files": [doc("a.jpg", 90000), doc("b.png", 90001)]},
    {"label": "a photo of three MiB", "files": [doc("a.jpg", 90000, 3 * ONE_MIB + 5)]},
    {"label": "kept by the setting", "files": A, "cfg": {"delete_local_after_delivery": False}},
    {"label": "kept by the setting, its bytes not read back", "files": [other("a.jpg")], "cfg": {"delete_local_after_delivery": 0}},
    {"label": "bytes that do not match", "files": [other("a.jpg")]},
    {"label": "no folder", "files": A, "cfg": {"folder": " "}},
    {"label": "a folder that is not there", "files": A, "cfg": {"folder": "{folder}/nope"}},
    {"label": "a folder that is a file", "files": A, "cfg": {"folder": "{folder}/a.jpg"}},
    {"label": "a folder the app refuses", "files": A, "invalid": "That folder belongs to Archive X."},
    {"label": "no destination", "files": A, "cfg": {"destination_channel": ""}},
    {"label": "the destination of the job", "files": A, "cfg": {"destination_channel": None}, "job_destination": str(DST)},
    {"label": "not connected", "files": A, "disconnected": True},
    {"label": "a destination Telegram has not got", "files": A, "cfg": {"destination_channel": "-1009999999999"}},
    {"label": "a destination by name", "files": A, "cfg": {"destination_channel": "@photos"}},
    {"label": "no photos", "files": [other("notes.txt")]},
    {"label": "no photos here, one in a subfolder", "files": [other("notes.txt"), other("sub/x.jpg")]},
    {"label": "no photos anywhere, subfolders included", "files": [other("notes.txt")], "cfg": {"include_subfolders": True}},
    {"label": "a subfolder left out", "files": [doc("a.jpg", 90000), other("sub/b.jpg")]},
    {"label": "subfolders included", "files": [doc("a.jpg", 90000), doc("sub/b.jpg", 90001)], "cfg": {"include_subfolders": True}},
    {"label": "settings that are not JSON", "files": A, "detail": "{"},
    {"label": "settings that are a list", "files": A, "detail": "[1]"},
    {"label": "a saved verification read again", "files": [doc("a.jpg", 5001)], "history": [held(5, 5001, "a.jpg")],
     "state": {"verified": {"{key:a.jpg}": saved(5, 5001)}}},
    {"label": "a saved verification read again, kept", "files": [doc("a.jpg", 5001)], "history": [held(5, 5001, "a.jpg")],
     "cfg": {"delete_local_after_delivery": False}, "state": {"verified": {"{key:a.jpg}": saved(5, 5001)}}},
    {"label": "a saved verification whose message is gone", "files": A, "state": {"verified": {"{key:a.jpg}": saved(5, 5001)}}},
    {"label": "a saved verification of another document", "files": [doc("a.jpg", 5001)], "history": [held(5, 5001, "a.jpg")],
     "state": {"verified": {"{key:a.jpg}": saved(5, 999)}}},
    {"label": "a saved verification that is text", "files": A, "state": {"verified": {"{key:a.jpg}": "sent"}}},
    {"label": "a saved verification that is empty", "files": A, "state": {"verified": {"{key:a.jpg}": ""}}},
    {"label": "a saved verification of another size", "files": [doc("a.jpg", 5001)], "history": [held(5, 5001, "a.jpg", SIZE + 1)],
     "state": {"verified": {"{key:a.jpg}": saved(5, 5001)}}},
    {"label": "a saved verification without its hash", "files": [doc("a.jpg", 5001)], "history": [held(5, 5001, "a.jpg")],
     "state": {"verified": {"{key:a.jpg}": saved(5, 5001, sha256="abc")}}},
    {"label": "a saved verification of another key", "files": A, "history": [held(5, 5001, "a.jpg")],
     "state": {"verified": {"elsewhere": saved(5, 5001)}}},
    {"label": "a pending delivery recovered", "files": [doc("a.jpg", 5001)], "history": [held(5, 5001, "a.jpg")],
     "state": {"pending": {"{key:a.jpg}": saved(5, 5001)}}},
    {"label": "a pending delivery gone", "files": A, "state": {"pending": {"{key:a.jpg}": saved(5, 5001)}}},
    {"label": "a pending delivery that does not verify", "files": [other("a.jpg")], "history": [held(5, 5001, "a.jpg")],
     "state": {"pending": {"{key:a.jpg}": saved(5, 5001)}}},
    {"label": "a pending delivery whose id does not read", "files": A, "state": {"pending": {"{key:a.jpg}": {"message_id": "five"}}}},
    {"label": "a pending delivery whose id is a list", "files": A, "state": {"pending": {"{key:a.jpg}": {"message_id": [5]}}}},
    {"label": "a pending delivery of no id", "files": A, "state": {"pending": {"{key:a.jpg}": {"message_id": 0}}}},
    {"label": "a pending entry that is a list", "files": A, "state": {"pending": {"{key:a.jpg}": [5]}}},
    {"label": "a document in the history reused", "files": [doc(LONG, 5001)], "history": [held(5, 5001, "IMG_20240101_123456 (1).jpg")]},
    {"label": "a document in the history reused, kept", "files": [doc(LONG, 5001)], "history": [held(5, 5001, LONG)],
     "cfg": {"delete_local_after_delivery": False}},
    {"label": "a document in the history of other bytes", "files": [doc(LONG, 90000)], "history": [held(5, 5001, LONG)]},
    {"label": "a document in the history that cannot be read", "files": [doc(LONG, 5001)], "history": [held(5, 5001, LONG)],
     "faults": [{"method": "get_file", "call": 1, "error": "flood_wait", "seconds": 30}]},
    {"label": "two documents in the history that cannot be read", "files": [doc(LONG, 5001)],
     "history": [held(5, 5001, LONG), held(6, 5002, LONG), held(7, 5003, LONG)],
     "faults": [{"method": "get_file", "call": 1, "error": "flood_wait", "seconds": 30}, {"method": "get_file", "call": 2, "error": "timeout"},
                {"method": "get_file", "call": 3, "error": "connection"}]},
    {"label": "the better name of two in the history", "files": [doc(LONG, 5001)],
     "history": [held(5, 5001, "IMG_20240101_123456 (copy).jpg"), held(6, 5002, "IMG_20240101_99.jpg"), held(7, 5003, LONG)]},
    {"label": "the newest of two names alike", "files": [doc(LONG, 5002)], "history": [held(5, 5001, LONG), held(6, 5002, LONG)]},
    {"label": "an older document of the same name", "files": [doc(LONG, 5001)], "history": [held(5, 5001, LONG), held(6, 5002, LONG)]},
    {"label": "a name too short to compare", "files": [doc("a.jpg", 5001)], "history": [held(5, 5001, "a.jpg")]},
    {"label": "a document of another extension", "files": [doc(LONG, 5001)], "history": [held(5, 5001, "IMG_20240101_123456.png")]},
    {"label": "a document of another size", "files": [doc(LONG, 5001)], "history": [held(5, 5001, LONG, SIZE + 1)]},
    {"label": "a history message without a document", "files": A, "history": [{"id": 5, "text": "hello"}]},
    {"label": "the history cannot be read", "files": A, "faults": [{"method": "get_history", "call": 1, "error": "flood_wait", "seconds": 9}]},
    {"label": "a long history read in pages", "files": [doc(LONG, 5001)], "filler": 130, "history": [held(1, 5001, LONG)]},
    {"label": "a long history cancelled", "files": A, "filler": 60, "cancel_at": 1},
    {"label": "a long history skipped", "files": A, "filler": 60, "skip_at": 1},
    {"label": "cancelled before a photo", "files": A, "cancel_at": 1},
    {"label": "cancelled before the second photo", "files": [doc("a.jpg", 90000), doc("b.jpg", 90001)], "cancel_at": 2},
    {"label": "the cache fails", "files": A, "cache": {"a.jpg": "raise"}},
    {"label": "the cache fails, kept by the setting", "files": A, "cache": {"a.jpg": "raise"}, "cfg": {"delete_local_after_delivery": False}},
    {"label": "the cache gives nothing", "files": A, "cache": {"a.jpg": "empty"}},
    {"label": "the delete refused", "files": A, "delete": {"a.jpg": "refuse"}},
    {"label": "a delete claimed, the file still there", "files": A, "delete": {"a.jpg": "lie"}},
    {"label": "a delete not claimed, the file gone", "files": A, "delete": {"a.jpg": "quiet"}},
    {"label": "the source changed after the upload", "files": A, "fingerprint": {"a.jpg": {"3": "change"}}},
    {"label": "the source unreadable after the upload", "files": A, "fingerprint": {"a.jpg": {"3": "raise"}}},
    {"label": "the source changed before the upload", "files": A, "fingerprint": {"a.jpg": {"2": "change"}}},
    {"label": "the source unreadable before the upload", "files": A, "fingerprint": {"a.jpg": {"2": "raise"}}},
    {"label": "the source unreadable at first", "files": [doc("a.jpg", 90000), doc("b.jpg", 90000)], "fingerprint": {"a.jpg": {"1": "raise"}}},
    {"label": "the send fails", "files": A, "faults": [{"method": "send_file", "call": 1, "error": "flood_wait", "seconds": 30}]},
    {"label": "the second send fails", "files": [doc("a.jpg", 90000), doc("b.jpg", 90001)],
     "faults": [{"method": "send_file", "call": 2, "error": "timeout"}]},
    {"label": "the read back fails", "files": A, "faults": [{"method": "get_messages", "call": 1, "error": "flood_wait", "seconds": 5}]},
    {"label": "the download fails", "files": A, "faults": [{"method": "get_file", "call": 1, "error": "connection"}]},
    {"label": "the read back fails, kept by the setting", "files": A, "cfg": {"delete_local_after_delivery": False},
     "faults": [{"method": "get_messages", "call": 1, "error": "timeout"}]},
    {"label": "a library row updated", "files": A, "library": [{"message_id": 1, "local_path": "old", "width": 9, "height": 8, "size": 1,
                                                                 "cached_at": "2020-01-01T00:00:00+00:00"}], "cache": {"a.jpg": "empty"}},
    {"label": "a library row of another channel", "files": A, "library": [{"channel_id": "-100555", "message_id": 1}]},
    {"label": "an old checkpoint without message ids", "files": A, "state": {"uploaded": ["{key:a.jpg}"]}},
    {"label": "an old checkpoint beside a verification", "files": [doc("a.jpg", 5001)], "history": [held(5, 5001, "a.jpg")],
     "state": {"uploaded": ["x"], "verified": {"{key:a.jpg}": saved(5, 5001)}}},
    {"label": "an empty old checkpoint", "files": A, "state": {"uploaded": [], "extra": 1}},
    {"label": "a saved state that is a list", "files": A, "state": [1]},
    {"label": "saved failures of other values", "files": A, "state": {"failed": {"x": 5, "{folder}/a.jpg": None}, "delete_pending": {"k": True}}},
    {"label": "saved maps that are lists", "files": A, "state": {"verified": [1], "pending": "x", "failed": [], "delete_pending": 3}},
    {"label": "a delete pending from before", "files": A, "state": {"delete_pending": {"{key:a.jpg}": "earlier"}}, "delete": {"a.jpg": "refuse"}},
    {"label": "a saved verification of an empty document", "files": [doc("a.jpg", 5001)], "history": [held(5, 5001, "a.jpg", 0)],
     "state": {"verified": {"{key:a.jpg}": saved(5, 5001, size=0)}}},
    {"label": "a document in the history of a name too unlike", "files": [doc(LONG, 5001)], "history": [held(5, 5001, "IMG_2024_other_name_x.jpg")]},
    {"label": "the better name tried first", "files": [doc(LONG, 5002)],
     "history": [held(5, 5001, LONG), held(6, 5002, "IMG_20240101_1234 x.jpg")], "faults": [{"method": "get_file", "call": 1, "error": "timeout"}]},
    {"label": "a cache failure of a long text", "files": A, "cache": {"a.jpg": "long"}},
    {"label": "a delete pending from before, kept by the setting", "files": A, "cfg": {"delete_local_after_delivery": False},
     "state": {"delete_pending": {"{key:a.jpg}": "earlier"}}},
    {"label": "photos only in a hidden folder", "files": [other(".cache/x.jpg"), other("notes.txt")], "cfg": {"include_subfolders": True}},
    {"label": "photos only in a hidden folder, subfolders left out", "files": [other(".cache/x.jpg")]},
    {"label": "a name Telegram shows otherwise", "files": [doc(" a.jpg", 90000)]},
    {"label": "a long name", "files": [doc("p" * 240 + ".jpg", 90000)]},
    {"label": "a png's type", "files": [doc("a.PNG", 90000)], "cfg": {"delete_local_after_delivery": False}},
    {"label": "a gif's type", "files": [doc("a.gif", 90000)], "cfg": {"delete_local_after_delivery": False}},
]


def norm(value, folder: Path):
    if isinstance(value, str):
        for f in (str(folder.resolve()), str(folder)):
            value = value.replace(f, "<folder>")
        return value
    if isinstance(value, list):
        return [norm(v, folder) for v in value]
    if isinstance(value, dict):
        return {norm(k, folder): norm(v, folder) for k, v in value.items()}
    return value


def place(folder: Path, files: list[dict]) -> dict[str, dict]:
    """Write the photos (their modified time fixed) and answer each one's key and SHA-256."""
    out = {}
    for f in files:
        path = folder / f["name"]
        path.parent.mkdir(parents=True, exist_ok=True)
        data = document_bytes(f["doc"], 0, f["size"]) if "doc" in f else b"x" * f["size"]
        path.write_bytes(data)
        os.utime(path, ns=(MTIME_NS, MTIME_NS))
        sha = hashlib.sha256(data).hexdigest()
        out[f["name"]] = {"sha": sha, "key": f"{path.resolve()}|{len(data)}|{MTIME_NS}|{sha}"}
    return out


def fill(value, folder: Path, placed: dict):
    """`{folder}`, `{key:NAME}` and `{sha:NAME}` in a case's state and settings."""
    if isinstance(value, str):
        for name, p in placed.items():
            value = value.replace("{key:" + name + "}", p["key"]).replace("{sha:" + name + "}", p["sha"])
        return value.replace("{folder}", str(folder))
    if isinstance(value, list):
        return [fill(v, folder, placed) for v in value]
    if isinstance(value, dict):
        return {fill(k, folder, placed): fill(v, folder, placed) for k, v in value.items()}
    return value


def world(case: dict) -> dict:
    messages = [{"id": i + 1, "text": f"note {i + 1}"} for i in range(case.get("filler", 0))]
    taken = {m["id"] for m in case.get("history", [])}
    messages = [m for m in messages if m["id"] not in taken] + list(case.get("history", []))
    return {"channels": [{"id": DST, "title": "Photos", "messages": sorted(messages, key=lambda m: m["id"])}], "faults": case.get("faults", [])}


class Db:
    def __init__(self, events: list):
        self.events = events
        self.lock = threading.RLock()
        self.conn = sqlite3.connect(":memory:")
        self.conn.execute(SCHEMA)

    def log(self, message, level="INFO", *, event=None, job_id=None, details=None, **_more):
        self.events.append(["log", message, level, event, details])


def job_of(case: dict, folder: Path, placed: dict) -> dict:
    cfg = {"folder": str(folder), "destination_channel": str(DST), **case.get("cfg", {})}
    cfg = {k: v for k, v in fill(cfg, folder, placed).items() if v is not None}
    return {"id": 1, "detail": case.get("detail", json.dumps(cfg)), "destination_channel": case.get("job_destination", "")}


async def run_case(case: dict, base: Path) -> dict:
    folder = base / "photos"
    folder.mkdir()
    placed = place(folder, case["files"])
    events: list = []
    db = Db(events)
    given_rows = []
    for row in case.get("library", []):
        row = {"channel_id": str(DST), "filename": "old.jpg", "caption": "old", "mime_type": "image/png", "size": 0, "width": 0, "height": 0,
               "message_date": "2020", "source_kind": "channel_scan", "content_hash": "h", "local_path": "", "local_sha256": "", "cached_at": None,
               "created_at": "2020-01-01", "updated_at": "2020-01-01", **row}
        db.conn.execute(f"INSERT INTO photo_library_items({','.join(COLUMNS)}) VALUES({','.join('?' * len(COLUMNS))})", [row[c] for c in COLUMNS])
        given_rows.append(row)
    fake = FakeTelegram(world(case))

    async def download_media(message, file=None, **_ignored):
        with open(file, "wb") as out:
            async for chunk in fake.iter_download(message.media, request_size=ONE_MIB):
                out.write(chunk)
        return file

    fake.download_media = download_media
    checkpoints = {"n": 0}
    reads: dict[str, int] = {}
    state_given = fill(copy.deepcopy(case["state"]), folder, placed) if "state" in case else None

    class Ctx:
        job_id = 1

        def __init__(self):
            self.job = job_of(case, folder, placed)
            self.db = db
            self.telegram = SimpleNamespace(client=fake, connected=not case.get("disconnected"))

        def report(self, **fields):
            events.append(["report", fields])

        def load_state(self, default):
            return copy.deepcopy(state_given) if "state" in case else default

        def save_state(self, state):
            events.append(["save", copy.deepcopy(state)])

        async def checkpoint(self):
            checkpoints["n"] += 1
            if checkpoints["n"] == case.get("cancel_at"):
                raise JobCancelled("Cancelled by the test")
            if checkpoints["n"] == case.get("skip_at"):
                raise JobSkipped("Skipped by the test")

        async def blocking(self, fn, *args, **kwargs):
            return fn(*args, **kwargs)

    real_fingerprint = pu._fingerprint_file

    def fingerprint(path):
        name = Path(path).relative_to(folder).as_posix()
        reads[name] = reads.get(name, 0) + 1
        what = case.get("fingerprint", {}).get(name, {}).get(str(reads[name]))
        if what == "raise":
            raise RuntimeError("File is no longer available")
        found = real_fingerprint(path)
        if what == "change":
            found = {**found, "sha256": "0" * 64}
        return found

    def validate(_db, path):
        events.append(["validate", str(path)])
        if case.get("invalid"):
            raise ValueError(case["invalid"])

    def cache(source, channel_id, message_id, *, expected_sha256="", filename=""):
        name = Path(source).relative_to(folder).as_posix()
        events.append(["cache", str(source), channel_id, message_id, expected_sha256, filename])
        what = case.get("cache", {}).get(name)
        if what == "raise":
            raise OSError(28, "No space left on device")
        if what == "long":
            raise OSError(28, "No space left on device: " + "q" * 700)
        if what == "empty":
            return {}
        return {"size": 7, "width": 4, "height": 3, "local_path": f"<cache>/{message_id}", "sha256": expected_sha256, "cached_at": NOW}

    async def delete(path, _log):
        name = Path(path).relative_to(folder).as_posix()
        events.append(["delete", str(path)])
        what = case.get("delete", {}).get(name)
        if what in ("refuse", "lie"):
            return what == "lie"
        Path(path).unlink()
        return what != "quiet"

    def record(_db, job_id, *, status, progress, summary, **_more):
        events.append(["result", status, progress, summary])

    keep = (pu._fingerprint_file, pu.validate_local_upload_folder, photo_cache.cache_local_source_file, uploader._delete_verified_source_file,
            job_results.record, pu.config.now_iso, pu.time)
    pu._fingerprint_file, pu.validate_local_upload_folder, photo_cache.cache_local_source_file = fingerprint, validate, cache
    uploader._delete_verified_source_file, job_results.record, pu.config.now_iso = delete, record, lambda: NOW
    pu.time = SimpleNamespace(time=lambda: WALL, monotonic=time.monotonic)
    try:
        result = {"ok": await pu.run(Ctx())}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": type(exc).__name__, "text": str(exc)}
    finally:
        (pu._fingerprint_file, pu.validate_local_upload_folder, photo_cache.cache_local_source_file, uploader._delete_verified_source_file,
         job_results.record, pu.config.now_iso, pu.time) = keep
    rows = [dict(zip(COLUMNS, r)) for r in db.conn.execute(f"SELECT {','.join(COLUMNS)} FROM photo_library_items ORDER BY id")]
    held_now = [[m["id"], m["document"]] for m in fake.channels[marked(DST)]["messages"].values()]
    left = sorted(p.relative_to(folder).as_posix() for p in folder.rglob("*") if p.is_file())
    recorded = {**case, "world": world(case), "job": job_of(case, folder, placed), "state_given": state_given, "library_given": given_rows,
                "result": result, "events": events, "library": rows, "held": held_now, "left": left}
    return norm(recorded, folder)


async def record() -> dict:
    out = []
    for case in CASES:
        with tempfile.TemporaryDirectory() as tmp:
            out.append(await run_case(case, Path(tmp)))
    return {"dst": DST, "mtime_ns": MTIME_NS, "now": NOW, "wall": WALL, "cases": out}


def main() -> int:
    text = json.dumps(asyncio.run(record()), sort_keys=True, indent=1, ensure_ascii=False) + "\n"
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            print(f"{OUT.relative_to(ROOT)} is out of date: run python {Path(__file__).relative_to(ROOT)}")
            return 1
        print("up to date")
        return 0
    OUT.write_text(text, encoding="utf-8")
    print(f"wrote {OUT}")
    return 0


if __name__ == "__main__":
    with contextlib.suppress(KeyboardInterrupt):
        sys.exit(main())
