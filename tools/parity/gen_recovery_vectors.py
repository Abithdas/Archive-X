"""Record what Python does at start-up to the jobs the last run left behind, for the Rust port in crates/ax-jobs/src/recovery.rs.

    python tools/parity/gen_recovery_vectors.py          # rewrite crates/ax-jobs/tests/recovery_cases.json
    python tools/parity/gen_recovery_vectors.py --check  # fail if the file is out of date

Each scenario writes a starting database (jobs in every state, their executions, resource leases and lane slots, checkpoints, the
clean-shutdown marker, operator suppressions, the app's temporary work folders), then runs the real `JobManager.start()` on a fake
clock with its background tasks and engine calls stubbed. It records the starting rows, the rows afterwards, every `db.log` call and
whether Content Automation's runtime was reset; `crates/ax-jobs/tests/recovery.rs` starts from the same rows and must end the same.
"""
import asyncio
import datetime as _dt
import json
import os
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-jobs" / "tests" / "recovery_cases.json"

BASE = 1_930_713_967  # 2031-03-08T05:26:07Z
LAUNCH = "launch-new"
TABLES = ["jobs", "job_executions", "resource_leases", "execution_lane_slots", "job_checkpoints", "job_journal"]
CLEAN = {"clean": True, "launch_id": "launch-old", "timestamp": "2031-03-08T04:00:00+00:00"}
UNCLEAN = {"clean": False, "launch_id": "launch-old", "timestamp": "2031-03-08T04:00:00+00:00"}


def job(name, type_, status, **kw):
    return {"name": name, "type": type_, "status": status, **kw}


SCENARIOS = {
    "unclean: running work waits for the operator": {
        "marker": UNCLEAN,
        "jobs": [job("up", "UPLOAD_LOCAL", "RUNNING", execution=True, lanes=["TRANSFER_LOCAL"], lease="disk:upload"),
                 job("tg", "TELEGRAM_TRANSFER", "QUEUED", error="x" * 1200, current_operation="Waiting"),
                 job("ps", "MEDIA_MANAGER", "PAUSING", checkpoint={"done": 3, "of": 9}),
                 job("cr", "METADATA_ASSETS", "CANCEL_REQUESTED", detail='{"operations": ["metadata"]}'),
                 job("rc", "BACKUP_CREATE", "RECOVERING"),
                 job("pa", "UPLOAD_LOCAL", "PAUSED"),
                 job("it", "TELEGRAM_TRANSFER", "INTERRUPTED"),
                 job("done", "UPLOAD_LOCAL", "COMPLETED"),
                 job("ca", "CONTENT_AUTOMATION", "RUNNING", execution=True)],
    },
    "unclean: maintenance is discarded, an operator's stop kept": {
        "marker": None,
        "jobs": [job("a1", "ASSET_PREFETCH", "RUNNING", execution=True), job("a2", "PREVIEW_PREFETCH", "CANCEL_REQUESTED"),
                 job("a3", "ASSET_PREFETCH", "PAUSED"), job("a4", "PREVIEW_PREFETCH", "QUEUED")],
    },
    "clean: queued work still waits, maintenance and removed kinds go": {
        "marker": CLEAN,
        "jobs": [job("q1", "UPLOAD_LOCAL", "QUEUED"), job("q2", "PREVIEW_PREFETCH", "QUEUED"), job("q3", "OLD_KIND", "QUEUED"),
                 job("q4", "ASSET_PREFETCH", "RUNNING"), job("q5", "CONTENT_AUTOMATION", "QUEUED"), job("q6", "BACKUP_CREATE", "RUNNING", execution=True),
                 job("q7", "UPLOAD_LOCAL", "RECOVERING"), job("q8", "TELEGRAM_TRANSFER", "INTERRUPTED")],
        "suppressed": {"ASSET_PREFETCH": True, "PREVIEW_PREFETCH": False},
    },
    "clean: image sync needs a manual start": {
        "marker": CLEAN,
        "jobs": [job("m1", "ENTITY_IMAGE_SYNC", "QUEUED", detail='{"manual": true}'), job("m2", "ENTITY_IMAGE_SYNC", "QUEUED"),
                 job("m3", "ENTITY_IMAGE_SYNC", "QUEUED", detail="not json")],
    },
    "clean: old per-channel metadata jobs merged": {
        "marker": CLEAN,
        "jobs": [job("s1", "METADATA_SYNC", "QUEUED", detail='{"channels": ["1"]}'), job("s2", "METADATA_SYNC", "QUEUED", detail='{"channels": ["2", "1"]}'),
                 job("s3", "METADATA_SYNC", "PAUSED", detail='{"channels": ["3"]}')],
    },
    "unclean: leases and slots of the previous run": {
        "marker": {"clean": "yes"},
        "jobs": [job("l1", "UPLOAD_LOCAL", "RUNNING", execution=True, lanes=["TRANSFER_LOCAL", "TRANSFER_TELEGRAM"], lease="net:telegram")],
        "leases": [{"resource_key": "own", "owner_launch_id": LAUNCH, "state": "ACTIVE", "expires_at": "2031-03-08T06:00:00+00:00"},
                   {"resource_key": "stale", "owner_launch_id": "launch-old", "state": "RESERVED", "expires_at": None},
                   {"resource_key": "timed-out", "owner_launch_id": LAUNCH, "state": "ACTIVE", "expires_at": "2031-03-08T05:00:00+00:00"},
                   {"resource_key": "gone", "owner_launch_id": "launch-old", "state": "RELEASED", "expires_at": None}],
        "temp": [("tg_upload_old", 3 * 86400), ("tg_upload_new", 60), ("archive_x_recovery_x", 2 * 86400), ("other_old", 5 * 86400)],
    },
    "nothing to do": {"marker": CLEAN, "jobs": []},
}


def rows(conn, table):
    cur = conn.execute(f"SELECT * FROM {table} ORDER BY rowid")
    names = [d[0] for d in cur.description]
    out = []
    for r in cur.fetchall():
        d = dict(zip(names, r))
        d.pop("event_id", None)  # random
        out.append(d)
    return out


def state(db):
    s = {t: rows(db.conn, t) for t in TABLES}
    s["settings"] = [dict(zip(("key", "value"), r)) for r in db.conn.execute(
        "SELECT key,value FROM settings WHERE key LIKE 'recovery.%' OR key LIKE 'maintenance.%' ORDER BY key").fetchall()]
    return s


def setup(db, sc, temp_root):
    c = db.conn
    for i, j in enumerate(sc["jobs"]):
        ts = f"2031-03-08T04:{i:02d}:00+00:00"
        execution = f"exec-{j['name']}" if j.get("execution") else None
        c.execute("INSERT INTO jobs(id,job_type,status,detail,error,current_operation,created_at,updated_at,execution_id,worker_id,lease_id,"
                  "lease_expires_at,last_heartbeat_at,worker_state) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                  (j["name"], j["type"], j["status"], j.get("detail", ""), j.get("error"), j.get("current_operation"), ts, ts, execution,
                   "worker-old" if execution else None, f"lease-{j['name']}" if execution else None,
                   "2031-03-08T05:30:00+00:00" if execution else None, ts if execution else None, "RUNNING" if execution else "IDLE"))
        if execution:
            c.execute("INSERT INTO job_executions(execution_id,job_id,attempt,worker_id,lease_id,status,started_at,heartbeat_at,lease_expires_at,failure_class) "
                      "VALUES(?,?,?,?,?,?,?,?,?,?)", (execution, j["name"], 1, "worker-old", f"lease-{j['name']}", "RUNNING", ts, ts, "2031-03-08T05:30:00+00:00", ""))
            for k, lane in enumerate(j.get("lanes", [])):
                c.execute("INSERT INTO execution_lane_slots(slot_id,lane_id,job_id,execution_id,lease_id,state,acquired_at,expires_at,last_heartbeat) VALUES(?,?,?,?,?,?,?,?,?)",
                          (f"slot-{j['name']}-{k}", lane, j["name"], execution, f"lease-{j['name']}", "ACTIVE", ts, "2031-03-08T05:30:00+00:00", ts))
            if j.get("lease"):
                c.execute("INSERT INTO resource_leases(resource_key,job_id,owner_launch_id,acquired_at,updated_at,lease_id,execution_id,resource_class,resource_type,"
                          "reserved_amount,actual_amount,created_at,expires_at,last_heartbeat,state) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                          (j["lease"], j["name"], "launch-old", ts, ts, f"lease-{j['name']}", execution, "io", "disk", 1, 0, ts, "2031-03-08T05:30:00+00:00", ts, "ACTIVE"))
        if "checkpoint" in j:
            c.execute("INSERT INTO job_checkpoints(job_id,payload,updated_at) VALUES(?,?,?)", (j["name"], json.dumps(j["checkpoint"]), ts))
    for le in sc.get("leases", []):
        c.execute("INSERT INTO resource_leases(resource_key,job_id,owner_launch_id,acquired_at,updated_at,resource_class,resource_type,reserved_amount,actual_amount,"
                  "expires_at,state) VALUES(?,?,?,?,?,?,?,?,?,?,?)",
                  (le["resource_key"], None, le["owner_launch_id"], "2031-03-08T04:00:00+00:00", "2031-03-08T04:00:00+00:00", "io", "disk", 1, 0, le["expires_at"], le["state"]))
    if sc.get("marker") is not None:
        c.execute("INSERT INTO settings(key,value) VALUES('recovery.clean_shutdown',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value", (json.dumps(sc["marker"]),))
    else:
        c.execute("DELETE FROM settings WHERE key='recovery.clean_shutdown'")
    for kind, on in sc.get("suppressed", {}).items():
        c.execute("INSERT INTO settings(key,value) VALUES(?,?)", (f"maintenance.operator_suppressed.{kind}", json.dumps({"suppressed": on, "job_id": "", "reason": "", "timestamp": "t"})))
    c.commit()
    for name, age in sc.get("temp", []):
        p = temp_root / name
        p.mkdir()
        os.utime(p, (BASE - age, BASE - age))


def run(sc):
    from telegram_archive import config
    clock = {"secs": BASE}

    class FakeDT(_dt.datetime):
        @classmethod
        def now(cls, tz=None):
            return cls.fromtimestamp(clock["secs"], tz)

    real_dt, real_time, real_gettempdir = _dt.datetime, time.time, tempfile.gettempdir
    tmp = Path(tempfile.mkdtemp())
    temp_root = tmp / "temp"
    temp_root.mkdir()
    (tmp / "data").mkdir()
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
        content_automation = mgr_module.content_automation
        real_set_runtime, real_pause = content_automation.set_runtime, content_automation.pause_qbittorrent_automation_torrents
        db = Database(tmp / "a.db")
        # Opening the database wrote its own rows; start from known ones.
        db.conn.execute("DELETE FROM settings WHERE key LIKE 'recovery.%' OR key LIKE 'maintenance.%'")
        db.conn.commit()
        setup(db, sc, temp_root)
        start = state(db)
        logs, resets = [], []

        def log(message, level="INFO", *, event="application", job_id=None, operation=None, details=None, error=None):
            logs.append({"message": message, "level": level, "event": event, "job_id": job_id, "details": details})

        db.log = log
        content_automation.set_runtime = lambda _db, **kw: resets.append(kw)

        async def no_pause(_db):
            return None

        content_automation.pause_qbittorrent_automation_torrents = no_pause
        config.DATA_DIR = tmp / "data"
        tempfile.gettempdir = lambda: str(temp_root)
        os.environ["ARCHIVE_X_LAUNCH_ID"] = LAUNCH

        async def go():
            m = mgr_module.JobManager(db, None, None)
            m._worker = lambda: asyncio.sleep(0)
            m._watch_job_lifecycle = lambda: asyncio.sleep(0)
            m._backup_schedule_loop = lambda: asyncio.sleep(0)
            m.watchdogs.start = lambda: None
            time.time = lambda: float(clock["secs"])
            try:
                m.start()
            finally:
                time.time = real_time
            for t in (m.task, m._lifecycle_watchdog, m._backup_scheduler):
                if t:
                    await t

        asyncio.run(go())
        end = state(db)
        left = sorted(p.name for p in temp_root.iterdir())
        db.conn.close()
        content_automation.set_runtime, content_automation.pause_qbittorrent_automation_torrents = real_set_runtime, real_pause
    finally:
        _dt.datetime = real_dt
        config.datetime = real_dt
        time.time = real_time
        tempfile.gettempdir = real_gettempdir
    return {"temp": [list(t) for t in sc.get("temp", [])], "start": start, "end": end, "logs": logs,
            "reset_content_automation": [r == {"operator_started": False, "paused": False} for r in resets], "temp_left": left}


def build():
    os.environ.pop("ARCHIVE_X_PROXY_KEY", None)
    os.environ["ARCHIVE_X_ENCRYPTION_KEY"] = "recovery-vectors-key-0123456789abcdef0123"
    return {"base": BASE, "launch_id": LAUNCH, "cases": {name: run(sc) for name, sc in SCENARIOS.items()}}


def main():
    text = json.dumps(build(), ensure_ascii=False, indent=1) + "\n"
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT.relative_to(ROOT)} is out of date: run python tools/parity/gen_recovery_vectors.py")
        print("recovery vectors are up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT.relative_to(ROOT), f"({len(text) // 1024} KiB)")


if __name__ == "__main__":
    main()
