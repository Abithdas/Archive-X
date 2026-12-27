"""Record how Python's job manager queues work, for crates/ax-jobs/src/queueing.rs.

    python tools/parity/gen_queueing_vectors.py          # rewrite crates/ax-jobs/tests/queueing_cases.json
    python tools/parity/gen_queueing_vectors.py --check  # fail if the file is out of date

Each scenario writes a starting database (as gen_recovery_vectors.py does, plus the columns the queue reads), then calls the real
`JobManager` step by step: `submit`, `_enqueue_job`, the start of the queue (`start` creates it and queues the work that came
before it), the worker taking the next job, `_requeue_after` once its wait is over, `is_active`, `transfer_active` and
`metadata_assets_active`. After each step: the answer, the queue in order, the queued ids, the work waiting for the queue, the
jobs and the journal entries added.
"""
import asyncio
import datetime as _dt
import json
import os
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(Path(__file__).resolve().parent))
from gen_recovery_vectors import BASE, LAUNCH, job, setup  # noqa: E402

OUT = ROOT / "crates" / "ax-jobs" / "tests" / "queueing_cases.json"
NEW = "2031-03-08T06:26:00+00:00"  # a minute before the clock: no ageing

SCENARIOS = {
    "before and after the queue starts": {
        "jobs": [job("u1", "UPLOAD_LOCAL", "QUEUED", set={"created_at": NEW}), job("u2", "UPLOAD_LOCAL", "QUEUED", set={"created_at": NEW, "priority": 5}),
                 job("m1", "METADATA_SYNC", "QUEUED", set={"created_at": NEW}), job("b1", "BACKUP_CREATE", "QUEUED"),
                 job("t1", "TELEGRAM_TRANSFER", "QUEUED", set={"created_at": NEW, "priority": "x"})],
        "steps": [["submit", "u1"], ["submit", "u1"], ["enqueue", "u2", True], ["enqueue", "u2", True], ["start"], ["submit", "m1"], ["submit", "u1"], ["submit", "b1"],
                  ["enqueue", "t1", False], ["take"], ["take"], ["submit", "u2"], ["take"], ["take"], ["take"], ["take"], ["submit", "missing"], ["take"]],
    },
    "identical background work is joined": {
        "jobs": [job("p1", "PREVIEW_PREFETCH", "RUNNING", detail='{"channels": [1]}', set={"source_channel": "-1001"}),
                 job("p2", "PREVIEW_PREFETCH", "QUEUED", detail='{"channels": [1]}', set={"source_channel": "-1001"}),
                 job("p3", "PREVIEW_PREFETCH", "QUEUED", detail='{"channels": [2]}', set={"source_channel": "-1001"}),
                 job("p4", "PREVIEW_PREFETCH", "QUEUED", detail='{"channels": [2]}', set={"source_channel": "-1002"}),
                 job("a1", "ASSET_PREFETCH", "PAUSED"), job("a2", "ASSET_PREFETCH", "QUEUED"), job("a3", "ASSET_PREFETCH", "PAUSED"),
                 job("p5", "PREVIEW_PREFETCH", "QUEUED", detail='{"channels": [1]}', set={"source_channel": "-1001", "destination_channel": "-2002"}),
                 job("s1", "SUGGESTION_SCAN", "QUEUED"), job("s2", "SUGGESTION_SCAN", "QUEUED"),
                 job("u1", "UPLOAD_LOCAL", "QUEUED"), job("u2", "UPLOAD_LOCAL", "QUEUED"), job("x1", "THUMBNAIL_INDEXER", "PAUSED")],
        "steps": [["start"], ["submit", "p2"], ["submit", "p3"], ["submit", "p4"], ["submit", "a2"], ["submit", "a3"], ["submit", "p5"], ["submit", "s1"], ["submit", "s2"],
                  ["submit", "u1"], ["submit", "u2"], ["submit", "x1"]],
    },
    "a full queue holds the rest back": {
        "jobs": [job(f"q{i}", "UPLOAD_LOCAL", "QUEUED") for i in range(5)],
        "max": 3,
        "steps": [["start"], ["submit", "q0"], ["submit", "q1"], ["submit", "q2"], ["submit", "q3"], ["take"], ["submit", "q3"], ["submit", "q4"]],
    },
    "a wait is over": {
        "jobs": [job("w1", "UPLOAD_LOCAL", "QUEUED", set={"admission_state": "WAITING", "admission_reason": "EXECUTION_LANE_CAPACITY"}),
                 job("w2", "UPLOAD_LOCAL", "PAUSED"), job("w3", "UPLOAD_LOCAL", "QUEUED"), job("w4", "UPLOAD_LOCAL", "QUEUED")],
        "steps": [["requeue_due", "w1", False], ["start"], ["requeue_due", "w1", True], ["requeue_due", "w4", True], ["requeue_due", "w2", False], ["requeue_due", "gone", False],
                  ["requeue_due", "w1", False], ["requeue_due", "w1", False], ["take"], ["requeue_due", "w3", False]],
    },
    "is a kind already busy": {
        "jobs": [job("t", "TELEGRAM_TRANSFER", "RUNNING"), job("mp", "METADATA_CHANNEL_PIPELINE", "PAUSED"), job("bk", "BACKUP_CREATE", "QUEUED"),
                 job("done", "UPLOAD_LOCAL", "COMPLETED")],
        "steps": [["is_active", "TELEGRAM_TRANSFER"], ["is_active", "MEDIA_MANAGER"], ["is_active", "UPLOAD_LOCAL"], ["is_active", "METADATA_SYNC"],
                  ["is_active", "ENTITY_IMAGE_SYNC"], ["is_active", "SUGGESTION_SCAN"], ["is_active", "BACKUP_CREATE"], ["is_active", "ASSET_PREFETCH"],
                  ["transfer_active"], ["metadata_assets_active"]],
    },
    "nothing is busy": {
        "jobs": [job("done", "UPLOAD_LOCAL", "COMPLETED"), job("old", "METADATA_SYNC", "CANCELLED"),
                 job("odd", "METADATA", "RUNNING")],  # not of the family, though its lane has the same name,
        "steps": [["is_active", "UPLOAD_LOCAL"], ["is_active", "METADATA_ASSETS"], ["is_active", "METADATA_SYNC"], ["is_active", "THUMBNAIL_INDEXER"], ["transfer_active"], ["metadata_assets_active"]],
    },
}


def table(db, t):
    cur = db.conn.execute(f"SELECT * FROM {t} ORDER BY rowid")
    cols = [d[0] for d in cur.description]
    return [{k: v for k, v in zip(cols, r) if k != "event_id"} for r in cur.fetchall()]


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
    from telegram_archive.jobs import manager as mgr_module, orchestrator as orch_module
    real_sleep = asyncio.sleep
    try:
        _dt.datetime = FakeDT
        config.datetime = FakeDT
        config.SECRETS_PATH = tmp / "auth" / "credentials.json"
        config.METADATA_KEYS_PATH = tmp / "auth" / "provider_keys.json"
        from telegram_archive.core.database import Database
        from telegram_archive.core import database as dbmod
        dbmod.datetime = FakeDT
        mgr_module.datetime = FakeDT
        orch_module.datetime = FakeDT
        db = Database(tmp / "a.db")
        db.conn.execute("DELETE FROM settings WHERE key LIKE 'recovery.%' OR key LIKE 'maintenance.%'")
        db.conn.commit()
        setup(db, {"marker": None, **sc}, tmp / "temp")
        for j in sc["jobs"]:
            for k, v in j.get("set", {}).items():
                db.conn.execute(f"UPDATE jobs SET {k}=? WHERE id=?", (v, j["name"]))
        db.conn.commit()
        start = {t: table(db, t) for t in ("jobs", "job_executions", "execution_lane_slots")}
        m = mgr_module.JobManager(db, None, None)
        m.max_queued_runtime_items = sc.get("max", 256)
        steps = []
        for step in sc["steps"]:
            journal_before = len(table(db, "job_journal"))
            kind, answer = step[0], None
            if kind == "submit":
                m.submit(step[1])
            elif kind == "enqueue":
                m._enqueue_job(step[1], reset_admission=step[2])
            elif kind == "start":
                # the first lines of `start`: the queue, then the work that came before it
                m.queue = asyncio.PriorityQueue()
                for jid in m._pending_before_start:
                    m._enqueue_job(jid)
                m._pending_before_start.clear()
            elif kind == "take":
                if m.queue is not None and not m.queue.empty():
                    _p, _s, answer = m.queue.get_nowait()
                    m._queued_ids.discard(answer)
            elif kind == "requeue_due":
                m.stopping = step[2]

                async def no_wait(_s):
                    return None
                mgr_module.asyncio.sleep = no_wait
                try:
                    asyncio.run(m._requeue_after(step[1], 0.5))
                finally:
                    mgr_module.asyncio.sleep = real_sleep
                m.stopping = False
            elif kind == "is_active":
                answer = m.is_active(step[1])
            elif kind == "transfer_active":
                answer = m.transfer_active()
            elif kind == "metadata_assets_active":
                answer = m.metadata_assets_active()
            queue = sorted(m.queue._queue) if m.queue is not None else None
            journal = table(db, "job_journal")
            steps.append({"step": step, "answer": answer, "queue": [list(e) for e in queue] if queue is not None else None,
                          "queued_ids": sorted(m._queued_ids), "pending": list(m._pending_before_start),
                          "jobs": table(db, "jobs"), "journal_added": [{k: v for k, v in r.items() if k != "id"} for r in journal[journal_before:]]})
        db.conn.close()
    finally:
        asyncio.sleep = real_sleep
        _dt.datetime = real_dt
        config.datetime = real_dt
    return {"max": sc.get("max", 256), "start": start, "steps": steps}


def build():
    os.environ.pop("ARCHIVE_X_PROXY_KEY", None)
    os.environ["ARCHIVE_X_ENCRYPTION_KEY"] = "queueing-vectors-key-0123456789abcdef0123"
    os.environ["ARCHIVE_X_LAUNCH_ID"] = LAUNCH
    return {"base": BASE, "scenarios": {name: scenario(sc) for name, sc in SCENARIOS.items()}}


def main():
    text = json.dumps(build(), ensure_ascii=False, indent=1) + "\n"
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT.relative_to(ROOT)} is out of date: run python tools/parity/gen_queueing_vectors.py")
        print("queueing vectors are up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT.relative_to(ROOT), f"({len(text) // 1024} KiB)")


if __name__ == "__main__":
    main()
