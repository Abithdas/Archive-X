"""Record the transfer job's destination duplicate check through Telegram (`media_manager/mm_vertical_mover.py`:
`_transfer_duplicate_signature`, `build_transfer_destination_duplicate_index`) for `ax_telegram::transfer_destination`.

The check reuses the index Archive X saved when the destination's inventory completed (a catalogue built from Archive X's own schema);
otherwise a scripted fake client gives the destination's messages, and the saved hashes are added after the read.

`crates/ax-telegram/tests/transfer_destination.rs` replays them.

    python tools/parity/gen_transfer_destination_vectors.py            # rewrite the cases
    python tools/parity/gen_transfer_destination_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import json
import sqlite3
import sys
import tempfile
import time
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(Path(__file__).resolve().parent))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "transfer_destination_cases.json"

import gen_mover_scan_vectors as scan  # noqa: E402
import gen_send_caption_vectors as caption_vectors  # noqa: E402
import gen_transfer_dedupe_vectors as dedupe  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

VA = "DocumentAttributeVideo"
H1, H2 = dedupe.H1, dedupe.H2


def vid(mid, w=1080, h=1920, name=None, size=1000, duration=None, doc_id=None, native=True, mime="video/mp4"):
    a = {"class": VA, "w": w, "h": h}
    if duration is not None:
        a["duration"] = duration
    s = {"id": mid, "video": native, "document": [a], "file": {"name": name, "mime": mime, "size": size}}
    if doc_id is not None:
        s["doc_id"] = doc_id
    return s


MESSAGES = [
    vid(10, name="Movie.One.mkv", size=5000, duration=90.456, doc_id=111), vid(11, name="Same.mp4", size=700, duration=10.005),
    vid(12, name="Same.mp4", size=700, duration=10.005, doc_id=0), None, {"id": 13, "photo": True},
    vid(14, native=False, name="doc.bin", mime="application/octet-stream", doc_id="444"),
    {"id": 15, "document": [{"class": "DocumentAttributeFilename"}], "file": {"name": "notes.txt", "mime": "text/plain"}},
    vid(16, name=None, w=0, h=0, size=0), vid(17, name="A.B.Movie.MP4", duration=2.675, doc_id=111),
    {"id": 18, "video": True, "file": {"name": "nodoc.mp4", "mime": "video/mp4", "size": 3}},
    vid(20, name="Lone.mp4", duration=60.0),
]


def message(spec):
    m = scan.message(spec)
    if m is not None and spec.get("doc_id") is not None and m.document is not None:
        m.document.id = spec["doc_id"]
    return m


CATALOGUE = [dedupe.loc(10, "doc:111"), dedupe.reg("doc:111", "'111'", f"'{H1}'", "'Movie.One.mkv'", 5000, 90.456, 1280, 720),
             dedupe.media(11, filename="'Same.mp4'", oshash=f"'{H2}'"), dedupe.media(20, filename="'Lone.mp4'", uploaded=f"'{H1}'"),
             dedupe.media(99, filename="'Elsewhere.mp4'", oshash=f"'{H2}'")]


def run(case, schema):
    calls = []
    specs = case.get("messages", MESSAGES)
    clock = {"t": 10.0}
    step = case.get("step", 0.3)
    db = None
    if case.get("rows") is not None:
        conn = sqlite3.connect(":memory:")
        conn.row_factory = sqlite3.Row
        for sql in (schema if case.get("tables", True) else []) + case["rows"]:
            conn.execute(sql)
        db = dedupe.Db(conn)

    def monotonic():
        clock["t"] += step
        return clock["t"]

    class Client:
        def iter_messages(self, destination, reverse=True):
            calls.append(["iter"])

            async def gen():
                for i, s in enumerate(specs):
                    if case.get("fail_after") == i:
                        raise scan.make_error(case["error"])
                    yield message(s)
                if case.get("fail_after") == len(specs):
                    raise scan.make_error(case["error"])
            return gen()

    async def checkpoint():
        calls.append(["checkpoint"])

    async def to_thread(fn, *a, **k):
        return fn(*a, **k)

    keep = {k: getattr(t, k, None) for k in ("transfer_control_checkpoint", "MEDIA_MANAGER_DB")}
    had_db = hasattr(t, "MEDIA_MANAGER_DB")
    keep_print, keep_mono, keep_thread = builtins.print, time.monotonic, asyncio.to_thread
    t.transfer_control_checkpoint = checkpoint
    t.MEDIA_MANAGER_DB = db
    builtins.print = lambda *a, end="\n", flush=False, **k: calls.append(["print", " ".join(str(x) for x in a), end])
    time.monotonic = monotonic
    asyncio.to_thread = to_thread
    destination = SimpleNamespace(id=-1002, title="Dest")
    try:
        loop = asyncio.new_event_loop()
        loop.time = keep_mono
        try:
            index = loop.run_until_complete(t.build_transfer_destination_duplicate_index(Client(), destination))
        finally:
            loop.close()
        result = {"index": dedupe.index_json(index)}
    except BaseException as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": [type(exc).__name__, str(exc)]}
    finally:
        t.transfer_control_checkpoint = keep["transfer_control_checkpoint"]
        if had_db:
            t.MEDIA_MANAGER_DB = keep["MEDIA_MANAGER_DB"]
        else:
            del t.MEDIA_MANAGER_DB
        builtins.print, time.monotonic, asyncio.to_thread = keep_print, keep_mono, keep_thread
    for line, level in (db.logs if db else []):
        calls.append(["db_log", line, level])
    return {**case, "display": t.channel_display_name(destination), "channel_id": t.canonical_peer_id(destination), "result": result, "calls": calls}


def signatures():
    out = []
    for s in MESSAGES:
        m = message(s)
        if m is None:
            continue
        sig = t._transfer_duplicate_signature(m)
        out.append({"message": s, "signature": list(sig), "keys": dedupe.keys_json(t._transfer_duplicate_keys(m))})
    return out


CASES = [
    {"label": "no database"},
    {"label": "nothing saved", "rows": []},
    {"label": "saved hashes added", "rows": CATALOGUE},
    {"label": "saved index reused", "rows": CATALOGUE + [dedupe.state("COMPLETE")]},
    {"label": "saved index reused, slow clock", "rows": CATALOGUE + [dedupe.state("COMPLETE")], "step": 2.0},
    {"label": "no tables", "rows": [], "tables": False},
    {"label": "an empty destination", "messages": []},
    {"label": "many messages", "messages": [vid(i, name=f"v{i % 7}.mp4", duration=float(i % 5)) for i in range(1, 260)], "step": 0.05, "rows": CATALOGUE},
    {"label": "slow clock", "step": 1.5},
    {"label": "a second between readings", "step": 0.5},
    {"label": "read fails", "fail_after": 3, "error": {"class": "ConnectionError", "text": "down"}, "rows": CATALOGUE},
    {"label": "read fails at the end", "fail_after": len(MESSAGES), "error": {"class": "FloodWaitError", "text": "flood", "seconds": 4}},
]


def build() -> str:
    with tempfile.TemporaryDirectory() as base:
        _tpl, schema = caption_vectors.template(Path(base), dedupe.TABLES)
    data = {"schema": schema, "messages": MESSAGES, "signatures": signatures(), "cases": [run(c, schema) for c in CASES]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_transfer_destination_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
