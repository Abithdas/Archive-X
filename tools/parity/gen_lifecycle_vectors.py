"""Record Python's lifecycle monitor and its supervision of child jobs, for crates/ax-jobs/src/{lifecycle,supervision}.rs.

    python tools/parity/gen_lifecycle_vectors.py          # rewrite crates/ax-jobs/tests/lifecycle_cases.json
    python tools/parity/gen_lifecycle_vectors.py --check  # fail if the file is out of date

Supervision: the real `register_supervised_child`, `observe_supervised_child`, `supervised_child` and `unregister_supervised_child`
called in order on a fake monotonic clock; every answer is recorded.

Lifecycle: a starting database (as gen_recovery_vectors.py writes it), live and finished tasks, the jobs' executions and a stub
Telegram runner; then passes of the real `_watch_job_lifecycle` (exactly one pass each: its second sleep raises CancelledError, the
one exception the loop lets through) and stop requests in between, on a fake clock. After each step: the task cancels, the log lines,
the control state, the job rows, their journal and the leases.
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

OUT = ROOT / "crates" / "ax-jobs" / "tests" / "lifecycle_cases.json"

ROW = {"status": "RUNNING", "admission_state": "READY", "current_operation": "Uploading", "current_item": "a.mp4", "progress": 10, "completed": 1, "total": 9}

SUPERVISION = [
    ["register", "p", "c", "upload", 100.0],
    ["observe", "c", ROW, None, 101.0],
    ["observe", "c", ROW, None, 130.0],
    ["observe", "c", {**ROW, "progress": 10.0, "completed": True}, None, 140.0],
    ["observe", "c", {**ROW, "progress": 11}, 5, 150.0],
    ["observe", "c", {**ROW, "progress": 11}, 5, 170.0],
    ["observe", "c", {**ROW, "progress": 11}, 7, 180.0],
    ["observe", "c", {**ROW, "current_operation": "Waiting for provider response"}, None, 200.0],
    ["observe", "c", {**ROW, "current_operation": "Waiting for provider response"}, None, 260.0],
    ["observe", "c", {**ROW, "current_operation": "  Telegram FloodWait: 30s"}, None, 300.0],
    ["observe", "c", {**ROW, "status": "queued"}, None, 310.0],
    ["observe", "c", {**ROW, "admission_state": "delayed"}, None, 320.0],
    ["observe", "c", {**ROW, "current_operation": None, "operation": "op from operation", "current_item": 0}, None, 330.0],
    ["child", "c"],
    ["register", "p", "c", "", 400.0],
    ["child", "c"],
    ["register", "other", "c", "x" * 200, 410.0],
    ["child", "c"],
    ["unregister", "p", "c"],
    ["child", "c"],
    ["unregister", "other", " c "],
    ["child", "c"],
    ["observe", "c", ROW, None, 500.0],
    ["register", "p", "p", "", 1.0],
    ["register", " ", "c", "", 1.0],
    ["register", "p2", "c2", "", 0.0],
    ["register", "p2", "c2", "", 600.0],
    ["observe", "c2", {}, None, 0.0],
    ["observe", "c2", {}, None, 50.0],
    ["register", "p3", "c3", "", 1.0],
    ["observe", "c3", ROW, None, 2.0],
    ["observe", "c3", {**ROW, "status": "interrupted"}, None, 30.0],
    ["observe", "c3", {**ROW, "status": "interrupted"}, None, 60.0],
    ["observe", "c3", {**ROW, "status": "PAUSED"}, None, 90.0],
    ["observe", "c3", {**ROW, "admission_state": "Blocked"}, None, 120.0],
    ["observe", "c3", {**ROW, "admission_state": "Waiting"}, None, 150.0],
]

LIFECYCLE = {
    "a stop is closed, or escalated once": {
        "jobs": [job("s", "UPLOAD_LOCAL", "RUNNING", execution=True), job("g", "UPLOAD_LOCAL", "CANCEL_REQUESTED"), job("q", "UPLOAD_LOCAL", "QUEUED")],
        "live": ["s"], "finished": ["g"], "executions": [], "runner": {},
        "steps": [["cancel", "s", 100.0], ["tick", 101.0], ["tick", 119.0], ["tick", 121.0], ["tick", 140.0], ["tick", 141.0], ["tick", 142.0]],
    },
    "a task that ignores the cancel is escalated only once": {
        "jobs": [job("s", "UPLOAD_LOCAL", "RUNNING", execution=True)],
        "live": ["s"], "stubborn": ["s"], "finished": [], "executions": [], "runner": {},
        "steps": [["cancel", "s", 100.0], ["tick", 121.0], ["tick", 122.0], ["tick", 150.0]],
    },
    "execution leases": {
        "jobs": [job("h", "UPLOAD_LOCAL", "RUNNING", execution=True), job("e", "UPLOAD_LOCAL", "RUNNING", execution=True), job("x", "UPLOAD_LOCAL", "QUEUED", execution=True),
                 job("f", "UPLOAD_LOCAL", "RUNNING", execution=True)],
        "live": ["h", "e"], "finished": ["f"], "executions": [["h", "exec-h"], ["f", "exec-f"]], "runner": {},
        "advance": 3600,
        "steps": [["tick", 10.0], ["tick", 11.0], ["tick", 13.0]],
    },
    "the Telegram runner finished": {
        "jobs": [job("t1", "TELEGRAM_TRANSFER", "RUNNING"), job("t2", "MEDIA_MANAGER", "QUEUED"), job("u", "UPLOAD_LOCAL", "RUNNING")],
        "live": [], "finished": [], "executions": [], "runner": {"last_job_id": "t1", "running": False, "completed": {"ok": True}, "seq": 0},
        "steps": [["tick", 1.0], ["tick", 2.0]],
    },
    "the Telegram runner failed": {
        "jobs": [job("t1", "MEDIA_MANAGER", "RUNNING")],
        "live": [], "finished": [], "executions": [], "runner": {"last_job_id": "t1", "running": False, "error": "boom " * 300, "seq": 3},
        "steps": [["tick", 1.0]],
    },
    "a job pausing cannot fail: the error is logged once": {
        "jobs": [job("t1", "MEDIA_MANAGER", "PAUSING")],
        "live": [], "finished": [], "executions": [], "runner": {"last_job_id": "t1", "running": False, "error": "boom", "seq": 3},
        "steps": [["tick", 1.0], ["tick", 2.0], ["runner", {"last_job_id": "t1", "running": False, "error": "bang", "seq": 3}], ["tick", 3.0]],
    },
    "a stop closed in the same pass is not written twice": {
        "jobs": [job("t1", "TELEGRAM_TRANSFER", "CANCEL_REQUESTED")],
        "live": [], "finished": [], "executions": [], "runner": {"last_job_id": "t1", "running": False, "seq": 1},
        "steps": [["tick", 1.0]],
    },
    "the Telegram runner still runs, then stops on request": {
        "jobs": [job("t1", "TELEGRAM_TRANSFER", "RUNNING"), job("t2", "TELEGRAM_TRANSFER", "QUEUED")],
        "live": [], "finished": ["t2"], "executions": [], "runner": {"last_job_id": "t1", "running": True, "seq": 2},
        "steps": [["tick", 1.0], ["runner", {"last_job_id": "t2", "running": False, "seq": 2}], ["cancel_flag", "t2"], ["tick", 2.0],
                  ["runner", {"last_job_id": "t1", "running": False, "seq": 0}], ["tick", 3.0]],
    },
}


def supervision():
    from telegram_archive.jobs import manager as mgr_module
    clock = {"mono": 0.0}
    real_time = mgr_module.time
    mgr_module.time = types.SimpleNamespace(monotonic=lambda: clock["mono"], time=real_time.time)
    try:
        m = mgr_module.JobManager.__new__(mgr_module.JobManager)
        m._supervised_children = {}
        out = []
        for step in SUPERVISION:
            try:
                if step[0] == "register":
                    clock["mono"] = step[4]
                    answer = m.register_supervised_child(step[1], step[2], label=step[3])
                elif step[0] == "observe":
                    clock["mono"] = step[4]
                    answer = m.observe_supervised_child(step[1], step[2], step[3])
                elif step[0] == "unregister":
                    answer = m.unregister_supervised_child(step[1], step[2])
                else:
                    answer = m.supervised_child(step[1])
                out.append({"step": step, "ok": json.loads(json.dumps(answer))})
            except ValueError as exc:
                out.append({"step": step, "error": str(exc)})
        return out
    finally:
        mgr_module.time = real_time


def lifecycle(sc):
    from telegram_archive import config
    clock = {"secs": BASE, "mono": 0.0}

    class FakeDT(_dt.datetime):
        @classmethod
        def now(cls, tz=None):
            return cls.fromtimestamp(clock["secs"], tz)

    real_dt = _dt.datetime
    tmp = Path(tempfile.mkdtemp())
    (tmp / "temp").mkdir()
    from telegram_archive.jobs import manager as mgr_module, orchestrator as orch_module
    real = (mgr_module.time, orch_module.time, mgr_module.asyncio, mgr_module.media_manager)
    try:
        _dt.datetime = FakeDT
        config.datetime = FakeDT
        (tmp / "auth").mkdir()
        config.SECRETS_PATH = tmp / "auth" / "credentials.json"
        config.METADATA_KEYS_PATH = tmp / "auth" / "provider_keys.json"
        from telegram_archive.core.database import Database
        from telegram_archive.core import database as dbmod
        dbmod.datetime = FakeDT
        mgr_module.datetime = FakeDT
        fake_time = types.SimpleNamespace(monotonic=lambda: clock["mono"], time=lambda: float(clock["secs"]))
        mgr_module.time = fake_time
        orch_module.time = fake_time
        db = Database(tmp / "a.db")
        db.conn.execute("DELETE FROM settings WHERE key LIKE 'recovery.%' OR key LIKE 'maintenance.%'")
        db.conn.commit()
        setup(db, {"marker": None, **sc}, tmp / "temp")
        clock["secs"] = BASE + sc.get("advance", 0)
        record = {"cancels": [], "logs": []}

        def log(message, level="INFO", *, event="application", job_id=None, operation=None, details=None, error=None):
            record["logs"].append({"message": message, "level": level, "event": event, "job_id": job_id, "details": details})

        db.log = log

        def runner_of(r):
            return types.SimpleNamespace(last_job_id=r.get("last_job_id"), running=r.get("running", False), error=r.get("error"),
                                         completed=r.get("completed"), seq=r.get("seq", 0), job_id=None)

        # `_watch_job_lifecycle` imports the runner when it starts, from its module
        import telegram_archive.media_manager.runner as runner_module
        real_runner = runner_module.RUNNER
        start = state(db)
        steps_out = []

        async def go():
            m = mgr_module.JobManager(db, None, None)

            class Live(asyncio.Task):
                def cancel(self, msg=None):
                    record["cancels"].append(self.get_name())
                    if self.get_name() in sc.get("stubborn", []):
                        return True  # the job's code swallows the cancel and runs on
                    return super().cancel(msg)

            loop = asyncio.get_running_loop()
            for jid in sc["live"] + sc["finished"]:
                m.running[jid] = Live(asyncio.sleep(3600), loop=loop, name=jid)
            for jid in sc["finished"]:
                m.running[jid].cancel()
            await asyncio.gather(*[m.running[j] for j in sc["finished"]], return_exceptions=True)
            for jid, ex in sc["executions"]:
                m._execution_context[jid] = {"execution_id": ex}
            runner_module.RUNNER = runner_of(sc["runner"])
            # one monitor runs for the whole scenario (it keeps its last error between passes); each pass starts when its sleep is let go
            go, done, gate = asyncio.Queue(), asyncio.Queue(), {"started": False}

            async def gated_sleep(_seconds):
                if gate["started"]:
                    await done.put(None)  # the pass before this sleep is over
                gate["started"] = True
                await go.get()

            proxy = types.SimpleNamespace(**{k: getattr(asyncio, k) for k in dir(asyncio) if not k.startswith("__")})
            proxy.sleep = gated_sleep
            mgr_module.asyncio = proxy
            watcher = asyncio.ensure_future(m._watch_job_lifecycle())
            for _ in range(3):
                await asyncio.sleep(0)
            for step in sc["steps"]:
                for k in record:
                    record[k] = []
                journal_before = len(state(db)["job_journal"])
                if step[0] == "cancel":
                    clock["mono"] = step[2]
                    m.cancel(step[1])
                elif step[0] == "cancel_flag":
                    m._cancelled.add(step[1])
                elif step[0] == "runner":
                    # the monitor holds the runner it found when it started: it is changed in place
                    runner_module.RUNNER.__dict__.update(vars(runner_of(step[1])))
                else:
                    clock["mono"] = step[1]
                    await go.put(None)
                    await done.get()
                for _ in range(3):
                    await asyncio.sleep(0)
                s = state(db)
                steps_out.append({"step": step, **{k: list(v) for k, v in record.items()},
                                  "live": sorted(j for j, t in m.running.items() if not t.done()),
                                  "control": {"cancelled": sorted(m._cancelled), "paused_jobs": sorted(m._paused_jobs), "skip_current": sorted(m._skip_current),
                                              "cancel_requested_at": dict(sorted(m._cancel_requested_at.items())), "cancel_escalated": sorted(m._cancel_escalated)},
                                  "jobs": s["jobs"], "journal_added": s["job_journal"][journal_before:], "job_executions": s["job_executions"],
                                  "resource_leases": s["resource_leases"], "execution_lane_slots": s["execution_lane_slots"]})
            watcher.cancel()
            await asyncio.gather(watcher, return_exceptions=True)
            mgr_module.asyncio = asyncio
            for t in m.running.values():
                asyncio.Task.cancel(t)  # past a stubborn task's own cancel
            await asyncio.gather(*m.running.values(), return_exceptions=True)

        asyncio.run(go())
        runner_module.RUNNER = real_runner
        db.conn.close()
    finally:
        mgr_module.time, orch_module.time, mgr_module.asyncio, mgr_module.media_manager = real
        _dt.datetime = real_dt
        config.datetime = real_dt
    return {"live": sc["live"], "stubborn": sc.get("stubborn", []), "finished": sc["finished"], "executions": sc["executions"], "runner": sc["runner"],
            "secs": BASE + sc.get("advance", 0), "start": start, "steps": steps_out}


def build():
    os.environ.pop("ARCHIVE_X_PROXY_KEY", None)
    os.environ["ARCHIVE_X_ENCRYPTION_KEY"] = "lifecycle-vectors-key-0123456789abcdef012"
    os.environ["ARCHIVE_X_LAUNCH_ID"] = LAUNCH
    return {"base": BASE, "supervision": supervision(), "lifecycle": {name: lifecycle(sc) for name, sc in LIFECYCLE.items()}}


def main():
    text = json.dumps(build(), ensure_ascii=False, indent=1) + "\n"
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT.relative_to(ROOT)} is out of date: run python tools/parity/gen_lifecycle_vectors.py")
        print("lifecycle vectors are up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT.relative_to(ROOT), f"({len(text) // 1024} KiB)")


if __name__ == "__main__":
    main()
