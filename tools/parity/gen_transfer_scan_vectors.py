"""Record the transfer job's candidate scan (`media_manager/mm_vertical_mover.py`: `transfer_scan_candidates`) for
`ax_telegram::transfer_scan`.

The scan reuses a completed Archive X inventory when the catalogue (built from Archive X's own schema) has one, and otherwise reads
the channel window by window from a scripted fake client that fails where each case says. The job state, its saves, the pause check,
the clock and the prints are recorded.

`crates/ax-telegram/tests/transfer_scan.rs` replays them.

    python tools/parity/gen_transfer_scan_vectors.py            # rewrite the cases
    python tools/parity/gen_transfer_scan_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import contextlib
import copy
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

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "transfer_scan_cases.json"

import gen_mover_scan_vectors as scan  # noqa: E402
import gen_send_caption_vectors as caption_vectors  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

KEY = "-1002"
TABLES = ["media", "telegram_channel_registry_state", "telegram_document_locations"]


def state_row(status, high=0, channel=KEY):
    return (f"INSERT INTO telegram_channel_registry_state(channel_id,high_water_mark,last_scan_status,updated_at) "
            f"VALUES('{channel}',{high},'{status}','2026-01-01')")


def media(mid, status="NULL", duration="NULL", width="NULL", height="NULL", channel=KEY):
    return (f"INSERT INTO media(source_channel,source_message_id,filename,status,duration,width,height) "
            f"VALUES('{channel}',{mid},'v{mid}.mp4',{status},{duration},{width},{height})")


def location(mid, state="PRESENT", channel=KEY):
    return (f"INSERT INTO telegram_document_locations(channel_id,message_id,registry_key,location_state,last_seen_at) "
            f"VALUES('{channel}',{mid},'k{mid}','{state}','2026-01-01')")


INVENTORY = [state_row("COMPLETE", 77), media(1, duration=10, width=1080, height=1920), media(2, duration=4000, width=1920, height=1080),
             media(3), media(4, status="'SOURCE_DELETED'"), media(5, status="'READY'"), media(6), location(6), location(10), location(11, "GONE"),
             location(12), media(13, channel="-1009"), media(14), media(15), media(0)]


def run(case, schema):
    calls = []
    specs = case.get("messages", scan.MESSAGES)
    messages = [scan.message(s) for s in specs]
    by_id = {s["id"]: m for s, m in zip(specs, messages) if s}
    ids = [s["id"] if s else None for s in specs]
    plan = list(case.get("plan", []))
    connected = {"v": case.get("connected", True)}
    clock = {"t": 100.0}
    step = case.get("step", 0.3)
    db = None
    if case.get("catalogue") is not None:
        conn = sqlite3.connect(":memory:")
        conn.row_factory = sqlite3.Row
        for sql in schema + case["catalogue"]:
            conn.execute(sql)
        for sql in case.get("drop", []):
            conn.execute(sql)

        class Db:
            @contextlib.contextmanager
            def reading(self):
                yield conn

            def log(self, line, level="INFO"):
                calls.append(["db_log", line, level])
        db = Db()

    def monotonic():
        clock["t"] += step
        return clock["t"]

    class Client:
        def is_connected(self):
            calls.append(["is_connected", connected["v"]])
            return connected["v"]

        async def disconnect(self):
            calls.append(["disconnect"])
            connected["v"] = False

        async def get_messages(self, source, ids=None):
            calls.append(["get", list(ids)])
            if case.get("get_fails"):
                raise scan.make_error(case["get_fails"])
            return [by_id.get(i) for i in ids]

        def iter_messages(self, source, reverse=True, min_id=0, limit=None):
            calls.append(["iter", min_id, limit])
            p = plan.pop(0) if plan else None

            async def gen():
                start = 0
                for i, mid in enumerate(ids):
                    if mid is not None and mid <= min_id:
                        start = i + 1
                given = 0
                for m in messages[start:start + limit]:
                    if p and given == p.get("after", 0) and p.get("error"):
                        raise scan.make_error(p["error"])
                    given += 1
                    yield m
                if p and p.get("error") and given == p.get("after", 0):
                    raise scan.make_error(p["error"])
            return gen()

    async def connect(client, label="", **kw):
        calls.append(["connect", label])
        connected["v"] = True
        if case.get("connect_fails") and label in case["connect_fails"]:
            raise scan.make_error(case["connect_fails"][label])

    async def sleep(seconds):
        calls.append(["sleep", seconds])

    async def checkpoint():
        calls.append(["checkpoint"])

    saves = {"n": 0}

    def save(state):
        saves["n"] += 1
        calls.append(["save", copy.deepcopy(state)])
        if case.get("fail_save") == saves["n"]:
            raise OSError("disk full")

    had_db = hasattr(t, "MEDIA_MANAGER_DB")
    keep = {k: getattr(t, k, None) for k in ("connect_with_retry", "transfer_control_checkpoint", "transfer_job_state_save", "MEDIA_MANAGER_DB")}
    keep_print, keep_sleep, keep_mono, keep_flood = builtins.print, asyncio.sleep, time.monotonic, t._transfer_timing.TIMER.flood
    t.connect_with_retry, t.transfer_control_checkpoint, t.transfer_job_state_save = connect, checkpoint, save
    t.MEDIA_MANAGER_DB = db
    builtins.print = lambda *a, end="\n", flush=False, **k: calls.append(["print", " ".join(str(x) for x in a), end])
    time.monotonic = monotonic
    t._transfer_timing.TIMER.flood = lambda seconds: calls.append(["flood", seconds])
    state = copy.deepcopy(case.get("state", {}))
    try:
        t.asyncio.sleep = sleep
        loop = asyncio.new_event_loop()
        loop.time = keep_mono
        try:
            found = loop.run_until_complete(t.transfer_scan_candidates(
                Client(), SimpleNamespace(id=-1002), case.get("mode", "VIDEO"), case.get("orientation", "VERTICAL"),
                state=state, max_minutes=case.get("max"), resolution_filter=case.get("res", "ANY")))
        finally:
            loop.close()
        if found and isinstance(found[0], dict):
            result = {"manifest": found}
        else:
            result = {"ok": [m.id for m in found]}
    except BaseException as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": [type(exc).__name__, str(exc)]}
    finally:
        t.asyncio.sleep = keep_sleep
        for k, v in keep.items():
            setattr(t, k, v)
        if not had_db:
            del t.MEDIA_MANAGER_DB
        builtins.print, time.monotonic, t._transfer_timing.TIMER.flood = keep_print, keep_mono, keep_flood
    return {**case, "source_key": KEY, "result": result, "calls": calls, "final": state}


many = scan.many
vid = scan.vid
CASES = [
    {"label": "full scan, vertical"},
    {"label": "full scan, both", "orientation": "BOTH"},
    {"label": "full scan, horizontal files", "orientation": "HORIZONTAL", "mode": "FILE"},
    {"label": "full scan, another mode", "mode": "BOTH", "orientation": "BOTH"},
    {"label": "no catalogue table rows", "catalogue": []},
    {"label": "inventory not complete", "catalogue": [state_row("RUNNING")]},
    {"label": "inventory status lower case", "catalogue": [state_row("complete", 5), media(1), media(2)]},
    {"label": "inventory", "catalogue": INVENTORY},
    {"label": "inventory, both", "catalogue": INVENTORY, "orientation": "BOTH"},
    {"label": "inventory, files", "catalogue": INVENTORY, "mode": "FILE", "orientation": "BOTH"},
    {"label": "inventory, prefilter", "catalogue": INVENTORY, "max": 10.0},
    {"label": "inventory, prefilter by tier", "catalogue": INVENTORY, "res": "1080P", "orientation": "BOTH"},
    {"label": "inventory, many ids", "catalogue": [state_row("COMPLETE")] + [media(i) for i in range(100, 350)], "messages": many(250)},
    {"label": "inventory, nothing known", "catalogue": [state_row("COMPLETE", 9)]},
    {"label": "inventory, read fails", "catalogue": INVENTORY, "get_fails": {"class": "ConnectionError", "text": "down"}},
    {"label": "inventory, lookup fails", "catalogue": INVENTORY, "drop": ["DROP TABLE telegram_document_locations"]},
    {"label": "inventory, prefilter fails", "catalogue": INVENTORY + [media(20, width="'wide'", duration=5)], "max": 1.0},
    {"label": "inventory, state not an object", "catalogue": INVENTORY, "state": []},
    {"label": "inventory, save fails", "catalogue": INVENTORY, "fail_save": 1},
    {"label": "inventory, resumed manifest", "catalogue": INVENTORY, "state": {"scan_manifest": {KEY: [{"message_id": 1, "filename": "old"}, {"message_id": 0}, {}, {"message_id": None}]}}},
    {"label": "saved scan complete", "state": {"scan_manifest": {KEY: [{"message_id": 1}]}, "scan_progress": {KEY: {"complete": 1, "last_id": 9}}}},
    {"label": "saved scan complete, empty", "state": {"scan_progress": {KEY: {"complete": True}}}},
    {"label": "resume from saved progress", "state": {"scan_manifest": {KEY: [{"message_id": 6, "filename": "kept"}]}, "scan_progress": {KEY: {"last_id": 5}}},
     "orientation": "BOTH"},
    {"label": "progress of another source", "state": {"scan_progress": {"-1009": {"complete": True}}, "scan_manifest": {"-1009": [{"message_id": 1}]}}},
    {"label": "manifest section not an object", "state": {"scan_manifest": []}},
    {"label": "state not an object", "state": [1]},
    {"label": "two windows", "messages": many(450), "step": 0.25},
    {"label": "exactly one window", "messages": many(200), "step": 2.0},
    {"label": "disconnected at start", "connected": False},
    {"label": "dropped mid-window", "messages": many(250), "plan": [{"after": 120, "error": {"class": "ConnectionResetError", "text": "reset"}}]},
    {"label": "flood", "plan": [{"after": 2, "error": {"class": "FloodWaitError", "text": "flood", "seconds": 5}}]},
    {"label": "flood by text", "plan": [{"after": 0, "error": {"class": "RPCError", "text": "FLOOD_WAIT_3"}}]},
    {"label": "other error", "plan": [{"after": 4, "error": {"class": "ValueError", "text": "bad"}}]},
    {"label": "repeated drops", "plan": [{"after": 1, "error": {"class": "OSError", "text": "x"}}] * 10},
    {"label": "reconnect fails", "plan": [{"after": 1, "error": {"class": "OSError", "text": "x"}}],
     "connect_fails": {"transfer scan reconnect #1": {"class": "RuntimeError", "text": "no login"}}},
    {"label": "connect fails inside", "connected": False, "connect_fails": {"transfer scan reconnect #1": {"class": "ConnectionError", "text": "down"}}},
    {"label": "slow clock", "step": 40.0, "orientation": "BOTH"},
    {"label": "window save fails", "fail_save": 1},
    {"label": "final save fails", "fail_save": 2},
    {"label": "only empty messages", "messages": [None, None]},
    {"label": "rescanned ids are not doubled", "messages": [vid(1), vid(1), vid(2)], "orientation": "BOTH"},
]


def build() -> str:
    with tempfile.TemporaryDirectory() as base:
        _tpl, schema = caption_vectors.template(Path(base), TABLES)
    data = {"schema": schema, "messages": scan.MESSAGES, "cases": [run(c, schema) for c in CASES]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_transfer_scan_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
