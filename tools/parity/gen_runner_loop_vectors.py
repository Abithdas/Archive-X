"""Record the Media Manager runner's thread body and job loop (`media_manager/runner.py`: `MediaManagerRunner._thread_main`,
`run_job`), for `ax_telegram::runner_loop`.

- `thread`: the real `_thread_main` with a stand-in `_load_module` (the case's preflight and startup errors) and a stand-in workflow
  that ends as the case says; what was printed and logged, and the error kept.
- `job`: the real `run_job` with a stand-in job context and a stand-in thread. Each half-second sleep moves the runner to the case's
  next state (its counts, question, live line, operation, error); the thread is alive while states remain. The checkpoint stops the
  job at the tick the case names. What is kept: every report, heartbeat, checkpoint, sleep and stop, the thread started (its mode
  and settings) and the result.
`crates/ax-telegram/tests/runner_loop.rs` replays them.

    python tools/parity/gen_runner_loop_vectors.py            # rewrite the cases
    python tools/parity/gen_runner_loop_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import contextlib
import json
import sys
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(Path(__file__).resolve().parent))
OUT = ROOT / "crates" / "ax-telegram" / "tests" / "runner_loop_cases.json"

import gen_runner_host_vectors as rh  # noqa: E402
from telegram_archive.jobs.context import JobCancelled  # noqa: E402
from telegram_archive.media_manager import runner  # noqa: E402

patched = rh.patched


def raise_end(end):
    if end is None:
        return
    cls, text = end
    if cls == "CancelledError":
        raise asyncio.CancelledError()
    if cls == "MediaManagerStopped":
        raise runner.MediaManagerStopped()
    raise {"RuntimeError": RuntimeError, "OSError": OSError, "ValueError": ValueError, "KeyboardInterrupt": KeyboardInterrupt}[cls](text)


THREAD = [
    {"name": "a workflow that ends", "preflight": rh.pre()},
    {"name": "no PyAV, with FFmpeg", "preflight": rh.pre(av=False)},
    {"name": "no PyAV, no FFmpeg", "preflight": rh.pre(av=False, ffmpeg=None)},
    {"name": "no PyAV, no record book", "preflight": rh.pre(av=False), "db": False},
    {"name": "startup errors", "preflight": rh.pre(telethon=False), "startup_errors": ["Telethon cannot be imported: x", "second"]},
    {"name": "stopped by a cancel", "preflight": rh.pre(), "end": ["CancelledError", ""]},
    {"name": "stopped by the operator", "preflight": rh.pre(), "end": ["MediaManagerStopped", ""]},
    {"name": "a workflow that fails", "preflight": rh.pre(), "end": ["OSError", "disk full"]},
    {"name": "an interrupt", "preflight": rh.pre(), "end": ["KeyboardInterrupt", ""]},
    {"name": "the module cannot be loaded", "load_error": ["ValueError", "bad module"]},
]


def run_thread(spec):
    events = []
    r = runner.MediaManagerRunner()
    r._print = lambda *a, **k: events.append(["print", " ".join(str(x) for x in a)])
    r.db = SimpleNamespace(log=lambda text, level="INFO": events.append(["log", text, level])) if spec.get("db", True) else None

    async def run_workflow(mode, **kw):
        events.append(["run", mode])
        raise_end(spec.get("end"))

    def load():
        if spec.get("load_error"):
            raise_end(spec["load_error"])
        r.preflight = spec["preflight"]
        r._module = SimpleNamespace(STARTUP_IMPORT_ERRORS=list(spec.get("startup_errors") or []), run_workflow=run_workflow)
        return r._module

    r._load_module = load
    r._thread_main("TRANSFER")
    return {**spec, "events": events, "error": r.error}


def tick(**kw):
    return kw


JOB = {"id": "job-1", "job_type": "MEDIA_MANAGER", "detail": json.dumps({"mode": "DUPLICATE"})}
JOBS = [
    {"name": "already running", "running": True},
    {"name": "no workflow", "job": {"id": "j", "job_type": "MEDIA_MANAGER", "detail": "{}"}},
    {"name": "a detail that does not read", "job": {"id": "j", "job_type": "TELEGRAM_TRANSFER", "detail": "{bad"}, "ticks": [tick()]},
    {"name": "a detail that is not an object", "job": {"id": "j", "type": "telegram_transfer ", "detail": "[1]"}, "ticks": [tick()]},
    {"name": "not connected", "job": JOB, "connected": False},
    {"name": "a run with progress", "job": JOB, "ticks": [
        tick(), tick(operation="Scanning"), tick(operation="Scanning"), tick(live="ITEM 1/3", completed=1, total=3),
        tick(prompt="Continue? [y/N]: ", completed=1, total=3), tick(completed=3, total=3, operation="x" * 250), tick(completed=3, total=3, operation="x" * 260)]},
    {"name": "a total of zero", "job": JOB, "ticks": [tick(completed=0, total=0, operation="Idle")]},
    {"name": "resumed after a restart", "job": {"id": "j", "job_type": "MEDIA_MANAGER", "detail": json.dumps({"mode": "transfer", "resume_after_restart": 1})}, "ticks": [tick()]},
    {"name": "the manager fails", "job": JOB, "ticks": [tick(operation="Working"), tick(error="OSError: disk full")]},
    {"name": "stopped at a checkpoint", "job": JOB, "ticks": [tick(), tick(), tick(), tick(), tick()], "cancel_at": 1},
    {"name": "stopped and slow to end", "job": JOB, "ticks": [tick()] * 70, "cancel_at": 0},
    {"name": "a stop seen after the end", "job": JOB, "ticks": [tick()], "cancel_after": True},
    {"name": "a checkpoint that fails", "job": JOB, "ticks": [tick(), tick()], "checkpoint_error": 0},
    {"name": "no ticks at all", "job": JOB, "ticks": []},
]


def run_job(spec):
    events = []
    r = runner.MediaManagerRunner()
    ticks = [dict(t) for t in spec.get("ticks") or []]
    checks = {"n": 0}

    class Thread:
        def __init__(self, target=None, args=(), daemon=None, name=None):
            self.args = args

        def start(self):
            events.append(["start", self.args[0], r.resume_after_restart, r.job_detail, r.job_id])

        def is_alive(self):
            return bool(ticks)

    if spec.get("running"):
        r.thread = Thread()
        ticks.append({})

    async def sleep(seconds, *_a, **_k):
        events.append(["sleep", seconds])
        if ticks:
            t = ticks.pop(0)
            r.completed, r.total = t.get("completed"), t.get("total")
            r.prompt, r.live, r.operation = t.get("prompt", ""), t.get("live", ""), t.get("operation", "")
            r.error = t.get("error")

    async def checkpoint():
        n = checks["n"]
        checks["n"] += 1
        events.append(["checkpoint"])
        if spec.get("cancel_at") == n:
            raise JobCancelled()
        if spec.get("checkpoint_error") == n:
            raise ValueError("ledger closed")

    ctx = SimpleNamespace(job=spec.get("job") or JOB, job_id=(spec.get("job") or JOB)["id"], db=None, _manager=None,
                          telegram=SimpleNamespace(connected=spec.get("connected", True), client=object()),
                          report=lambda **kw: events.append(["report", kw]), checkpoint=checkpoint,
                          cancel_requested=lambda: bool(spec.get("cancel_after")))
    r.heartbeat = lambda **kw: events.append(["heartbeat"])
    r.stop = lambda: events.append(["stop"])
    with patched(runner.threading, Thread=Thread), patched(runner.asyncio, sleep=sleep):
        try:
            asyncio.run(r.run_job(ctx))
            result = {"ok": None}
        except BaseException as exc:  # noqa: BLE001 - every ending is recorded
            result = {"error": [type(exc).__name__, str(exc)]}
    return {**spec, "result": result, "events": events}


def build() -> str:
    names = [c["name"] for c in THREAD + JOBS]
    assert len(names) == len(set(names)), "case names must be unique"
    data = {"thread": [run_thread(json.loads(json.dumps(c))) for c in THREAD], "job": [run_job(json.loads(json.dumps(c))) for c in JOBS]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_runner_loop_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
