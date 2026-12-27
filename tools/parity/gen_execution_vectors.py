"""Record how Python's job manager runs a job, for crates/ax-jobs/src/execution.rs.

    python tools/parity/gen_execution_vectors.py          # rewrite crates/ax-jobs/tests/execution_cases.json
    python tools/parity/gen_execution_vectors.py --check  # fail if the file is out of date

Each scenario writes a starting database (as gen_recovery_vectors.py does, plus the columns a run reads), then runs jobs one after the
other through the real `JobManager`: through its worker (`_worker` takes the job off the queue) or by starting `_run_job` directly.
The engines are stubs that do what the scenario says (return, skip, stop, raise, be cancelled, write a result first); an isolated
kind's child process is a stub that exits at once with the scenario's result. A pause waits through `wait_if_paused`, whose
half-second sleeps each take the scenario's next action (lift the pause, stop the job, stop the app). Resource slots and the transfer
gate are not used (no resource manager or governor), as their waits are the Rust manager's.

After each run: the log lines, the jobs put back on the queue, the control state and the tables. Execution and lease ids are random
on both sides and are written as `<exec:JOB:ATTEMPT>` and `<lease:JOB:ATTEMPT>`.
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
from gen_recovery_vectors import BASE, LAUNCH, job, setup  # noqa: E402

OUT = ROOT / "crates" / "ax-jobs" / "tests" / "execution_cases.json"
TABLES = ["jobs", "job_executions", "execution_lane_slots", "job_journal", "idempotency_records"]
JITTER = 13


def run_(jid, engine=None, via="worker", **kw):
    return {"job": jid, "via": via, "engine": engine or {"do": "return"}, **kw}


RESULT = "job_state:result:"

SCENARIOS = {
    "engines that complete": {
        "jobs": [job("a", "UPLOAD_LOCAL", "QUEUED"),
                 job("b", "UPLOAD_LOCAL", "QUEUED", set={"current_item": "film.mkv", "current_operation": "Queued"}),
                 job("c", "METADATA_CHANNEL_PIPELINE", "QUEUED",
                     detail=json.dumps({"channel_queue": [{"channel_id": -1001, "state": "done", "phases": {"metadata": "FAILED", "assets": "done"}}],
                                        "progress": {"overall_progress": 61.25}})),
                 job("d", "PREVIEW_PREFETCH", "QUEUED", set={"current_item": "x"}),
                 job("e", "BACKUP_CREATE", "QUEUED", detail=json.dumps({"automatic_background": True}),
                     set={"source_channel": "-1002", "destination_channel": "local", "destructive": 1}),
                 job("f", "UPLOAD_LOCAL", "QUEUED"), job("g", "UPLOAD_LOCAL", "QUEUED"),
                 job("i", "UPLOAD_LOCAL", "QUEUED"), job("j", "UPLOAD_LOCAL", "QUEUED"), job("ap", "ASSET_PREFETCH", "QUEUED"),
                 job("bf", "BACKUP_CREATE", "QUEUED", detail=json.dumps({"automatic_background": False})),
                 job("pf", "PREVIEW_PREFETCH", "QUEUED"), job("rq", "UPLOAD_LOCAL", "QUEUED"), job("rk", "UPLOAD_LOCAL", "QUEUED", set={"max_retries": 3})],
        "settings": {RESULT + "b": {"status": "COMPLETED_WITH_ERRORS", "progress": 42.25, "summary": "3 of 4 — ÜNÏ Σ"},
                     RESULT + "f": json.dumps({"progress": True, "summary": 7}), RESULT + "g": {"progress": 250, "status": "COMPLETED"},
                     RESULT + "i": [], RESULT + "j": "not json"},
        "runs": [run_("a"), run_("b"), run_("c"), run_("d"), run_("e"), run_("f"), run_("g"), run_("i"), run_("j"), run_("ap", {"do": "raise", "cls": "ValueError", "msg": "no art"}),
                 run_("bf", {"do": "raise", "cls": "ValueError", "msg": "no space"}), run_("pf", {"do": "raise", "cls": "ValueError", "msg": "no frames"}),
                 run_("rq", requested_at={"rq": 5.0}), run_("rk", {"do": "raise", "cls": "OSError", "msg": "again"}, requested_at={"rk": 6.0}),
                 run_("a", via="direct")],
    },
    "engines that do not complete": {
        "jobs": [job("s", "UPLOAD_LOCAL", "QUEUED"), job("k", "UPLOAD_LOCAL", "QUEUED"), job("t", "UPLOAD_LOCAL", "QUEUED"),
                 job("r", "UPLOAD_LOCAL", "QUEUED", set={"max_retries": 3}), job("v", "UPLOAD_LOCAL", "QUEUED", set={"max_retries": 3}),
                 job("w", "TELEGRAM_TRANSFER", "QUEUED", set={"max_retries": 0}), job("x", "UPLOAD_LOCAL", "QUEUED"),
                 job("l", "UPLOAD_LOCAL", "QUEUED", set={"max_retries": 2}), job("y", "UPLOAD_LOCAL", "QUEUED")],
        "settings": {RESULT + "l": [1, 2], RESULT + "y": json.dumps("[3]")},
        "runs": [run_("s", {"do": "skip"}), run_("k", {"do": "cancel"}), run_("t", {"do": "return", "stop": True}),
                 run_("r", {"do": "raise", "cls": "OSError", "msg": "disk went away"}), run_("v", {"do": "raise", "cls": "ValueError", "msg": "bad input"}),
                 run_("w", {"do": "raise", "cls": "RuntimeError", "msg": "é" * 1500}), run_("x", {"do": "shutdown"}),
                 run_("l"), run_("y"), run_("r", {"do": "raise", "cls": "TimeoutError", "msg": "slow"}, via="direct", drained=False)],
    },
    "checks before a run": {
        "jobs": [job("done", "UPLOAD_LOCAL", "COMPLETED"), job("pq", "UPLOAD_LOCAL", "QUEUED"), job("pp", "UPLOAD_LOCAL", "PAUSING"),
                 job("ps", "UPLOAD_LOCAL", "PAUSED"), job("auto", "ENTITY_IMAGE_SYNC", "QUEUED"), job("cx", "UPLOAD_LOCAL", "QUEUED"),
                 job("old", "OLD_KIND", "QUEUED"), job("st", "UPLOAD_LOCAL", "QUEUED"), job("cc", "UPLOAD_LOCAL", "CANCEL_REQUESTED"),
                 job("busy", "BACKUP_CREATE", "RUNNING", execution=True, lanes=["BACKUP_CREATE"]), job("bk", "BACKUP_CREATE", "QUEUED"),
                 job("bs", "BACKUP_CREATE", "QUEUED"), job("gone", "UPLOAD_LOCAL", "QUEUED")],
        "runs": [run_("done", via="direct"), run_("ps"), run_("pq", via="direct", paused_jobs=["pq"]), run_("pp", via="direct", paused_jobs=["pp"]),
                 run_("ps", via="direct", paused_jobs=["ps"]), run_("auto", via="direct"), run_("cx", via="direct", cancelled=["cx"]),
                 run_("old", via="direct"), run_("st", via="direct", stopping=True), run_("cc", via="direct"),
                 run_("bk", via="direct"), run_("bs", via="direct", stopping=True), run_("nobody", via="direct"), run_("nobody")],
    },
    "the worker puts waiting jobs back": {
        "jobs": [job("busy", "BACKUP_CREATE", "RUNNING", execution=True, lanes=["BACKUP_CREATE"]), job("b1", "BACKUP_CREATE", "QUEUED"),
                 job("d1", "UPLOAD_LOCAL", "QUEUED", set={"admission_state": "DELAYED", "next_run_at": "2031-03-08T06:26:10+00:00"}),
                 job("d5", "UPLOAD_LOCAL", "QUEUED", set={"admission_state": "DELAYED", "next_run_at": "soon"}),
                 job("d6", "UPLOAD_LOCAL", "QUEUED", set={"admission_state": "DELAYED", "next_run_at": "2031-03-08T06:26:09.500000+00:00"})],
        "runs": [run_("b1"), run_("b1", stopping=True), run_("d1"), run_("d5"), run_("d6"), run_("d6", stopping=True)],
    },
    "pauses before the engine": {
        "jobs": [job("p1", "UPLOAD_LOCAL", "QUEUED"), job("p2", "UPLOAD_LOCAL", "QUEUED"), job("p3", "UPLOAD_LOCAL", "QUEUED"),
                 job("p4", "UPLOAD_LOCAL", "RUNNING"), job("p5", "UPLOAD_LOCAL", "QUEUED"), job("p6", "UPLOAD_LOCAL", "RUNNING"),
                 job("p7", "UPLOAD_LOCAL", "PAUSING")],
        "runs": [run_("p1", paused=True), run_("p1", via="direct", paused=True, pause=["wait", "wait", "unpause"]),
                 run_("p2", via="direct", paused=True, pause=["cancel", "wait"]), run_("p3", via="direct", paused=True, pause=["stop", "wait"]),
                 run_("p7", via="direct", paused=True, pause=["unpause"]), run_("p4", via="direct", paused_jobs=["p4"], pause=["resume_job"]),
                 run_("p5", via="direct", paused=True, pause=["request_stop"]), run_("p6", via="direct", paused=True, pause=["pausing", "unpause"])],
    },
    "isolated engines": {
        "jobs": [job(n, "ENTITY_IMAGE_SYNC", "QUEUED", detail=json.dumps({"manual": True})) for n in ("i1", "i2", "i3", "i4", "i5", "i6", "i7")],
        "settings": {RESULT + "i1": {"summary": "12 images"}},
        "runs": [run_("i1", {"do": "isolated", "result": {"ok": True}, "exitcode": 0, "pid": 4242}),
                 run_("i2", {"do": "isolated", "result": {"skipped": True}, "exitcode": 0, "pid": 4243}),
                 run_("i3", {"do": "isolated", "result": {"cancelled": True}, "exitcode": 0, "pid": 4244}),
                 run_("i4", {"do": "isolated", "result": {"error": "x" * 1200}, "exitcode": 1, "pid": 4245}),
                 run_("i5", {"do": "isolated", "result": None, "exitcode": -9, "pid": 4246}),
                 run_("i6", {"do": "isolated", "result": {"ok": True}, "exitcode": 0, "pid": 4247, "stop": True}),
                 run_("i7", {"do": "isolated", "result": {"ok": False, "error": ""}, "exitcode": None, "pid": None})],
    },
}

EXCEPTIONS = {"OSError": OSError, "ValueError": ValueError, "RuntimeError": RuntimeError, "TimeoutError": TimeoutError}


def tags(st):
    """Random ids as tags, from the executions the run created."""
    names = {}
    for e in st["job_executions"]:
        if not e["execution_id"].startswith("exec-"):
            names[e["execution_id"]] = f"<exec:{e['job_id']}:{e['attempt']}>"
            names[e["lease_id"]] = f"<lease:{e['job_id']}:{e['attempt']}>"

    def clean(v):
        if isinstance(v, str):
            for raw, tag in names.items():
                v = v.replace(raw, tag)
        return v
    out = {}
    for t, rows in st.items():
        out[t] = [{k: ("<slot>" if k == "slot_id" else clean(v)) for k, v in r.items() if k not in ("event_id", "id" if t == "job_journal" else "")} for r in rows]
    return out


def table(db, t):
    cur = db.conn.execute(f"SELECT * FROM {t} ORDER BY rowid")
    cols = [d[0] for d in cur.description]
    return [dict(zip(cols, r)) for r in cur.fetchall()]


def scenario(sc):
    from telegram_archive import config
    clock = {"secs": BASE}

    class FakeDT(_dt.datetime):
        @classmethod
        def now(cls, tz=None):
            return cls.fromtimestamp(clock["secs"], tz)

    real_dt = _dt.datetime
    tmp = Path(tempfile.mkdtemp())
    (tmp / "temp").mkdir()
    (tmp / "auth").mkdir()
    from telegram_archive.jobs import manager as mgr_module, orchestrator as orch_module, pipeline as pipe_module
    from telegram_archive.jobs.context import JobCancelled, JobSkipped
    saved = (mgr_module.asyncio, mgr_module.ENGINES, mgr_module.start_isolated_process, pipe_module.Pipeline.snapshot, pipe_module.Pipeline.wait_idle)
    try:
        _dt.datetime = FakeDT
        config.datetime = FakeDT
        config.SECRETS_PATH = tmp / "auth" / "credentials.json"
        config.METADATA_KEYS_PATH = tmp / "auth" / "provider_keys.json"
        from telegram_archive.core.database import Database
        from telegram_archive.core import database as dbmod
        dbmod.datetime = FakeDT
        mgr_module.datetime = FakeDT
        orch_module.hash = lambda _s: JITTER
        orch_module.datetime = FakeDT
        db = Database(tmp / "a.db")
        from telegram_archive.jobs.recovery import RecoveryCoordinator
        RecoveryCoordinator(db)  # adds the idempotency table, as the manager's start does
        db.conn.execute("DELETE FROM settings WHERE key LIKE 'recovery.%' OR key LIKE 'maintenance.%'")
        db.conn.commit()
        setup(db, {"marker": None, **sc}, tmp / "temp")
        for j in sc["jobs"]:
            for k, v in j.get("set", {}).items():
                db.conn.execute(f"UPDATE jobs SET {k}=? WHERE id=?", (v, j["name"]))
        for k, v in sc.get("settings", {}).items():
            db.conn.execute("INSERT INTO settings(key,value) VALUES(?,?)", (k, json.dumps(v, ensure_ascii=False)))
        db.conn.commit()
        start = {t: table(db, t) for t in TABLES}
        start["settings"] = [dict(zip(("key", "value"), r)) for r in db.conn.execute("SELECT key,value FROM settings WHERE key LIKE 'job_state:result:%' ORDER BY key")]
        record = {"logs": [], "requeued": [], "enqueued": []}

        def log(message, level="INFO", *, event="application", job_id=None, operation=None, details=None, error=None):
            record["logs"].append({"message": message, "level": level, "event": event, "job_id": job_id, "operation": operation, "details": details,
                                   "error": None if error is None else f"{type(error).__name__}: {error}"})

        db.log = log
        flags = {"drained": True}

        async def wait_idle(self, timeout=5.0):
            return flags["drained"]

        pipe_module.Pipeline.snapshot = lambda self: {"pipeline_of": self.job_id}
        pipe_module.Pipeline.wait_idle = wait_idle
        out_runs = []

        async def go():
            m = mgr_module.JobManager(db, None, None)
            m.worker_id = "worker-new"
            m.queue = asyncio.PriorityQueue()

            async def requeue_after(jid, delay):
                record["requeued"].append([jid, delay])

            m._requeue_after = requeue_after
            m._enqueue_job = lambda jid, reset_admission=True: record["enqueued"].append([jid, reset_admission])
            run_tasks = []
            real_run_job = m._run_job

            async def tracked_run_job(jid):
                run_tasks.append(asyncio.current_task())
                return await real_run_job(jid)

            m._run_job = tracked_run_job
            for run in sc["runs"]:
                for k in record:
                    record[k] = []
                eng = run["engine"]
                error = None
                before = {t: len(table(db, t)) for t in ("job_journal",)}
                m.paused = run.get("paused", False)
                m.stopping = run.get("stopping", False)
                m._paused_jobs.update(run.get("paused_jobs", []))
                m._cancelled.update(run.get("cancelled", []))
                m._cancel_requested_at.update(run.get("requested_at", {}))
                flags["drained"] = run.get("drained", True)
                actions = list(run.get("pause", []))

                async def gated_sleep(_seconds):
                    a = actions.pop(0) if actions else "unpause"
                    if a == "unpause":
                        m.paused = False
                    elif a == "resume_job":
                        m._paused_jobs.discard(run["job"])
                    elif a == "cancel":
                        m._cancelled.add(run["job"])
                    elif a == "stop":
                        m.stopping = True
                    elif a == "request_stop":
                        db.update_job(run["job"], status="CANCEL_REQUESTED")
                        m.paused = False
                    elif a == "pausing":
                        db.conn.execute("UPDATE jobs SET status='PAUSING' WHERE id=?", (run["job"],))
                        db.conn.commit()
                    await asyncio.sleep(0)

                async def handler(ctx, eng=eng, jid=run["job"]):
                    if eng.get("stop"):
                        m._cancelled.add(jid)
                    if eng["do"] == "skip":
                        raise JobSkipped()
                    if eng["do"] == "cancel":
                        raise JobCancelled()
                    if eng["do"] == "raise":
                        raise EXCEPTIONS[eng["cls"]](eng["msg"])
                    if eng["do"] == "shutdown":
                        raise asyncio.CancelledError()

                class Process:
                    pid = eng.get("pid")
                    exitcode = eng.get("exitcode")

                    def is_alive(self):
                        return False

                    def join(self, timeout=None, eng=eng, jid=run["job"]):
                        if eng.get("stop"):
                            m._cancelled.add(jid)

                class Results:
                    def get_nowait(self, eng=eng):
                        if eng.get("result") is None:
                            raise RuntimeError("empty")
                        return eng["result"]

                    def close(self):
                        pass

                    def join_thread(self):
                        pass

                mgr_module.ENGINES = {t: handler for t in mgr_module.JOB_NAMES}
                mgr_module.start_isolated_process = lambda jid, job, path: (Process(), Results())
                proxy = types.SimpleNamespace(**{k: getattr(asyncio, k) for k in dir(asyncio) if not k.startswith("__")})
                proxy.sleep = gated_sleep
                mgr_module.asyncio = proxy
                try:
                    if run["via"] == "worker":
                        m._queue_sequence += 1
                        m._queued_ids.add(run["job"])
                        await m.queue.put((50, m._queue_sequence, run["job"]))
                        worker = asyncio.ensure_future(m._worker())
                        await m.queue.join()
                        for _ in range(3):
                            await asyncio.sleep(0)
                        worker.cancel()
                        (worker_end,) = await asyncio.gather(worker, return_exceptions=True)
                        if not isinstance(worker_end, asyncio.CancelledError):
                            error = f"{type(worker_end).__name__}: {worker_end}"
                    else:
                        await asyncio.gather(asyncio.ensure_future(m._run_job(run["job"])), return_exceptions=True)
                    started = bool(run_tasks)
                    while run_tasks and not all(t.done() for t in run_tasks):
                        await asyncio.sleep(0)
                    run_tasks.clear()
                    for _ in range(3):
                        await asyncio.sleep(0)
                finally:
                    mgr_module.asyncio = asyncio
                control = {"cancelled": sorted(m._cancelled), "paused_jobs": sorted(m._paused_jobs), "skip_current": sorted(m._skip_current),
                           "cancel_requested_at": dict(sorted(m._cancel_requested_at.items())), "cancel_escalated": sorted(m._cancel_escalated)}
                now = tags({t: table(db, t) for t in TABLES})
                jid = run["job"]
                out_runs.append({"run": run, "started": started, "error": error, **{k: list(v) for k, v in record.items()}, "control": control,
                                 "pause_left": actions, "job": next((r for r in now["jobs"] if r["id"] == jid), None),
                                 "journal_added": now["job_journal"][before["job_journal"]:],
                                 "job_executions": [r for r in now["job_executions"] if r["job_id"] == jid],
                                 "execution_lane_slots": [r for r in now["execution_lane_slots"] if r["job_id"] == jid],
                                 "idempotency_records": [r for r in now["idempotency_records"] if r["job_id"] == jid]})
                # the next run starts clean
                m._paused_jobs.clear()
                m._cancelled.clear()
                m._skip_current.clear()
                m._cancel_requested_at.clear()
                m._cancel_escalated.clear()

        asyncio.run(go())
        end = tags({t: table(db, t) for t in TABLES})
        db.conn.close()
    finally:
        mgr_module.asyncio, mgr_module.ENGINES, mgr_module.start_isolated_process, pipe_module.Pipeline.snapshot, pipe_module.Pipeline.wait_idle = saved
        _dt.datetime = real_dt
        config.datetime = real_dt
    return {"start": start, "runs": out_runs, "end": end}


def build():
    os.environ.pop("ARCHIVE_X_PROXY_KEY", None)
    os.environ["ARCHIVE_X_ENCRYPTION_KEY"] = "execution-vectors-key-0123456789abcdef012"
    os.environ["ARCHIVE_X_LAUNCH_ID"] = LAUNCH
    return {"base": BASE, "launch_id": LAUNCH, "jitter": JITTER, "scenarios": {name: scenario(sc) for name, sc in SCENARIOS.items()}}


def main():
    text = json.dumps(build(), ensure_ascii=False, indent=1) + "\n"
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT.relative_to(ROOT)} is out of date: run python tools/parity/gen_execution_vectors.py")
        print("execution vectors are up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT.relative_to(ROOT), f"({len(text) // 1024} KiB)")


if __name__ == "__main__":
    main()
