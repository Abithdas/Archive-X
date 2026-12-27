"""Record conversations with the real engine host (`telegram_archive/jobs/engine_host.py`) for the Rust side of the PythonEngine
adapter, `ax_jobs::python_engine`.

Each case runs a probe engine on the real host (with a real `JobManager` that is not started) and records the events the host wrote,
in order, and the steps the run needed from the manager to reach its end: the host waits for `go` after the slots and for `settled`
after the outcome (not after a shutdown), so a step that was not needed would not be recorded. The traceback and the pipeline
snapshot of a failure are written as `<traceback>` and `<pipeline>` (they name this checkout and the clock); an isolated engine's
child process is a stand-in. `crates/ax-jobs/tests/python_engine.rs` replays them through `drive`.

    python tools/parity/gen_engine_host_vectors.py            # rewrite the cases
    python tools/parity/gen_engine_host_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import json
import os
import sys
import tempfile
import types
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
os.environ.update(ARCHIVE_X_DATA_DIR=tempfile.mkdtemp(prefix="axhostvec_"), ARCHIVE_X_AUTO_OPEN_BROWSER="0")
OUT = ROOT / "crates" / "ax-jobs" / "tests" / "python_engine_cases.json"
KIND = "ENGINE_HOST_PROBE"


async def _probe_returned(ctx):
    await ctx.checkpoint()


async def _probe_raises(ctx):
    raise KeyError("missing channel")


async def _probe_times_out(ctx):
    raise TimeoutError("Telegram did not answer")


async def _probe_loops(ctx):
    while True:
        await ctx.checkpoint()
        await asyncio.sleep(0.02)


async def _probe_sleeps(ctx):
    await asyncio.sleep(30)


class _Process:
    pid = 4242

    def __init__(self, exitcode, lives):
        self.exitcode, self._lives = exitcode, lives

    def is_alive(self):
        self._lives -= 1
        return self._lives > 0

    def terminate(self):
        self._lives = 0

    def join(self, timeout=None):
        pass


class _Queue:
    def __init__(self, result):
        self.result = result

    def get_nowait(self):
        if self.result is None:
            raise RuntimeError("empty")
        return self.result

    def close(self):
        pass

    def join_thread(self):
        pass


CASES = [
    {"name": "an engine that returns", "engine": _probe_returned},
    {"name": "an engine that raises", "engine": _probe_raises},
    {"name": "an engine that times out", "engine": _probe_times_out},
    {"name": "a stop while it runs", "engine": _probe_loops, "control": {"cancel": True}},
    {"name": "a skip while it runs", "engine": _probe_loops, "control": {"skip": True}},
    {"name": "the backend shutting down", "engine": _probe_sleeps, "stop": True},
    {"name": "no engine for the job", "engine": None},
    {"name": "an isolated engine that worked", "isolated": ({"ok": True}, 0)},
    {"name": "an isolated engine that died", "isolated": (None, -9)},
]


async def _record(case):
    from telegram_archive.core.database import Database
    from telegram_archive.jobs import engine_host
    from telegram_archive.jobs.manager import JobManager
    db = Database()
    jobs = JobManager(db, None, None, resources=None)
    host = engine_host.EngineHost(jobs)
    engine_host.ENGINES.pop(KIND, None)
    if case.get("engine"):
        engine_host.ENGINES[KIND] = case["engine"]
    saved = (dict(engine_host.ISOLATED_JOB_ENGINES), engine_host.start_isolated_process)
    if "isolated" in case:
        result, exitcode = case["isolated"]
        engine_host.ENGINES[KIND] = _probe_returned
        engine_host.ISOLATED_JOB_ENGINES[KIND] = "probe"
        engine_host.start_isolated_process = lambda jid, job, path: (_Process(exitcode, 3), _Queue(result))
    try:
        jid = db.create_job(KIND, "", "", False)
        db.update_job(jid, status="RUNNING")
        host.start(jid)
        events, steps = [], []
        while not events or events[-1]["event"] != "done":
            got = await host.events(jid, events[-1]["seq"] if events else 0, timeout=5)
            assert got["known"] and got["events"], (case["name"], events)
            for e in got["events"]:
                events.append(e)
                if e["event"] == "slots_taken":
                    host.advance(jid, "go")
                    steps.append("go")
                    if case.get("control"):
                        await asyncio.sleep(0.2)
                        host.control(job_id=jid, **case["control"])
                    if case.get("stop"):
                        await asyncio.sleep(0.2)
                        await host.stop()
                elif e["event"] == "outcome" and e["kind"] not in ("shutdown", "no_engine"):
                    host.advance(jid, "settled")
                    steps.append("settled")
        for e in events:
            if e.get("kind") == "raised":
                e["failure"]["traceback"] = "<traceback>" if "Traceback" in e["failure"]["traceback"] else e["failure"]["traceback"]
                e["pipeline"] = "<pipeline>"
        return {"name": case["name"], "events": events, "steps": steps}
    finally:
        engine_host.ISOLATED_JOB_ENGINES.clear()
        engine_host.ISOLATED_JOB_ENGINES.update(saved[0])
        engine_host.start_isolated_process = saved[1]
        engine_host.ENGINES.pop(KIND, None)


def build() -> str:
    cases = [asyncio.run(_record(c)) for c in CASES]
    return json.dumps({"cases": cases}, indent=1, sort_keys=True) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_engine_host_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
