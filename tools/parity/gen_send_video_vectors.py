"""Record Send to Telegram (`engines/telegram_sender.py`, `send_video`) through the fake Telegram, for `ax_telegram::send_video`.

The database is the one `gen_send_copy_vectors.py` makes (the tables of Python's own `Database()` and its Library rows). What the app
does besides Telegram and the database is stood in for, as `ax_telegram::send_video::SendHost` is in Rust: the delivery settings
(`settings`), identification (`metadata.pipeline.identify_video`), the contact sheet and the representative still
(`thumbnail_cache`), the ledger's write (`delivery_ledger.record_verified_delivery`), the sheet's clean-up and `db.log`. Each case
keeps the answer or error, the calls made, what identification and the ledger were asked, the log, the tables after it, the pauses,
and the messages left in the target channel.

`crates/ax-telegram/tests/send_video.rs` replays them.

    python tools/parity/gen_send_video_vectors.py            # rewrite the cases
    python tools/parity/gen_send_video_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import itertools
import json
import mimetypes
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

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "send_video_cases.json"

from fake_telegram import FakeTelegram  # noqa: E402
import gen_send_caption_vectors as caption_vectors  # noqa: E402
import gen_send_copy_vectors as copy_vectors  # noqa: E402

from telegram_archive import config  # noqa: E402
from telegram_archive.engines import delivery_ledger, thumbnail_cache, transfer_timing  # noqa: E402
from telegram_archive.engines import telegram_sender as ts  # noqa: E402
from telegram_archive.metadata import pipeline  # noqa: E402

NOW = copy_vectors.NOW
SRC, DST = copy_vectors.SRC, copy_vectors.DST
CLIP = copy_vectors.CLIP
WORLD = {"channels": [
    {"id": SRC, "title": "Source", "messages": [
        {"id": 10, "text": "", "document": CLIP}, {"id": 11, "text": "words"},
        {"id": 13, "text": "", "document": {**CLIP, "id": 5010, "name": "dir/Other Clip.v2.mkv", "mime": "video/x-matroska"}},
        {"id": 14, "text": "", "document": {**CLIP, "id": 5011, "name": ""}},
        {"id": 15, "text": "", "document": {**CLIP, "id": 5012, "name": "Odd name."}}]},
    {"id": DST, "title": "Target", "messages": [{"id": 1, "text": "older"}]},
]}
SHEET = bytes((i * 3 + 5) & 0xFF for i in range(3000))
STILL = bytes((i * 9 + 2) & 0xFF for i in range(128))


def f(method: str, call: int, error: str, **extra) -> dict:
    return {"method": method, "call": call, "error": error, **extra}


LONG = "{title} " + "x" * 2000
CASES = [
    {"label": "sent"},
    {"label": "the cover mode alone", "mode": "cover"},
    {"label": "no cover asked", "mode": "first"},
    {"label": "a video without a Library row", "message": 13, "identify": {"action": "applied", "method": "stashdb"}},
    {"label": "a suggestion", "message": 13, "identify": {"action": "suggested", "source": "tpdb"}},
    {"label": "identification failing", "message": 13, "identify": "raise"},
    {"label": "identification finding nothing", "message": 13, "identify": {"action": "none", "method": "stashdb"}},
    {"label": "a template the Library fills", "template": "{filename} {title}"},
    {"label": "no message", "message": 99},
    {"label": "a text message", "message": 11},
    {"label": "an unknown target", "target": -1009999999999},
    {"label": "no sheet", "sheet": None},
    {"label": "a sheet that is not an image", "sheet_mime": "text/plain"},
    {"label": "an empty sheet", "sheet": ""},
    {"label": "no still", "still": None},
    {"label": "the cover not kept", "faults": [f("send_file", 1, "uncovered")]},
    {"label": "the sheet document failing", "faults": [f("send_file", c, "connection") for c in (2, 3, 4)]},
    {"label": "a FloodWait on the sheet document", "faults": [f("send_file", 2, "flood_wait", seconds=3)]},
    {"label": "a FloodWait on the video", "faults": [f("send_file", 1, "flood_wait", seconds=5)]},
    {"label": "the sheet read back failing", "faults": [f("get_messages", 4, "connection")]},
    {"label": "the photo refused once", "faults": [f("upload_media", 1, "file_parts_invalid")]},
    {"label": "the Library preview pending", "ledger": "PENDING"},
    {"label": "the ledger refusing", "ledger": "raise"},
    {"label": "the clean-up failing", "cleanup": "raise"},
    {"label": "a long caption", "template": LONG},
    {"label": "a long caption on Premium", "template": LONG, "premium": True},
    {"label": "a template naming the locks", "template": "{mapping_locks} {title}", "identify": {"action": "applied", "method": "x"}},
    {"label": "only the performers missing", "message": 13, "template": "{performers}"},
    {"label": "a video with no name", "message": 14},
    {"label": "a name ending in a dot", "message": 15},
    {"label": "the target as a bare id", "target": 1000000009},
    {"label": "the ledger without an id", "ledger_id": 0},
]


async def run(schema: list, case: dict) -> dict:
    conn = sqlite3.connect(":memory:", check_same_thread=False)
    conn.row_factory = sqlite3.Row
    for sql in schema:
        conn.execute(sql)
    conn.execute(copy_vectors.LIBRARY_VIEW)
    for sql in copy_vectors.ROWS:
        conn.execute(sql)
    conn.commit()
    logs: list[list] = []
    db = SimpleNamespace(conn=conn, lock=threading.RLock(), log=lambda message, level="INFO", **kw: logs.append([message, level, kw.get("event")]))
    fake = FakeTelegram({**WORLD, "faults": case.get("faults", [])})
    sleeps: list[float] = []
    identified: list[list] = []
    asked: list[dict] = []
    bits = itertools.count(1001)

    async def sleep(seconds, *args, **kwargs):
        sleeps.append(float(seconds))

    class Timer:
        def flood(self, seconds):
            pass

        def reuse(self, ok):
            pass

    async def identify(db_, *, channel_id, message_id, filename, oshash, force, suggest_only):
        identified.append([channel_id, message_id, filename, oshash])
        if case.get("identify") == "raise":
            raise RuntimeError("provider down")
        return dict(case.get("identify") or {})

    async def sheet(db_, client, channel_id, message_id, message=None):
        s = case.get("sheet", "sheet")
        return (None if s is None else (SHEET if s else b"")), case.get("sheet_mime", "image/jpeg")

    def still(db_, channel_id, message_id):
        return None if "still" in case else (STILL, "image/jpeg")

    def cleanup(channel_id, message_id):
        if case.get("cleanup") == "raise":
            raise OSError("the sheet is in use")

    def record(db_, **kw):
        asked.append(kw)
        if case.get("ledger") == "raise":
            raise ValueError("no destination channel")
        return {"library_media_id": case.get("ledger_id", 77), "snapshot_state": case.get("ledger", "READY"), "filename": kw["filename"]}

    template = case.get("template", ts.DEFAULT_TEMPLATE)
    patches = [
        (asyncio, "sleep", sleep), (transfer_timing, "TIMER", Timer()), (ts.secrets, "randbits", lambda n: next(bits)),
        (mimetypes, "guess_type", mimetypes.MimeTypes().guess_type), (config, "now_iso", lambda: NOW),
        (ts, "settings", lambda db_: {"template": template, "cover_mode": case.get("mode", "both")}),
        (pipeline, "identify_video", identify), (thumbnail_cache, "ensure_playback_snapshot_sheet", sheet),
        (thumbnail_cache, "playback_snapshot_cached_sync", still), (thumbnail_cache, "cleanup_telegram_delivery_contact_sheet", cleanup),
        (delivery_ledger, "record_verified_delivery", record),
    ]
    saved = [(m, n, getattr(m, n)) for m, n, _ in patches]
    for m, n, v in patches:
        setattr(m, n, v)
    ts.CoverReuse.reset()
    try:
        r = await ts.send_video(db, fake, SRC, case.get("message", 10), case.get("target", DST), premium=case.get("premium", False))
        result = {"ok": r}
    except Exception as exc:  # noqa: BLE001 - the error is what is recorded
        result = {"error": type(exc).__name__, "text": str(exc)}
    finally:
        for m, n, v in saved:
            setattr(m, n, v)
    left = [[k, v.get("document") is not None, v.get("cover"), fake.documents[v["document"]]["name"] if v.get("document") is not None else None]
            for k, v in sorted(fake.channels[DST]["messages"].items())]
    out = {**case, "template": template, "result": result, "calls": dict(sorted(fake.calls.items())), "identified": identified,
           "asked": asked, "logs": logs, "sleeps": sleeps, "left": left, "tables": copy_vectors.dump(conn)}
    conn.close()
    return out


async def record_all() -> dict:
    base = Path(tempfile.mkdtemp(prefix="ax-send-video-"))
    try:
        _tpl, schema = caption_vectors.template(base, copy_vectors.TABLES)
        cases = [await run(schema, c) for c in CASES]
    finally:
        shutil.rmtree(base, ignore_errors=True)
    return {"world": WORLD, "sheet_size": len(SHEET), "still_size": len(STILL), "now": NOW, "schema": schema,
            "library_view": copy_vectors.LIBRARY_VIEW, "rows": copy_vectors.ROWS, "cases": cases}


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
