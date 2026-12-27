"""Record a sent copy's bookkeeping and the cover repair (`engines/telegram_sender.py`: `repair_existing_cover`, `_register_copy`,
`_record_verified_send_copy`, `reconcile_existing_send_copy`), for `ax_telegram::send_copy`.

The database steps run on the tables of Python's own `Database()` (their schema is recorded) with the Library view
`archive_x_library_media` stood in for by a table of its two key columns. The ledger write (`delivery_ledger.record_verified_delivery`)
is caught and answered: what it is asked is recorded, as `check_delivery_ledger.py` compares the write itself. The Telegram steps run
through the fake Telegram. Each case keeps the answer or error, the calls made, what the ledger was asked, the tables after it, the
pauses, and for a repair the covers the target channel's messages have.

`crates/ax-telegram/tests/send_copy.rs` replays them.

    python tools/parity/gen_send_copy_vectors.py            # rewrite the cases
    python tools/parity/gen_send_copy_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import itertools
import json
import shutil
import sqlite3
import sys
import tempfile
import threading
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools" / "tests"))
sys.path.insert(0, str(ROOT / "tools" / "parity"))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "send_copy_cases.json"

from fake_telegram import FakeTelegram  # noqa: E402
import gen_send_caption_vectors as caption_vectors  # noqa: E402

from telegram_archive import config  # noqa: E402
from telegram_archive.engines import delivery_ledger, transfer_timing  # noqa: E402
from telegram_archive.engines import telegram_sender as ts  # noqa: E402

NOW = "2026-01-02T03:04:05+00:00"
TABLES = caption_vectors.SCHEMA_TABLES + ["thumbnail_cache", "channels"]
LIBRARY_VIEW = "CREATE TABLE archive_x_library_media (source_channel TEXT, source_message_id INTEGER)"

SRC, DST = -1001000000008, -1001000000009
CLIP = {"id": 5001, "name": "clip.mp4", "size": 4096, "mime": "video/mp4", "video": {"w": 1280, "h": 720, "duration": 30}}
WORLD = {"channels": [
    {"id": SRC, "title": "Source", "messages": [{"id": 10, "text": "", "document": CLIP}, {"id": 11, "text": "words"}]},
    {"id": DST, "title": "Target", "messages": [
        {"id": 20, "text": "<b>Sent</b> copy", "document": {**CLIP, "id": 5002}},
        {"id": 21, "text": "", "document": {**CLIP, "id": 5003}, "cover": 800999},
        {"id": 22, "text": "a note"},
        {"id": 23, "text": "", "document": {**CLIP, "id": 5004}}]},
]}
THUMB = bytes((i * 7 + 1) & 0xFF for i in range(2048))

# ---------------------------------------------------------------------------------------------------------------------------------------
# The cover repair
# ---------------------------------------------------------------------------------------------------------------------------------------


def f(method: str, call: int, error: str, **extra) -> dict:
    return {"method": method, "call": call, "error": error, **extra}


REPAIRS = [
    {"label": "repaired"},
    {"label": "already covered", "target": 21},
    {"label": "no source", "source": 99},
    {"label": "a source without a file", "source": 11},
    {"label": "no destination", "target": 99},
    {"label": "a destination without a file", "target": 22},
    {"label": "no sheet", "thumb": None},
    {"label": "an empty sheet", "thumb": ""},
    {"label": "an unknown target channel", "target_channel": -1009999999999},
    {"label": "an unknown source channel", "source_channel": -1009999999998},
    {"label": "the edit failing", "faults": [f("edit_media", c, "connection") for c in (1, 2, 3)]},
    {"label": "the edit failing once", "faults": [f("edit_media", 1, "connection")]},
    {"label": "a FloodWait on the edit", "faults": [f("edit_media", 1, "flood_wait", seconds=4)]},
    {"label": "the cover not kept", "faults": [f("edit_media", 1, "unpersisted")]},
    {"label": "the photo refused", "faults": [f("upload_media", 1, "file_parts_invalid")]},
    {"label": "the read back failing", "faults": [f("get_messages", 3, "connection")]},
]


async def repair(case: dict) -> dict:
    fake = FakeTelegram({**WORLD, "faults": case.get("faults", [])})
    sleeps: list[float] = []
    asked: list[list] = []

    async def sleep(seconds, *args, **kwargs):
        sleeps.append(float(seconds))

    class Timer:
        def flood(self, seconds):
            pass

        def reuse(self, ok):
            pass

    async def thumb_getter(channel, message):
        asked.append([channel, message])
        t = case.get("thumb", "sheet")
        return None if t is None else (THUMB if t else b"")

    saved = asyncio.sleep, transfer_timing.TIMER, ts.secrets.randbits
    bits = itertools.count(1001)
    asyncio.sleep, transfer_timing.TIMER, ts.secrets.randbits = sleep, Timer(), (lambda n: next(bits))
    ts.CoverReuse.reset()
    try:
        r = await ts.repair_existing_cover(None, fake, case.get("source_channel", SRC), case.get("source", 10),
                                           case.get("target_channel", DST), case.get("target", 20), thumb_getter)
        result = {"ok": r}
    except Exception as exc:  # noqa: BLE001 - the error is what is recorded
        result = {"error": type(exc).__name__, "text": str(exc)}
    finally:
        asyncio.sleep, transfer_timing.TIMER, ts.secrets.randbits = saved
    covers = {str(k): v.get("cover") for k, v in sorted(fake.channels[DST]["messages"].items())}
    return {**case, "result": result, "calls": dict(sorted(fake.calls.items())), "asked": asked, "sleeps": sleeps, "covers": covers}

# ---------------------------------------------------------------------------------------------------------------------------------------
# The bookkeeping
# ---------------------------------------------------------------------------------------------------------------------------------------


CH = str(SRC)
ROWS = [
    "INSERT INTO media(id,source_channel,source_message_id,filename,title,size,duration,width,height,fps,codec,audio_codec,orientation,"
    "resolution_category,streamable,release_date,metadata_source,provider_scene_id,provider_updated_at,metadata_synced_at,scene_type,"
    "site_name,site_url,provider_url,provider_payload,status,oshash,bitrate,created_at,updated_at) VALUES"
    f"(1,'{CH}',10,'Movie One.mp4','  Proper Title  ',123456,125.5,1920,1080,29.97,'h264','aac','landscape','1080p',1,'2023-05-06',"
    "'stashdb','scene-1','2024-01-01','2024-01-02','scene','Site','https://site','https://p','{\"a\":1}','INDEXED',' abc123 ',4000000,'t','t'),"
    f"(2,'{CH}',12,'',NULL,NULL,NULL,NULL,'720',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,"
    "'INDEXED',NULL,NULL,'t','t')",
    "INSERT INTO performers(id,name) VALUES(1,'Ann'),(2,'Bo'),(3,'Cy')",
    "INSERT INTO studios(id,name) VALUES(1,'Big Studio')",
    "INSERT INTO tags(id,name) VALUES(1,'tag1'),(2,'tag2')",
    "INSERT INTO video_performers(video_id,performer_id) VALUES(1,1),(1,2)",
    "INSERT INTO local_video_performers(video_id,performer_id,created_at) VALUES(1,3,'t'),(1,1,'t')",
    "INSERT INTO video_studios(video_id,studio_id) VALUES(1,1)",
    "INSERT INTO video_tags(video_id,tag_id) VALUES(1,1),(1,2)",
    f"INSERT INTO channels(telegram_id,title,updated_at) VALUES('{DST}','Target','old'),('{CH}','Source','old')",
]


def recorded(state: str = "READY", **extra) -> dict:
    return {"op": "record", "state": state, **extra}


BOOKS = [
    {"label": "a copy registered", "steps": [{"op": "register", "message": 10, "sent": 20, "size": 4096, "thumb_message": 30,
                                              "thumb": True, "caption": "Cap", "snapshot": "jpeg"}]},
    {"label": "a copy without its row", "steps": [{"op": "register", "message": 99, "sent": 23, "size": 777, "thumb_message": None,
                                                   "thumb": False, "caption": "", "snapshot": None}]},
    {"label": "a sparse row", "steps": [{"op": "register", "message": 12, "sent": 23, "size": 0, "thumb_message": 31, "thumb": True,
                                         "caption": None, "snapshot": "jpeg"}]},
    {"label": "registered twice", "steps": [{"op": "register", "message": 10, "sent": 20, "size": 4096, "thumb_message": 30,
                                             "thumb": True, "caption": "One", "snapshot": "jpeg"},
                                            {"op": "register", "message": 10, "sent": 20, "size": 4096, "thumb_message": 32,
                                             "thumb": True, "caption": "Two", "snapshot": "png"}]},
    {"label": "the delivery of a full row", "steps": [{"op": "delivery", "message": 10, "sent": 20, "thumb_message": 30, "caption": "Cap"}]},
    {"label": "the delivery of a sparse row", "steps": [{"op": "delivery", "message": 12, "sent": 23, "thumb_message": None, "caption": ""}]},
    {"label": "the delivery of no row", "steps": [{"op": "delivery", "message": 99, "sent": 23, "thumb_message": 0, "caption": "x"}]},
    {"label": "nothing sent", "steps": [{"op": "reconcile", "message": 10}]},
    {"label": "reconciled", "rows": [f"INSERT INTO sent_log VALUES('{CH}',10,'{DST}',20,30,'2025-01-01')",
                                     f"INSERT INTO media(source_channel,source_message_id,filename,caption,status,created_at,updated_at) "
                                     f"VALUES('{DST}',20,'Movie One.mp4','Stored caption','SENT','t','t')"],
     "steps": [{"op": "reconcile", "message": 10}], "answer": recorded()},
    {"label": "reconciled, still pending", "rows": [f"INSERT INTO sent_log VALUES('{CH}',10,'{DST}',20,NULL,'2025-01-01')"],
     "steps": [{"op": "reconcile", "message": 10}], "answer": recorded("PENDING")},
    {"label": "the newest send", "rows": [f"INSERT INTO sent_log VALUES('{CH}',10,'{DST}',21,0,'2025-01-01')",
                                          f"INSERT INTO sent_log VALUES('{CH}',10,'{DST}',20,30,'2025-02-01')"],
     "steps": [{"op": "reconcile", "message": 10}], "answer": recorded()},
    {"label": "already ready", "rows": [f"INSERT INTO sent_log VALUES('{CH}',10,'{DST}',20,30,'2025-01-01')",
                                        f"INSERT INTO archive_x_library_media VALUES('{DST}',20)"], "steps": [{"op": "reconcile", "message": 10}]},
    {"label": "no Library view", "drop_view": True, "rows": [f"INSERT INTO sent_log VALUES('{CH}',10,'{DST}',20,30,'2025-01-01')"],
     "steps": [{"op": "reconcile", "message": 10}], "answer": recorded()},
    {"label": "a sent id of 0", "rows": [f"INSERT INTO sent_log VALUES('{CH}',10,'{DST}',0,30,'2025-01-01')"],
     "steps": [{"op": "reconcile", "message": 10}]},
    {"label": "the copy is gone", "rows": [f"INSERT INTO sent_log VALUES('{CH}',10,'{DST}',99,30,'2025-01-01')"],
     "steps": [{"op": "reconcile", "message": 10}]},
    {"label": "the copy is text", "rows": [f"INSERT INTO sent_log VALUES('{CH}',10,'{DST}',22,30,'2025-01-01')"],
     "steps": [{"op": "reconcile", "message": 10}]},
    {"label": "Telegram failing", "faults": [f("get_messages", 1, "connection")],
     "rows": [f"INSERT INTO sent_log VALUES('{CH}',10,'{DST}',20,30,'2025-01-01')"], "steps": [{"op": "reconcile", "message": 10}]},
    {"label": "an unknown target", "rows": [f"INSERT INTO sent_log VALUES('{CH}',10,'-1009999999999',20,30,'2025-01-01')"],
     "steps": [{"op": "reconcile", "message": 10, "target": -1009999999999}]},
    {"label": "no source row", "rows": [f"INSERT INTO sent_log VALUES('{CH}',99,'{DST}',20,30,'2025-01-01')"],
     "steps": [{"op": "reconcile", "message": 99}]},
    {"label": "the caption from Telegram", "rows": [f"INSERT INTO sent_log VALUES('{CH}',10,'{DST}',20,30,'2025-01-01')",
                                                    f"INSERT INTO media(source_channel,source_message_id,filename,caption,status,created_at,"
                                                    f"updated_at) VALUES('{DST}',20,'Movie One.mp4','','SENT','t','t')"],
     "steps": [{"op": "reconcile", "message": 10}], "answer": recorded()},
    {"label": "the ledger refusing", "rows": [f"INSERT INTO sent_log VALUES('{CH}',10,'{DST}',20,30,'2025-01-01')"],
     "steps": [{"op": "reconcile", "message": 10}], "answer": {"op": "raise", "text": "no destination channel"}},
]

DUMPS = {
    "sent_log": "SELECT * FROM sent_log ORDER BY rowid",
    "media": "SELECT * FROM media WHERE source_channel=? ORDER BY id",
    "video_studios": "SELECT * FROM video_studios ORDER BY video_id, studio_id",
    "video_tags": "SELECT * FROM video_tags ORDER BY video_id, tag_id",
    "video_performers": "SELECT * FROM video_performers ORDER BY video_id, performer_id",
    "thumbnail_cache": "SELECT source_channel,video_message_id,thumbnail_message_id,mime,width,height,hex(data),source,updated_at "
                       "FROM thumbnail_cache ORDER BY source_channel, video_message_id",
    "channels": "SELECT telegram_id,updated_at FROM channels ORDER BY telegram_id",
}


def dump(conn) -> dict:
    out = {}
    for name, sql in DUMPS.items():
        rows = conn.execute(sql, (str(DST),) if "?" in sql else ()).fetchall()
        out[name] = [[v if not isinstance(v, bytes) else v.hex() for v in tuple(r)] for r in rows]
    return out


def snapshot(kind):
    return None if kind is None else bytes((ord(kind[0]) + i) & 0xFF for i in range(64))


async def book(schema: list, case: dict) -> dict:
    conn = sqlite3.connect(":memory:", check_same_thread=False)
    conn.row_factory = sqlite3.Row
    for sql in schema:
        conn.execute(sql)
    if not case.get("drop_view"):
        conn.execute(LIBRARY_VIEW)
    for sql in ROWS + case.get("rows", []):
        conn.execute(sql)
    conn.commit()
    db = SimpleNamespace(conn=conn, lock=threading.RLock())
    fake = FakeTelegram({**WORLD, "faults": case.get("faults", [])})
    asked: list[dict] = []

    def record(db_, **kw):
        asked.append(kw)
        answer = case.get("answer") or recorded()
        if answer["op"] == "raise":
            raise ValueError(answer["text"])
        return {"library_media_id": 77, "destination_channel": kw["destination_channel"],
                "destination_video_message_id": kw["destination_video_message_id"], "snapshot_state": answer["state"],
                "filename": kw["filename"], "status": "VERIFIED"}

    saved = config.now_iso, delivery_ledger.record_verified_delivery
    config.now_iso, delivery_ledger.record_verified_delivery = (lambda: NOW), record
    results = []
    try:
        for step in case["steps"]:
            try:
                if step["op"] == "register":
                    v = ts._video_fields(db, CH, step["message"], None)
                    v["caption"] = step["caption"]
                    sent = SimpleNamespace(id=step["sent"], file=SimpleNamespace(size=step["size"]))
                    thumb_msg = SimpleNamespace(id=step["thumb_message"]) if step["thumb_message"] else None
                    ts._register_copy(db, CH, step["message"], DST, sent, thumb_msg, THUMB if step["thumb"] else None, v,
                                      playback_snapshot=snapshot(step["snapshot"]))
                    answer = None
                elif step["op"] == "delivery":
                    v = ts._video_fields(db, CH, step["message"], None)
                    answer = ts._record_verified_send_copy(db, CH, step["message"], DST, step["sent"], step["thumb_message"], v,
                                                           step["caption"])
                else:
                    answer = await ts.reconcile_existing_send_copy(db, fake, CH, step["message"], step.get("target", DST))
                results.append({"ok": answer})
            except Exception as exc:  # noqa: BLE001 - the error is what is recorded
                results.append({"error": type(exc).__name__, "text": str(exc)})
    finally:
        config.now_iso, delivery_ledger.record_verified_delivery = saved
    out = {**case, "results": results, "asked": asked, "calls": dict(sorted(fake.calls.items())), "tables": dump(conn)}
    conn.close()
    return out


async def record_all() -> dict:
    base = Path(tempfile.mkdtemp(prefix="ax-send-copy-"))
    try:
        _tpl, schema = caption_vectors.template(base, TABLES)
        books = [await book(schema, c) for c in BOOKS]
    finally:
        shutil.rmtree(base, ignore_errors=True)
    return {"world": WORLD, "thumb_size": len(THUMB), "now": NOW, "schema": schema, "library_view": LIBRARY_VIEW, "rows": ROWS,
            "repairs": [await repair(c) for c in REPAIRS], "books": books}


def main() -> int:
    text = json.dumps(asyncio.run(record_all()), sort_keys=True, indent=1, ensure_ascii=False) + "\n"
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
    sys.exit(main())
