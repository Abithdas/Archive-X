"""Record the sender's retries and upload stages (`engines/telegram_sender.py`: `_retry`, `_await_upload_stage`, `_upload_ledger_entry`,
`_signed_random_file_id`, `_is_missing_or_expired_upload`; `engines/media_utils.py`: `flood_wait_seconds`) for `ax_telegram::send_retry`.

Python sleeps, reads the clock and draws random bits itself. Here they are replaced while a case runs:
- `asyncio.sleep` records the pause and returns at once, and `TIMER.flood` records the FloodWait;
- in `_await_upload_stage`, `asyncio.wait` moves a fake clock on by its timeout, and the work finishes when that clock reaches the case's
  `finish` (never exactly on a tick, where the order would be a race);
- in the ledger, the monotonic clock is the case's `now` and the random bits come from a list.

`crates/ax-telegram/tests/send_retry.rs` replays them.

    python tools/parity/gen_send_retry_vectors.py            # rewrite the cases
    python tools/parity/gen_send_retry_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import json
import os
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "send_retry_cases.json"

from telegram_archive.engines import media_utils  # noqa: E402
from telegram_archive.engines import telegram_sender as ts  # noqa: E402
from telegram_archive.engines import transfer_timing  # noqa: E402


class Fault(Exception):
    def __init__(self, text: str, seconds=None, stop: bool = False):
        super().__init__(text)
        if seconds is not None:
            self.seconds = seconds
        self.stop = stop


def fault(spec: dict) -> Fault:
    return Fault(spec.get("text", ""), spec.get("seconds"), spec.get("stop", False))


FLOOD_TEXTS = [
    "", "FLOOD_WAIT_30", "flood_wait_7", "A wait of 45 seconds is required", "a  wait\tof 1 second", "FLOOD_PREMIUM_WAIT_12",
    "FLOOD_WAIT 3", "FLOOD_WAIT_", "FLOOD-WAIT-5", "x FLOOD_WAIT_4 then FLOOD_WAIT_9", "a wait of 2 seconds and FLOOD_WAIT_8",
    "FLOOD_WAIT_999999999999999999999999", "a wait of seconds", "Telegram asked to wait 30 s (FLOOD_WAIT)", "SLOWMODE_WAIT_10",
]
FLOODS = [{"text": t} for t in FLOOD_TEXTS] + [
    {"text": "", "seconds": 20}, {"text": "FLOOD_WAIT_30", "seconds": 5}, {"text": "FLOOD_WAIT_30", "seconds": 0},
    {"text": "FLOOD_WAIT_30", "seconds": -4}, {"text": "", "seconds": 91},
]

UPLOAD_ERRORS = [
    ("FilePartMissingError", "The file part 3 is missing (caused by SaveBigFilePartRequest)"), ("RPCError", "FILE_PART_3_MISSING"),
    ("RPCError", "FILE_PARTS_EXPIRED"), ("RPCError", "FILE_PART_EXPIRED"), ("RPCError", "file_part_12_missing"),
    ("FilePartsInvalidError", "The number of file parts is invalid"), ("RPCError", "FILE_PARTS_INVALID"), ("RPCError", "file part missing"),
    ("RPCError", "Upload file expired"), ("RPCError", "FILE_PART_X_MISSING"), ("RPCError", "FILE_PART_MISSINGNO"), ("FilePart7Expired", ""),
    ("RPCError", "FILE_REFERENCE_EXPIRED"), ("RPCError", "FILE_PART_SIZE_INVALID"), ("TimeoutError", ""), ("RPCError", "FILE PARTS EXPIRED"),
    ("RPCError", "file-part-missing"), ("RPCError", "FILE_PART_٣_MISSING"), ("RPCError", "straße FILE_PART_MISSING"), ("RPCError", "FILE_PART_É_MISSING"), ("RPCError", "FILE_PARTS_Ω_INVALID"),
]

RETRIES = [
    {"label": "first try", "attempts": 3, "outcomes": [{"ok": 1}]},
    {"label": "two faults then through", "attempts": 3, "outcomes": [{"error": {"text": "timeout"}}, {"error": {"text": "reset"}}, {"ok": 2}]},
    {"label": "every try fails", "attempts": 3, "outcomes": [{"error": {"text": "a"}}, {"error": {"text": "b"}}, {"error": {"text": "c"}}]},
    {"label": "a short FloodWait waited", "attempts": 3, "outcomes": [{"error": {"text": "FLOOD_WAIT_10"}}, {"ok": 3}]},
    {"label": "the longest FloodWait waited", "attempts": 2, "outcomes": [{"error": {"text": "", "seconds": 90}}, {"ok": 4}]},
    {"label": "a long FloodWait returned", "attempts": 5, "outcomes": [{"error": {"text": "FLOOD_WAIT_91"}}, {"ok": 5}]},
    {"label": "stop_if", "attempts": 5, "stop_if": True, "outcomes": [{"error": {"text": "x"}}, {"error": {"text": "y", "stop": True}}, {"ok": 6}]},
    {"label": "stop_if not given", "attempts": 5, "outcomes": [{"error": {"text": "y", "stop": True}}, {"ok": 7}]},
    {"label": "no attempts still tries once", "attempts": 0, "outcomes": [{"error": {"text": "x"}}, {"ok": 8}]},
    {"label": "negative attempts", "attempts": -3, "outcomes": [{"ok": 9}]},
    {"label": "the pause grows to its ceiling", "attempts": 8, "base_delay": 2.5, "max_delay": 12.0,
     "outcomes": [{"error": {"text": "e"}}] * 7 + [{"ok": 10}]},
    {"label": "a FloodWait on the last try", "attempts": 2, "outcomes": [{"error": {"text": "e"}}, {"error": {"text": "FLOOD_WAIT_3"}}]},
    {"label": "FloodWait then faults", "attempts": 4, "base_delay": 0.5, "max_delay": 30.0,
     "outcomes": [{"error": {"text": "e"}}, {"error": {"text": "A wait of 2 seconds is required"}}, {"error": {"text": "e"}}, {"ok": 11}]},
    {"label": "no pause", "attempts": 3, "base_delay": 0.0, "max_delay": 0.0, "outcomes": [{"error": {"text": "e"}}, {"ok": 12}]},
]

STAGES = [
    {"label": "done before the first tick", "interval": 15.0, "finish": 3.0, "status": "yes"},
    {"label": "three ticks", "interval": 15.0, "finish": 50.0, "status": "yes"},
    {"label": "short ticks", "interval": 0.4, "finish": 2.3, "status": "yes"},
    {"label": "a tick of no time", "interval": 0.0, "finish": 0.0035, "status": "yes"},
    {"label": "no status", "interval": 15.0, "finish": 40.0, "status": "no"},
    {"label": "a status that fails", "interval": 10.0, "finish": 25.0, "status": "raises"},
    {"label": "long", "interval": 15.0, "finish": 200.0, "status": "yes"},
]

LEDGER = [
    {"op": "write", "file": "a.mp4", "bytes": 10, "mtime_ns": 1_700_000_000_000_000_000},
    {"op": "write", "file": "b.mp4", "bytes": 20, "mtime_ns": 1_700_000_000_000_000_000},
    {"op": "entry", "file": "a.mp4", "size": 10, "big": False, "now": 100.0},
    {"op": "confirm", "file": "a.mp4", "size": 10, "big": False, "now": 101.0, "parts": [0, 2]},
    {"op": "entry", "file": "a.mp4", "size": 10, "big": False, "now": 500.0},
    {"op": "entry", "file": "a.mp4", "size": 10, "big": True, "now": 501.0},
    {"op": "entry", "file": "a.mp4", "size": 11, "big": False, "now": 502.0},
    {"op": "entry", "file": "./a.mp4", "size": 10, "big": False, "now": 503.0},
    {"op": "entry", "file": "b.mp4", "size": 20, "big": True, "now": 504.0},
    {"op": "write", "file": "a.mp4", "bytes": 10, "mtime_ns": 1_700_000_000_000_000_100},
    {"op": "entry", "file": "a.mp4", "size": 10, "big": False, "now": 600.0},
    {"op": "entry", "file": "b.mp4", "size": 20, "big": True, "now": 1404.0},
    {"op": "entry", "file": "b.mp4", "size": 20, "big": True, "now": 2304.5},
    {"op": "entry", "file": "missing.mp4", "size": 1, "big": False, "now": 2305.0},
    {"op": "entry", "file": "missing.mp4", "size": 1, "big": False, "now": 9999.0},
    {"op": "write", "file": "c.mp4", "bytes": 5, "mtime_ns": 1_700_000_000_000_000_000},
    {"op": "mkdir", "file": "sub"},
    {"op": "entry", "file": "c.mp4", "size": 5, "big": False, "now": 10000.0},
    {"op": "entry", "file": "sub/../c.mp4", "size": 5, "big": False, "now": 10800.0},
    {"op": "entry", "file": "c.mp4", "size": 5, "big": False, "now": 11500.0},
]
RANDOM_BITS = [5, (1 << 63), (1 << 64) - 1, (1 << 63) - 1, 123456789, 0, 42, 7, 8, 9]


async def run_retry(case: dict) -> dict:
    outcomes = list(case["outcomes"])
    sleeps: list[float] = []
    floods: list[int] = []
    calls = 0

    async def attempt():
        nonlocal calls
        o = outcomes[calls]
        calls += 1
        if "ok" in o:
            return o["ok"]
        raise fault(o["error"])

    async def sleep(seconds):
        sleeps.append(float(seconds))

    class Timer:
        def flood(self, seconds):
            floods.append(int(seconds))

    saved_sleep, saved_timer = asyncio.sleep, transfer_timing.TIMER
    asyncio.sleep, transfer_timing.TIMER = sleep, Timer()
    try:
        kwargs = {k: case[k] for k in ("base_delay", "max_delay") if k in case}
        if case.get("stop_if"):
            kwargs["stop_if"] = lambda e: getattr(e, "stop", False)
        try:
            result = {"ok": await ts._retry(attempt, case["attempts"], **kwargs)}
        except Fault as e:
            result = {"error": str(e)}
    finally:
        asyncio.sleep, transfer_timing.TIMER = saved_sleep, saved_timer
    return {**case, "result": result, "sleeps": sleeps, "floods": floods, "calls": calls}


async def run_stage(case: dict) -> dict:
    clock = 0.0
    done = asyncio.Event()
    messages: list[str] = []
    real_wait = asyncio.wait

    async def work():
        await done.wait()
        return "sent"

    async def wait(tasks, timeout=None):
        nonlocal clock
        clock += timeout
        if clock >= case["finish"]:
            done.set()
            await real_wait(tasks)
            return set(tasks), set()
        return set(), set(tasks)

    def status(message, wait_seconds):
        assert wait_seconds == 0
        messages.append(message)
        if case["status"] == "raises":
            raise RuntimeError("the status could not be saved")

    saved_wait, saved_monotonic = asyncio.wait, time.monotonic
    asyncio.wait, time.monotonic = wait, (lambda: clock)
    try:
        if case["status"] == "no":
            done.set()
            result = await ts._await_upload_stage(work, None, "Registering the cover", interval_seconds=case["interval"])
        else:
            result = await ts._await_upload_stage(work, status, "Registering the cover", interval_seconds=case["interval"])
    finally:
        asyncio.wait, time.monotonic = saved_wait, saved_monotonic
    return {**case, "messages": messages, "result": result}


def run_ledger(folder: Path) -> list:
    bits = iter(RANDOM_BITS)
    now = [0.0]
    saved_rand, saved_monotonic = ts.secrets.randbits, time.monotonic
    ts.secrets.randbits = lambda n: next(bits)
    time.monotonic = lambda: now[0]
    ts._UPLOAD_LEDGER.clear()
    out = []
    cwd = os.getcwd()
    os.chdir(folder)
    try:
        for step in LEDGER:
            step = dict(step)
            if step["op"] == "mkdir":
                (folder / step["file"]).mkdir()
                out.append(step)
                continue
            if step["op"] == "write":
                p = folder / step["file"]
                p.write_bytes(b"x" * step["bytes"])
                os.utime(p, ns=(step["mtime_ns"], step["mtime_ns"]))
                out.append(step)
                continue
            now[0] = step["now"]
            try:
                _key, entry = ts._upload_ledger_entry(Path(step["file"]), step["size"], step["big"])
            except OSError as e:
                out.append({**step, "error": type(e).__name__, "kept": len(ts._UPLOAD_LEDGER)})
                continue
            if step["op"] == "confirm":
                entry["confirmed"].update(step["parts"])
            out.append({**step, "file_id": entry["file_id"], "confirmed": sorted(entry["confirmed"]), "kept": len(ts._UPLOAD_LEDGER)})
    finally:
        os.chdir(cwd)
        ts.secrets.randbits, time.monotonic = saved_rand, saved_monotonic
        ts._UPLOAD_LEDGER.clear()
    return out


async def record() -> dict:
    return {
        "constants": {"inline_max": ts.FLOODWAIT_INLINE_MAX_SECONDS, "part_bytes": ts.UPLOAD_PART_BYTES, "small_file": ts.UPLOAD_SMALL_FILE_BYTES,
                      "stall": ts.UPLOAD_PART_STALL_SECONDS, "max_attempts": ts.UPLOAD_PART_MAX_ATTEMPTS, "max_workers": ts.UPLOAD_MAX_WORKERS,
                      "resume_ttl": ts.UPLOAD_RESUME_TTL_SECONDS},
        "floods": [{**f, "flood": media_utils.flood_wait_seconds(fault(f))} for f in FLOODS],
        "uploads": [{"type": t, "text": x, "missing": ts._is_missing_or_expired_upload(type(t, (Exception,), {})(x))} for t, x in UPLOAD_ERRORS],
        "retries": [await run_retry(c) for c in RETRIES],
        "stages": [await run_stage(c) for c in STAGES],
        "random_bits": [str(b) for b in RANDOM_BITS],
    }


def main() -> int:
    cases = asyncio.run(record())
    with tempfile.TemporaryDirectory(prefix="ax-send-retry-") as tmp:
        cases["ledger"] = run_ledger(Path(tmp))
    text = json.dumps(cases, sort_keys=True, indent=1, ensure_ascii=False) + "\n"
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
