"""Record what the transfer job saves once a copy checked out (`media_manager/mm_vertical_mover.py`: `_record_verified_transfer_location`,
`_sync_verified_transfer_destination_registry`) for `ax_telegram::transfer_verified`.

The delivery ledger, the playback-asset registration, the caption sync and `make_record` are stand-ins that record what they were
given and answer as each case says; the document registry runs for real on Archive X's own schema, with a fixed clock. Archive X's
published-media view is stood in for by a table of the ids it publishes.

`crates/ax-telegram/tests/transfer_verified.rs` replays them.

    python tools/parity/gen_transfer_verified_vectors.py            # rewrite the cases
    python tools/parity/gen_transfer_verified_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import json
import sqlite3
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(Path(__file__).resolve().parent))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "transfer_verified_cases.json"

import gen_telegram_registry_vectors as registry_vectors  # noqa: E402
from telegram_archive.core import telegram_registry as reg  # noqa: E402
from telegram_archive.engines import caption_sync, delivery_ledger, delivery_pipeline  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402
from telegram_archive.playback import stream_server  # noqa: E402

NOW = "2026-12-27T09:00:00+00:00"
PUBLISHED = "CREATE TABLE archive_x_published_media(id INTEGER PRIMARY KEY)"
SRC, DEST = "-1002", "-1003"


def media(mid, channel=SRC, msg=7, identity="NULL", oshash="NULL", phash="NULL"):
    return (f"INSERT INTO media(id,source_channel,source_message_id,filename,identity_key,oshash,video_phash) "
            f"VALUES({mid},'{channel}',{msg},'f{mid}.mp4',{identity},{oshash},{phash})")


class Db(registry_vectors.Db):
    def __init__(self, conn, calls):
        super().__init__(conn)
        self.calls = calls

    def log(self, line, level="INFO"):
        self.calls.append(["db_log", line, level])


def source_message(spec):
    file = None if spec.get("file") is None else SimpleNamespace(**spec["file"])
    video = None if spec.get("video") is None else SimpleNamespace(**spec["video"])
    return SimpleNamespace(id=spec.get("id", 7), message=spec.get("text"), file=file, video=video)


def database(case, schema, calls):
    if case.get("db") is False:
        return None, None
    conn = sqlite3.connect(":memory:", check_same_thread=False)
    conn.row_factory = sqlite3.Row
    if case.get("tables", True):
        for sql in schema + [PUBLISHED]:
            conn.execute(sql)
    for sql in case.get("rows", []):
        conn.execute(sql)
    conn.commit()
    return conn, Db(conn, calls)


def dump(conn):
    if conn is None:
        return None
    out = {}
    for table in ("telegram_document_registry", "telegram_document_locations"):
        try:
            out[table] = [dict(r) for r in conn.execute(f"SELECT * FROM {table} ORDER BY rowid")]
        except sqlite3.Error:
            out[table] = None
    return out


def answer(spec):
    if isinstance(spec, dict) and "error" in spec:
        e = spec["error"]
        raise (getattr(builtins, e["class"], None) or type(e["class"], (Exception,), {}))(e["text"])
    return spec


def run_record(case, schema):
    calls = []
    conn, db = database(case, schema, calls)
    spec = case.get("message", {})
    message = source_message(spec)

    def record(db, **kw):
        calls.append(["record_verified_delivery", json.loads(json.dumps(kw))])
        return answer(case.get("ledger", {"library_media_id": 0}))

    async def assets(db, client, destination, channel, video_id, **kw):
        kw["destination_message"] = getattr(kw.get("destination_message"), "id", None)
        calls.append(["register_playback_assets", json.loads(json.dumps({"destination_channel": channel, "destination_video_id": video_id, **kw}))])
        answer(case.get("assets", {}))

    async def sync(db, client, media_id):
        calls.append(["sync_caption", media_id])
        answer(case.get("sync", {}))

    keep = (delivery_ledger.record_verified_delivery, delivery_pipeline.register_verified_playback_assets, caption_sync.sync_verified_delivery_caption)
    delivery_ledger.record_verified_delivery, delivery_pipeline.register_verified_playback_assets, caption_sync.sync_verified_delivery_caption = record, assets, sync
    kw = {k: case[k] for k in ("action", "caption", "video_meta", "filename", "file_path") if k in case}
    dm = case.get("destination_message")
    try:
        asyncio.run(t._record_verified_transfer_location(
            db, SimpleNamespace(id=-1002), message, SimpleNamespace(id=-1003), case.get("video_id", 50), case.get("thumb_id", 51),
            client=object() if case.get("client", True) else None, destination_message=None if dm is None else SimpleNamespace(id=dm), **kw))
        result = {"ok": None}
    except BaseException as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": [type(exc).__name__, str(exc)]}
    finally:
        delivery_ledger.record_verified_delivery, delivery_pipeline.register_verified_playback_assets, caption_sync.sync_verified_delivery_caption = keep
    return {**case, "safe_name": t.safe_video_name(message), "result": result, "calls": calls}


def dest_message(spec):
    if spec is None:
        return None
    return SimpleNamespace(id=spec.get("id"), record=spec.get("record"), file=SimpleNamespace(name=spec.get("name"), size=spec.get("size")))


def run_sync(case, schema):
    calls = []
    conn, db = database(case, schema, calls)

    class Client:
        async def get_messages(self, destination, ids=None):
            calls.append(["get_message", ids])
            got = answer(case.get("fetched"))
            if isinstance(got, list):
                return [dest_message(x) for x in got]
            return dest_message(got)

    keep_record, keep_now = stream_server.make_record, reg._now
    stream_server.make_record = lambda m: m.record
    reg._now = lambda: NOW
    try:
        out = asyncio.run(t._sync_verified_transfer_destination_registry(
            db, Client() if case.get("client", True) else None, SimpleNamespace(id=-1003), case.get("video_id", 60), case.get("thumb_id", 61),
            destination_message=dest_message(case.get("given"))))
    finally:
        stream_server.make_record, reg._now = keep_record, keep_now
    return {**case, "now": NOW, "result": out, "calls": calls, "after": dump(conn)}


REC = {"id": 60, "name": "Dest.mp4", "size": 900, "document_id": 4242, "access_hash": "77", "file_reference_b64": "QUJD", "mime": "video/mp4",
       "duration": 12.5, "width": 1080, "height": 1920, "caption": "cap", "date": "2026-01-01T00:00:00+00:00", "grouped_id": ""}
MESSAGE = {"id": 7, "text": "Held caption", "file": {"duration": 33.3, "size": 4096, "name": "Clip.mp4"}, "video": {"w": 720, "h": 1280}}

RECORDS = [
    {"label": "no database", "db": False, "message": MESSAGE},
    {"label": "plain record", "message": MESSAGE, "rows": [media(1, identity="'osh:abc'")]},
    {"label": "no catalogue row", "message": MESSAGE},
    {"label": "library id syncs the caption", "message": MESSAGE, "ledger": {"library_media_id": "12", "destination_channel": "-1009"}},
    {"label": "no client, no caption sync", "message": MESSAGE, "ledger": {"library_media_id": 12}, "client": False},
    {"label": "meta given", "message": MESSAGE, "video_meta": {"duration": "4.5", "width": 0, "fps": "29.97", "bitrate": 5000, "video_codec": "h264",
                                                               "codec": "x", "audio_codec": "aac"}},
    {"label": "meta with codec only", "message": MESSAGE, "video_meta": {"codec": "hevc", "height": None}},
    {"label": "meta empty", "message": MESSAGE, "video_meta": {}},
    {"label": "video width names", "message": {"id": 8, "file": {"size": None}, "video": {"width": 640, "height": 360}}},
    {"label": "no file, no video", "message": {"id": 0}},
    {"label": "id as text", "message": {"id": "9", "text": ""}},
    {"label": "caption and names given", "message": MESSAGE, "caption": "", "filename": "Given.mkv", "file_path": "/x/y.mkv", "action": "MOVE"},
    {"label": "empty action and name", "message": MESSAGE, "action": "", "filename": ""},
    {"label": "caption not text", "message": MESSAGE, "caption": 5},
    {"label": "caption zero", "message": MESSAGE, "caption": 0},
    {"label": "thumbnail not a number", "message": MESSAGE, "thumb_id": "zz"},
    {"label": "thumbnail missing", "message": MESSAGE, "thumb_id": None},
    {"label": "thumbnail as text", "message": MESSAGE, "thumb_id": "52", "video_id": "53"},
    {"label": "video id missing", "message": MESSAGE, "video_id": None},
    {"label": "video id not a number", "message": MESSAGE, "video_id": "abc"},
    {"label": "duration not a number", "message": MESSAGE, "video_meta": {"duration": "long"}},
    {"label": "ledger fails", "message": MESSAGE, "ledger": {"error": {"class": "RuntimeError", "text": "ledger locked"}}},
    {"label": "assets fail, logged", "message": MESSAGE, "assets": {"error": {"class": "OSError", "text": "no cache"}}, "ledger": {"library_media_id": 3}},
    {"label": "caption sync fails", "message": MESSAGE, "sync": {"error": {"class": "ValueError", "text": "bad caption"}}, "ledger": {"library_media_id": 3}},
    {"label": "no tables", "message": MESSAGE, "tables": False},
    {"label": "destination message given", "message": MESSAGE, "destination_message": 50},
]

SYNCS = [
    {"label": "no database", "db": False},
    {"label": "given message registered", "given": {"id": 60, "record": REC}},
    {"label": "given message of another id is fetched", "given": {"id": 59, "record": REC}, "fetched": {"id": 60, "record": REC}},
    {"label": "fetched list", "fetched": [None, {"id": 60, "record": REC}]},
    {"label": "fetched nothing", "fetched": None},
    {"label": "fetched empty list", "fetched": []},
    {"label": "no client", "client": False},
    {"label": "fetch fails", "fetched": {"error": {"class": "ConnectionError", "text": "down"}}},
    {"label": "no record falls back", "given": {"id": 60, "record": None, "name": "Fallback.mp4", "size": "321"}},
    {"label": "empty record falls back", "given": {"id": 60, "record": {}, "name": None, "size": None}},
    {"label": "empty record falls back to the file", "given": {"id": 60, "record": {}, "name": "Named.mp4", "size": 12}},
    {"label": "catalogue row, not published", "given": {"id": 60, "record": REC}, "rows": [media(5, channel=DEST, msg=60, oshash="'aaaa'")]},
    {"label": "published, prepared", "given": {"id": 60, "record": REC},
     "rows": [media(5, channel=DEST, msg=60, oshash="'0123456789abcdef'", phash="'p1'"), "INSERT INTO archive_x_published_media(id) VALUES(5)"]},
    {"label": "published without hashes", "given": {"id": 60, "record": REC},
     "rows": [media(6, channel=DEST, msg=60), "INSERT INTO archive_x_published_media(id) VALUES(6)"]},
    {"label": "thumbnail zero", "given": {"id": 60, "record": REC}, "thumb_id": 0},
    {"label": "ids as text", "given": {"id": "60", "record": REC}, "video_id": "60", "thumb_id": "61"},
    {"label": "video id zero", "video_id": 0},
    {"label": "video id negative", "video_id": -4, "given": {"id": -4, "record": REC}},
    {"label": "video id not a number", "video_id": "x"},
    {"label": "no tables", "tables": False, "given": {"id": 60, "record": REC}},
    {"label": "given message id missing", "given": {"record": REC}, "client": False},
]


def build() -> str:
    with tempfile.TemporaryDirectory() as base:
        _path, schema = registry_vectors.template(Path(base))
    data = {"schema": schema + [PUBLISHED], "records": [run_record(c, schema) for c in RECORDS], "syncs": [run_sync(c, schema) for c in SYNCS]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_transfer_verified_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
