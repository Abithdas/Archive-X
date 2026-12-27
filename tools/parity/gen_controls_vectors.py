"""Record what Python's job controls do (pause, resume, recover, stop, the watchdog's force-stop), for crates/ax-jobs/src/controls.rs.

    python tools/parity/gen_controls_vectors.py          # rewrite crates/ax-jobs/tests/controls_cases.json
    python tools/parity/gen_controls_vectors.py --check  # fail if the file is out of date

Each scenario writes a starting database (as gen_recovery_vectors.py does), gives some jobs a live task (a real asyncio task, its
`cancel` recorded) and the Telegram Transfer runner a current job, then calls the real `JobManager` controls in order on a fake clock.
After each call it records the answer or the error, what was done to the runner, the tasks and the queue, the log lines, the manager's
in-memory control state and the rows; `crates/ax-jobs/tests/controls.rs` replays them.
"""
import asyncio
import datetime as _dt
import json
import os
import sys
import tempfile
import types
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(Path(__file__).resolve().parent))
from gen_recovery_vectors import BASE, LAUNCH, job, setup, state  # noqa: E402

OUT = ROOT / "crates" / "ax-jobs" / "tests" / "controls_cases.json"
MONO = 4321.5


SCENARIOS = {
    "pause and resume": {
        "jobs": [job("q", "UPLOAD_LOCAL", "QUEUED"), job("r", "TELEGRAM_TRANSFER", "RUNNING", execution=True), job("p", "MEDIA_MANAGER", "PAUSED", current_operation="Interrupted by restart", detail='{"a": "é"}'),
                 job("pg", "UPLOAD_LOCAL", "PAUSING"), job("done", "UPLOAD_LOCAL", "COMPLETED"), job("cr", "UPLOAD_LOCAL", "CANCEL_REQUESTED"), job("it", "UPLOAD_LOCAL", "INTERRUPTED"),
                 job("odd", "UPLOAD_LOCAL", "WAITING_FOR_X")],
        "live": ["r"], "runner": "r", "queue": True,
        "steps": [["pause", "q"], ["pause", "r"], ["pause", "p"], ["pause", "pg"], ["pause", "done"], ["pause", "cr"], ["pause", "it"], ["pause", "odd"], ["pause", "nope"],
                  ["resume", "r"], ["resume", "q"], ["resume", "p"], ["resume", "pg"], ["resume", "done"], ["resume", "nope"]],
    },
    "resume before the worker starts": {
        "jobs": [job("a", "UPLOAD_LOCAL", "PAUSED"), job("b", "TELEGRAM_TRANSFER", "PAUSED", current_operation="Interrupted by restart", detail="[1]")],
        "live": [], "runner": None, "queue": False,
        "steps": [["resume", "a"], ["pause", "a"], ["resume", "a"], ["resume", "b"]],
    },
    "stop": {
        "jobs": [job("q", "UPLOAD_LOCAL", "QUEUED"), job("r", "TELEGRAM_TRANSFER", "RUNNING", execution=True), job("pf", "PREVIEW_PREFETCH", "RUNNING", execution=True),
                 job("af", "ASSET_PREFETCH", "QUEUED"), job("it", "UPLOAD_LOCAL", "INTERRUPTED"), job("rc", "MEDIA_MANAGER", "RECOVERING"), job("done", "UPLOAD_LOCAL", "FAILED"),
                 job("cr", "UPLOAD_LOCAL", "CANCEL_REQUESTED", execution=True), job("odd", "UPLOAD_LOCAL", "WAITING_FOR_X")],
        "live": ["r", "pf", "cr"], "runner": "r", "queue": True,
        "steps": [["skip", "q"], ["pause", "q"], ["cancel", "q"], ["cancel", "r"], ["cancel", "r"], ["cancel", "pf"], ["cancel", "af"], ["cancel", "it"], ["cancel", "rc"],
                  ["skip", "done"], ["cancel", "done"], ["cancel", "cr"], ["cancel", "odd"], ["cancel", "nope"]],
    },
    "recover": {
        "jobs": [job("it", "TELEGRAM_TRANSFER", "INTERRUPTED", checkpoint={"done": 4}), job("rc", "UPLOAD_LOCAL", "RECOVERING", detail=""), job("run", "MEDIA_MANAGER", "RUNNING", execution=True),
                 job("pa", "UPLOAD_LOCAL", "PAUSED"), job("done", "UPLOAD_LOCAL", "COMPLETED"), job("bad", "TELEGRAM_TRANSFER", "QUEUED", detail='"text"')],
        "live": ["run"], "runner": None, "queue": True,
        "steps": [["skip", "run"], ["recover", "it"], ["recover", "rc"], ["recover", "run"], ["recover", "pa"], ["recover", "done"], ["recover", "bad"], ["recover", "nope"]],
    },
    "watchdog force-stop": {
        "jobs": [job("r", "UPLOAD_LOCAL", "RUNNING", execution=True), job("pf", "ASSET_PREFETCH", "RUNNING", execution=True), job("it", "BACKUP_CREATE", "INTERRUPTED"),
                 job("done", "UPLOAD_LOCAL", "COMPLETED"), job("x", "OLD_KIND", "QUEUED")],
        "live": ["r", "pf"], "runner": None, "queue": True,
        "steps": [["watchdog", "r", "heartbeat timeout " + "z" * 1100], ["watchdog", "pf", ""], ["watchdog", "it", "stall"], ["watchdog", "done", "late"],
                  ["watchdog", "x", "stall"], ["watchdog", "nope", "gone"]],
    },
}


def small(s):
    """The tables a control writes: the job rows, their journal and the settings."""
    return {k: s[k] for k in ("jobs", "job_journal", "settings")}


def run(sc):
    from telegram_archive import config
    clock = {"secs": BASE}

    class FakeDT(_dt.datetime):
        @classmethod
        def now(cls, tz=None):
            return cls.fromtimestamp(clock["secs"], tz)

    real_dt = _dt.datetime
    tmp = Path(tempfile.mkdtemp())
    temp_root = tmp / "temp"
    temp_root.mkdir()
    try:
        _dt.datetime = FakeDT
        config.datetime = FakeDT
        (tmp / "auth").mkdir()
        config.SECRETS_PATH = tmp / "auth" / "credentials.json"
        config.METADATA_KEYS_PATH = tmp / "auth" / "provider_keys.json"
        from telegram_archive.core.database import Database
        from telegram_archive.core import database as dbmod
        dbmod.datetime = FakeDT
        from telegram_archive.jobs import manager as mgr_module
        mgr_module.datetime = FakeDT
        db = Database(tmp / "a.db")
        db.conn.execute("DELETE FROM settings WHERE key LIKE 'recovery.%' OR key LIKE 'maintenance.%'")
        db.conn.commit()
        setup(db, {"marker": None, **sc}, temp_root)
        os.environ["ARCHIVE_X_LAUNCH_ID"] = LAUNCH
        done = []
        record = {"runner": [], "cancels": [], "enqueued": [], "logs": []}

        class Runner:
            job_id = sc["runner"]
            last_job_id = None
            running = False

            def pause(self):
                record["runner"].append("pause")

            def resume(self):
                record["runner"].append("resume")

            def stop(self):
                record["runner"].append("stop")

        real_runner = mgr_module.media_manager
        mgr_module.media_manager = Runner()
        real_time = mgr_module.time
        mgr_module.time = types.SimpleNamespace(monotonic=lambda: MONO, time=lambda: float(clock["secs"]))

        def log(message, level="INFO", *, event="application", job_id=None, operation=None, details=None, error=None):
            record["logs"].append({"message": message, "level": level, "event": event, "job_id": job_id, "details": details})

        db.log = log

        async def go():
            m = mgr_module.JobManager(db, None, None)
            m.queue = asyncio.PriorityQueue() if sc["queue"] else None
            m._enqueue_job = lambda jid, **kw: record["enqueued"].append(jid)

            class Live(asyncio.Task):
                def cancel(self, msg=None):
                    record["cancels"].append(self.get_name())
                    return super().cancel(msg)

            loop = asyncio.get_running_loop()
            for jid in sc["live"]:
                m.running[jid] = Live(asyncio.sleep(3600), loop=loop, name=jid)
            steps = []
            for step in sc["steps"]:
                for k in record:
                    record[k] = []
                kind, jid = step[0], step[1]
                journal_before = len(state(db)["job_journal"])
                try:
                    if kind == "pause":
                        answer = m.pause_job(jid)
                    elif kind == "resume":
                        answer = m.resume_job(jid)
                    elif kind == "cancel":
                        answer = m.cancel(jid)
                    elif kind == "recover":
                        answer = await m.recover_job(jid)
                    elif kind == "watchdog":
                        answer = m.watchdog_stop_unrecovered(jid, reason=step[2])
                    else:
                        answer = m.skip_current(jid)
                    outcome = {"ok": answer}
                except Exception as exc:  # the controls' errors are part of what is compared
                    outcome = {"error": type(exc).__name__, "message": str(exc)}
                for _ in range(3):
                    await asyncio.sleep(0)
                steps.append({"step": step, **outcome, **{k: list(v) for k, v in record.items()},
                              "live": sorted(j for j, t in m.running.items() if not t.done()),
                              "control": {"cancelled": sorted(m._cancelled), "paused_jobs": sorted(m._paused_jobs), "skip_current": sorted(m._skip_current),
                                          "cancel_requested_at": dict(sorted(m._cancel_requested_at.items())), "cancel_escalated": sorted(m._cancel_escalated),
                                          "pending_before_start": list(m._pending_before_start)},
                              "job": next((r for r in state(db)["jobs"] if r["id"] == jid), None),
                              "journal_added": state(db)["job_journal"][journal_before:],
                              "settings": state(db)["settings"]})
            for t in m.running.values():
                t.cancel()
            await asyncio.gather(*m.running.values(), return_exceptions=True)
            done.extend(steps)
            end.update(small(state(db)))

        start = state(db)
        end = {}
        asyncio.run(go())
        db.conn.close()
        mgr_module.media_manager = real_runner
        mgr_module.time = real_time
    finally:
        _dt.datetime = real_dt
        config.datetime = real_dt
    return {"live": sc["live"], "runner": sc["runner"], "queue": sc["queue"], "start": start, "steps": done, "end": end}


def build():
    os.environ.pop("ARCHIVE_X_PROXY_KEY", None)
    os.environ["ARCHIVE_X_ENCRYPTION_KEY"] = "controls-vectors-key-0123456789abcdef0123"
    return {"base": BASE, "launch_id": LAUNCH, "monotonic": MONO, "cases": {name: run(sc) for name, sc in SCENARIOS.items()}}


def main():
    text = json.dumps(build(), ensure_ascii=False, indent=1) + "\n"
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT.relative_to(ROOT)} is out of date: run python tools/parity/gen_controls_vectors.py")
        print("controls vectors are up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT.relative_to(ROOT), f"({len(text) // 1024} KiB)")


if __name__ == "__main__":
    main()
