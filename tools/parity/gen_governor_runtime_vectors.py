"""Record how long Python's `TransferGovernor` slots make a caller wait, on a virtual clock.

    python tools/parity/gen_governor_runtime_vectors.py          # rewrite crates/ax-jobs/tests/governor_runtime_cases.json
    python tools/parity/gen_governor_runtime_vectors.py --check  # fail if the file is out of date

Every wait inside the governor's module moves a fake clock instead of waiting: `asyncio.sleep(d)` moves it by `d`, and a condition's
`wait(timeout)` by `timeout` (nothing else would wake it). So a slot that has to sit out a FloodWait, the spacing between requests, a
paused lane or a playback stream until it stalls returns at once, and the time it would have taken is what is recorded. Each slot
operation enters the real context manager (`telegram_rpc_slot`, `telegram_range_slot` ...), records the time it took and the governor's
`snapshot()` inside, then leaves and records the snapshot again. `crates/ax-jobs/tests/governor_runtime.rs` replays the scenarios on
`ax_jobs::governor_runtime` with tokio's paused clock.

A scenario must never wait on another slot holder: nothing in a recording can release one, so that wait would never end.
"""
import asyncio
import contextlib
import json
import sys
import threading
import types
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-jobs" / "tests" / "governor_runtime_cases.json"

WALL0 = 1_930_713_967.0
MONO0 = 5_000.0
MIB = 1024 * 1024

CONFIG = {
    "PLAYBACK_FOREGROUND_RANGE_INTERVAL_SECONDS": 0.02, "TELEGRAM_FINGERPRINT_CONCURRENCY": 4, "PLAYBACK_FOREGROUND_RPC_INTERVAL_SECONDS": 0.02,
    "TRANSFER_GOVERNOR_PLAYBACK_DEADLINE_SECONDS": 3.0,
}


def rpc(playback=False):
    return {"op": "slot", "slot": "rpc", "playback": playback}


def rng(size=5, allow=False):
    return {"op": "slot", "slot": "range", "size": size, "allow": allow}


def prange(deadline=None):
    return {"op": "slot", "slot": "playback_range", "deadline": deadline}


def file(size=5, dc=2, allow=False):
    return {"op": "slot", "slot": "file", "size": size, "dc": dc, "allow": allow}


def slot(name):
    return {"op": "slot", "slot": name}


def adv(s):
    return {"op": "advance", "seconds": s}


SCENARIOS = {
    "the spacing between requests": [
        rpc(), rpc(), rpc(), adv(1), rpc(), adv(0.05), rpc(),
        rng(), rng(), rng(25 * MIB), adv(0.5), rng(),
        rpc(True), rpc(True), rpc(True), prange(), prange(), adv(0.01), prange(),
        {"op": "rpc_ok", "elapsed": 0.1}, rpc(), rpc(),
    ],
    "a FloodWait or a network error holds requests back": [
        {"op": "floodwait", "seconds": 3, "kind": "rpc", "request": "messages.GetHistory"}, rpc(), rpc(True), prange(),
        {"op": "floodwait", "seconds": 2.5, "kind": "range", "request": "GetFileRequest"}, rpc(), rng(), prange(), file(),
        {"op": "neterr", "message": "Connection reset"}, rpc(), rpc(True), prange(0.5),
        adv(30), {"op": "floodwait", "seconds": 7, "kind": "playback", "request": None}, prange(), rpc(True),
        {"op": "floodwait", "seconds": 2, "kind": "rpc", "request": None}, rpc(True), rpc(),
    ],
    "a FloodWait on one download lane": [
        {"op": "dl_flood", "seconds": 2, "lane": "fingerprint"}, slot("fingerprint"), slot("fingerprint"),
        {"op": "dl_flood", "seconds": 4, "lane": "range"}, slot("fingerprint"), rng(), file(),
        {"op": "dl_flood", "seconds": 1.3, "lane": "fingerprint"}, adv(0.4), slot("fingerprint"),
    ],
    "playback holds background traffic back until its stream stalls": [
        {"op": "p_enter"}, {"op": "stall_after", "seconds": 10},
        rpc(), rpc(True), slot("upload"), rng(5, True), prange(),
        {"op": "stall_after", "seconds": 4}, rng(), {"op": "stall_after", "seconds": 3}, file(), file(5, 2, True),
        {"op": "stall_after", "seconds": 2.1}, slot("transfer"), {"op": "stall_after", "seconds": 1}, slot("fingerprint"),
        {"op": "policy", "blocks": False}, rpc(), {"op": "policy", "blocks": True}, {"op": "p_exit"}, rpc(), rng(),
    ],
    "the upload lane": [
        slot("upload"), {"op": "upload_flood", "seconds": 3, "request": "SaveFilePartRequest"}, slot("upload"),
        {"op": "upload_flood", "seconds": 1, "request": None}, adv(0.3), slot("upload"), {"op": "pause", "paused": True}, slot("upload"), rpc(True),
        {"op": "pause", "paused": False}, rpc(),
    ],
    "slots held open": [
        {"op": "hold", "id": "u1", "slot": slot("upload")}, {"op": "hold", "id": "u2", "slot": slot("upload")},
        {"op": "hold", "id": "t1", "slot": slot("transfer")}, {"op": "hold", "id": "t2", "slot": slot("transfer")},
        {"op": "hold", "id": "f1", "slot": file(5, 3)}, {"op": "hold", "id": "f2", "slot": file(25 * MIB, 3)},
        {"op": "hold", "id": "r1", "slot": rng(5)}, {"op": "hold", "id": "r2", "slot": rng(25 * MIB)},
        {"op": "hold", "id": "p1", "slot": prange()}, {"op": "hold", "id": "p2", "slot": prange(0)},
        {"op": "hold", "id": "g1", "slot": slot("fingerprint")}, {"op": "hold", "id": "c1", "slot": rpc(True)},
        {"op": "hold", "id": "c0", "slot": rpc()},
        {"op": "drop", "id": "u1"}, {"op": "drop", "id": "t2"}, {"op": "drop", "id": "f1"}, {"op": "drop", "id": "r1"},
        {"op": "drop", "id": "p1"}, {"op": "drop", "id": "g1"}, {"op": "drop", "id": "c1"}, {"op": "drop", "id": "c0"},
        {"op": "drop", "id": "u2"}, {"op": "drop", "id": "t1"}, {"op": "drop", "id": "f2"}, {"op": "drop", "id": "r2"}, {"op": "drop", "id": "p2"},
    ],
}


class FakeDb:
    def __init__(self):
        self.lines = []

    def log(self, message, level="INFO"):
        self.lines.append([level, message])


def run_scenario(ops):
    from telegram_archive import config
    for k, v in CONFIG.items():
        assert getattr(config, k) == v, (k, getattr(config, k))
    from telegram_archive.core import governor as module
    clock = {"t": 0.0}

    def advance(d):
        clock["t"] += max(0.0, float(d or 0.0))

    class VirtualCondition(threading.Condition):
        def wait(self, timeout=None):
            assert timeout is not None, "a wait with no timeout would never end here"
            advance(timeout)
            return False

    real_sleep = asyncio.sleep

    async def sleep(delay, *a, **k):
        advance(delay)
        return await real_sleep(0)

    module.time = types.SimpleNamespace(time=lambda: WALL0 + clock["t"], monotonic=lambda: MONO0 + clock["t"],
                                        sleep=lambda d: advance(d))
    module.asyncio = types.SimpleNamespace(**{k: getattr(asyncio, k) for k in dir(asyncio) if not k.startswith("__")})
    module.asyncio.sleep = sleep
    db = FakeDb()
    g = module.TransferGovernor(db)
    g._rpc_cond = VirtualCondition(threading.RLock())
    g._playback_rpc_lock = VirtualCondition(threading.RLock())
    g._range_cond = VirtualCondition(threading.Lock())
    g._global_range_cond = VirtualCondition(threading.RLock())
    g._upload_cond = VirtualCondition(threading.RLock())
    g._playback_cond = VirtualCondition(threading.RLock())

    def context(spec):
        name = spec["slot"]
        if name == "rpc":
            return g.telegram_rpc_slot(playback=spec["playback"])
        if name == "range":
            return g.telegram_range_slot(file_size=spec["size"], allow_during_playback=spec["allow"])
        if name == "playback_range":
            return g.telegram_playback_range_slot(deadline_seconds=spec["deadline"])
        if name == "file":
            return g.telegram_file_slot(file_size=spec["size"], dc_id=spec["dc"], allow_during_playback=spec["allow"])
        if name == "fingerprint":
            return g.telegram_fingerprint_slot()
        if name == "transfer":
            return g.telegram_transfer_slot()
        if name == "upload":
            return g.telegram_upload_slot()
        raise AssertionError(name)

    async def go():
        held = {}
        steps = []
        for op in ops:
            name = op["op"]
            step = dict(op)
            before = len(db.lines)
            if name == "advance":
                advance(op["seconds"])
            elif name == "p_enter":
                g.playback_enter()
            elif name == "p_exit":
                g.playback_exit()
            elif name == "policy":
                g.set_playback_policy(op["blocks"])
            elif name == "pause":
                g.set_background_paused(op["paused"])
            elif name == "stall_after":
                # the resource manager's playback_stalled, for a stream that stops delivering now
                until = clock["t"] + op["seconds"]
                g.stall_probe = lambda until=until: clock["t"] > until
            elif name == "floodwait":
                g.note_floodwait(op["seconds"], op["kind"], op["request"])
            elif name == "dl_flood":
                g.note_download_floodwait(op["seconds"], lane=op["lane"])
            elif name == "upload_flood":
                g.note_upload_floodwait(op["seconds"], op["request"])
            elif name == "neterr":
                g.note_network_error(op["message"])
            elif name == "rpc_ok":
                g.note_rpc_success(op["elapsed"])
            elif name in ("slot", "hold"):
                spec = op if name == "slot" else op["slot"]
                stack = contextlib.AsyncExitStack()
                started = clock["t"]
                await stack.enter_async_context(context(spec))
                step["elapsed"] = round(clock["t"] - started, 6)
                step["inside"] = g.snapshot()
                if name == "slot":
                    await stack.aclose()
                else:
                    held[op["id"]] = stack
            elif name == "drop":
                await held.pop(op["id"]).aclose()
            else:
                raise AssertionError(name)
            step["logs"] = db.lines[before:]
            step["at"] = round(clock["t"], 6)
            step["snapshot"] = g.snapshot()
            steps.append(step)
        assert not held, held
        return steps

    return asyncio.run(go())


def build():
    out = {"config": CONFIG, "wall0": WALL0, "mono0": MONO0, "scenarios": {}}
    for name, ops in SCENARIOS.items():
        out["scenarios"][name] = run_scenario(ops)
    return json.dumps(out, indent=1, sort_keys=True) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text() != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_governor_runtime_vectors.py")
        print("up to date")
        return
    OUT.write_text(text)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
