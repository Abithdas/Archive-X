"""Record the transfer job's work before any upload (`media_manager/mm_vertical_mover.py`: `PrefetchSaver`, `_prefilter_known_ids`,
`transfer_prefetch_metadata`) for `ax_telegram::transfer_prefetch`.

The prefilter runs on a catalogue built from Archive X's own schema; the prefetch's caption, snapshot cache, pause check, state save
and clock are stand-ins that answer as each case says.

`crates/ax-telegram/tests/transfer_prefetch.rs` replays them.

    python tools/parity/gen_transfer_prefetch_vectors.py            # rewrite the cases
    python tools/parity/gen_transfer_prefetch_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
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

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "transfer_prefetch_cases.json"

import gen_mover_scan_vectors as scan_vectors  # noqa: E402
import gen_send_caption_vectors as caption_vectors  # noqa: E402
from telegram_archive.engines import thumbnail_cache  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

KEY = "-1002"


def media(mid, duration="NULL", width="NULL", height="NULL", channel=KEY):
    return (f"INSERT INTO media(source_channel,source_message_id,filename,duration,width,height) "
            f"VALUES('{channel}',{mid},'v{mid}.mp4',{duration},{width},{height})")


ROWS = [media(1, 600, 1920, 1080), media(2, 3000, 1080, 1920), media(3, 0, 0, 0), media(4, "'abc'", 720, 1280), media(5, 59.9, 3840, 2160),
        media(6, 120, 640, 360), media(7), media(8, 7200, 1280, 1280), media(9, 30, 1080, 1920, channel="-1009"), media(10, "'1e400'", 100, 50),
        media(11, 30, "'1080'", "'1920.0'"), media(12, 10, 1, 1)]

PREFILTERS = [
    {"ids": [], "max": 10.0},
    {"ids": [1, 2, 3], "max": None, "res": "ANY", "orient": "BOTH"},
    {"ids": [1, 2, 3], "max": None, "res": None, "orient": None},
    {"ids": [1, 2, 3], "max": None, "res": "", "orient": "both"},
    {"ids": list(range(1, 14)), "max": 10.0},
    {"ids": list(range(1, 14)), "max": 1.0},
    {"ids": list(range(1, 14)), "max": None, "orient": "vertical"},
    {"ids": list(range(1, 14)), "max": None, "orient": "HORIZONTAL"},
    {"ids": list(range(1, 14)), "max": None, "res": "4K"},
    {"ids": list(range(1, 14)), "max": None, "res": "1080P"},
    {"ids": list(range(1, 14)), "max": 50.0, "res": "720P", "orient": "VERTICAL"},
    {"ids": [9, 99], "max": 0.1},
    {"ids": list(range(1, 1203)), "max": 5.0},
]


def prefilters(schema):
    conn = sqlite3.connect(":memory:")
    conn.row_factory = sqlite3.Row
    for sql in schema + ROWS:
        conn.execute(sql)
    out = []
    for p in PREFILTERS:
        args = (conn, KEY, p["ids"], p.get("max"), p.get("res", "ANY"), p.get("orient", "BOTH"))
        try:
            ids, dropped = t._prefilter_known_ids(*args)
            out.append({**p, "ok": [ids, dropped]})
        except Exception as exc:  # noqa: BLE001 - every failure is recorded
            out.append({**p, "error": [type(exc).__name__, str(exc)]})
    bad = sqlite3.connect(":memory:")
    bad.row_factory = sqlite3.Row
    for sql in schema + [media(1, 10, "'wide'", 100)]:
        bad.execute(sql)
    for orient in ("VERTICAL", "BOTH", "HORIZONTAL"):
        try:
            limit = None if orient == "HORIZONTAL" else 1.0
            ok = list(t._prefilter_known_ids(bad, KEY, [1], limit, "ANY", "BOTH" if limit is None else orient))
            out.append({"bad_width": True, "ids": [1], "max": limit, "orient": "BOTH" if limit is None else orient, "ok": ok})
        except Exception as exc:  # noqa: BLE001
            out.append({"bad_width": True, "ids": [1], "max": 1.0 if orient != "HORIZONTAL" else None, "orient": orient if orient != "HORIZONTAL" else "BOTH",
                        "error": [type(exc).__name__, str(exc)]})
    return out


def savers():
    out = []
    for every_items, every_seconds, ticks in [(3, 100.0, [0, 0, 0, 0, 0, 0, 0]), (200, 5.0, [1, 2, 3, 4, 10, 11]), (1, 0.0, [0, 0]),
                                              (5, 2.0, [0.5, 0.5, 1.0, 0.4, 3.0])]:
        clock = {"t": 0.0}
        seq = list(ticks)
        log = []

        def tick():
            if seq:
                clock["t"] += seq.pop(0)
            return clock["t"]
        saver = t.PrefetchSaver(lambda: log.append(["save", clock["t"]]), every_items=every_items, every_seconds=every_seconds, clock=tick)
        for _ in range(len(ticks)):
            saver.item_done()
            log.append(["item", saver.saves])
        saver.flush()
        log.append(["flush", saver.saves])
        saver.flush()
        log.append(["flush", saver.saves])
        out.append({"every_items": every_items, "every_seconds": every_seconds, "ticks": ticks, "log": log})
    return out


VA = "DocumentAttributeVideo"


def vid(mid, w=1080, h=1920, name=None, size=5 * 1024 * 1024):
    return {"id": mid, "video": True, "document": [{"class": VA, "w": w, "h": h}], "file": {"name": name, "mime": "video/mp4", "size": size}}


VIDEOS = [vid(1, name="One.mp4"), vid(2, 1920, 1080, name="Two.mkv", size=1536), vid(3, 0, 0, name=None, size=0), vid(4, name="Four.avi")]


def prefetch(case):
    calls = []
    clock = {"t": 50.0}
    captions = case.get("captions", {})
    snapshots = case.get("snapshots", {})

    def monotonic():
        clock["t"] += case.get("step", 0.25)
        return clock["t"]

    async def caption(db, source, message):
        calls.append(["caption", message.id])
        a = captions.get(str(message.id), f"Caption {message.id}")
        if isinstance(a, str) and a.startswith("error:"):
            _, cls, text = a.split(":", 2)
            raise (getattr(builtins, cls, None) or type(cls, (Exception,), {}))(text)
        return a

    def snapshot(db, source_id, message_id):
        calls.append(["snapshot", source_id, message_id])
        a = snapshots.get(str(message_id), False)
        if isinstance(a, str) and a.startswith("error:"):
            _, cls, text = a.split(":", 2)
            raise (getattr(builtins, cls, None) or type(cls, (Exception,), {}))(text)
        return a

    async def checkpoint():
        calls.append(["checkpoint"])

    saves = {"n": 0}

    def save(state):
        saves["n"] += 1
        calls.append(["save", copy.deepcopy(state)])
        if case.get("fail_save") == saves["n"]:
            raise OSError("disk full")

    async def to_thread(fn, *a, **k):
        return fn(*a, **k)

    keep = {"_prepare_transfer_catalogue_caption": t._prepare_transfer_catalogue_caption, "transfer_control_checkpoint": t.transfer_control_checkpoint,
            "transfer_job_state_save": t.transfer_job_state_save}
    keep_snap, keep_print, keep_mono, keep_thread = thumbnail_cache.playback_snapshot_cached_sync, builtins.print, time.monotonic, asyncio.to_thread
    t._prepare_transfer_catalogue_caption, t.transfer_control_checkpoint, t.transfer_job_state_save = caption, checkpoint, save
    thumbnail_cache.playback_snapshot_cached_sync = snapshot
    builtins.print = lambda *a, end="\n", flush=False, **k: calls.append(["print", " ".join(str(x) for x in a), end])
    time.monotonic = monotonic
    asyncio.to_thread = to_thread
    state = copy.deepcopy(case.get("state", {}))
    messages = [scan_vectors.message(s) for s in case.get("videos", VIDEOS)]
    source = SimpleNamespace(id=-1002)
    try:
        # The event loop keeps the real clock, so only the prefetch's own readings move the fake one.
        loop = asyncio.new_event_loop()
        loop.time = keep_mono
        try:
            loop.run_until_complete(t.transfer_prefetch_metadata(None, source, messages, state, db=object() if case.get("db", True) else None))
        finally:
            loop.close()
        error = None
    except BaseException as exc:  # noqa: BLE001 - every failure is recorded
        error = [type(exc).__name__, str(exc)]
    finally:
        t._prepare_transfer_catalogue_caption, t.transfer_control_checkpoint, t.transfer_job_state_save = (
            keep["_prepare_transfer_catalogue_caption"], keep["transfer_control_checkpoint"], keep["transfer_job_state_save"])
        thumbnail_cache.playback_snapshot_cached_sync, builtins.print, time.monotonic, asyncio.to_thread = keep_snap, keep_print, keep_mono, keep_thread
    return {**case, "source_key": t.canonical_peer_id(source), "error": error, "calls": calls, "final": state}


PREFETCHES = [
    {"label": "four videos", "snapshots": {"2": True, "4": "yes"}},
    {"label": "no database", "db": False, "step": 0.1},
    {"label": "nothing to prepare", "videos": []},
    {"label": "caption fails", "captions": {"2": "error:RuntimeError:no metadata"}},
    {"label": "snapshot read fails", "snapshots": {"3": "error:OSError:locked"}},
    {"label": "empty caption", "captions": {"1": ""}},
    {"label": "caption not text", "captions": {"1": {"a": 1}}},
    {"label": "reuses ready entries", "state": {"metadata_prefetch": {
        "-1002:1": {"caption": "kept", "status": "READY", "x": 1}, "-1002:2": {"caption": "", "status": "READY"},
        "-1002:3": {"caption": "c", "status": "PARTIAL", "error": "old"}}}},
    {"label": "manifest counts", "state": {"scan_manifest": {"-1002": [1, 2, 3, 4, 5, 6], "-1009": [{"a": 1}], "x": "ab"}}},
    {"label": "empty manifest", "state": {"scan_manifest": {}}},
    {"label": "manifest of empties", "state": {"scan_manifest": {"a": []}}},
    {"label": "twelve videos", "videos": [vid(i, name=f"v{i}.mp4") for i in range(1, 13)]},
    {"label": "slow clock saves", "videos": [vid(i) for i in range(1, 8)], "step": 2.0},
    {"label": "save fails", "videos": [vid(i) for i in range(1, 8)], "step": 2.0, "fail_save": 1},
    {"label": "final save fails", "fail_save": 2, "step": 10.0},
    {"label": "two different failures", "videos": [vid(i) for i in range(1, 13)], "state": {"metadata_prefetch": {"-1002:5": "x"}}, "step": 0.1},
    {"label": "an entry not an object", "state": {"metadata_prefetch": {"-1002:9": ["x"]}}},
    {"label": "prefetch not an object", "state": {"metadata_prefetch": []}},
    {"label": "state not an object", "state": []},
]


def build() -> str:
    with tempfile.TemporaryDirectory() as base:
        _tpl, schema = caption_vectors.template(Path(base), ["media"])
    data = {"schema": schema, "rows": ROWS, "key": KEY, "prefilters": prefilters(schema), "savers": savers(),
            "prefetches": [prefetch(c) for c in PREFETCHES], "default_videos": VIDEOS}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_transfer_prefetch_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
