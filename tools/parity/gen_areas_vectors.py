"""Record `telegram_transfer_diagnostics` and `content_automation_diagnostics` (`core/diagnostics.py`) for `ax_diag::areas`.

Each case runs the real function over a real temporary database holding the case's jobs, verified transfers and automation items, with
the structured event tail patched to the case's events. What each read answered is kept (as text: the case file is sorted, and the
order of keys is what the database answers with), and so is the function's answer as `json.dumps` writes it. A case can make a read
raise. `crates/ax-diag/tests/areas.rs` answers the same reads and compares the text.

    python tools/parity/gen_areas_vectors.py            # rewrite the cases
    python tools/parity/gen_areas_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import copy
import json
import sqlite3
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-diag" / "tests" / "areas_cases.json"


def job(jid, job_type, status="RUNNING", minute=0, **extra):
    row = {"id": jid, "job_type": job_type, "status": status, "source_channel": "", "destination_channel": "", "detail": "{}",
           "created_at": f"2026-01-01T00:{minute:02d}:00", "updated_at": f"2026-01-02T00:{minute:02d}:00", "progress": 0.0, "completed": 0,
           "total": 0, "current_operation": "", "current_item": "", "error": ""}
    row.update(extra)
    return row


TRANSFER_JOBS = [
    job("t1", "TELEGRAM_TRANSFER", minute=9, completed=3, total=10, current_item="Film.mkv", current_operation="Moving",
        detail=json.dumps({"source": "channels", "source_channels": ["-1001"], "destination_channel": "-1002", "preparation": "metadata",
                           "preparation_jobs": {"metadata": "p1", "thumbs": "gone", "": 5}})),
    job("p1", "METADATA_CHANNEL_PIPELINE", "FAILED", minute=8, error="pipeline failed"),
    job("u2", "UPLOAD_LOCAL", "COMPLETED", minute=7, completed="5", total=6.9, error="x" * 1200),
    job("m3", "MEDIA_MANAGER", "QUEUED", minute=6, detail="not json"),
    job("b4", "BACKUP_CREATE", minute=5),
    job("t5", "TELEGRAM_TRANSFER", "FAILED", minute=4, error="FloodWait", detail=json.dumps({"preparation_jobs": []})),
    job("t6", "TELEGRAM_TRANSFER", "PAUSED", minute=3, detail=json.dumps({"preparation_jobs": {}})),
]
EVENTS = [
    {"ts": "1", "event": "transfer.item", "level": "WARN", "message": "slow", "job_id": "t1"},
    {"ts": "2", "event": "job.progress", "level": "error", "message": "Telegram Transfer stalled", "details": {"job_id": "t5"}},
    {"ts": "3", "event": "TRANSFER.done", "level": "INFO", "message": "ok"},
    {"ts": "3b", "event": "TRANSFER.retry", "level": "WARN", "message": "retrying"},
    {"ts": "4", "event": "upload", "level": None, "message": "telegram TRANSFER fine"},
    {"ts": "5", "event": "x.transfer", "level": "critical", "message": "m" * 1100, "details": "not an object", "job_id": 0},
    {"ts": "6", "event": "content_automation.tick", "level": "WARN", "message": "item stuck", "job_id": "c1"},
    {"ts": "7", "event": "Content_Automation", "level": "ERROR", "message": ""},
    {"ts": "8", "event": "other", "level": "WARN", "message": "CONTENT AUTOMATION failed for Straße"},
    {"ts": "9", "event": "other", "level": "DEBUG", "message": "content automation"},
    {"ts": "10", "event": None, "message": None, "level": "ERROR"},
]
AUTOMATION_JOBS = [
    job("c1", "CONTENT_AUTOMATION", minute=20, completed=1, total=3, current_item="Release", error=""),
    job("c2", "CONTENT_AUTOMATION", "FAILED", minute=19, error="no space"),
    job("k1", "METADATA_CHANNEL_PIPELINE", minute=18, detail=json.dumps({"parent_job_id": "c1"}), current_operation="Matching"),
    job("k2", "TELEGRAM_TRANSFER", "FAILED", minute=17, detail=json.dumps({"parent_job_id": "c2"}), error="lost"),
    job("k3", "TELEGRAM_TRANSFER", minute=16, detail=json.dumps({"parent_job_id": "someone else"})),
    job("k4", "UPLOAD_LOCAL", minute=15, detail=json.dumps({"parent_job_id": "c1"})),
    job("k5", "METADATA_CHANNEL_PIPELINE", minute=14, detail="broken"),
]
ITEMS = [("i1", "DONE", "PUBLISHED", "CLEANED"), ("i2", "DONE", "ALREADY_PUBLISHED", "PENDING"), ("i3", "FAILED", "TRANSFERRING", "PENDING"),
         ("i4", "QUEUED", "DISCOVERED", "CLEANED"), ("i5", "DONE", "READY_TO_TRANSFER", None)]


def case(name, area, limit=8, jobs=(), events=(), verified=0, items=(), raises=None):
    return {"name": name, "area": area, "limit": limit, "jobs": list(jobs), "events": list(events), "verified": verified, "items": list(items),
            "raises": raises}


T, A = "telegram_transfer", "content_automation"
CASES = [
    case("transfers", T, jobs=TRANSFER_JOBS, events=EVENTS, verified=3),
    case("transfers with nothing", T),
    case("transfers with a limit of one", T, limit=1, jobs=TRANSFER_JOBS, events=EVENTS),
    case("transfers with a limit past the cap", T, limit=40, jobs=TRANSFER_JOBS, events=EVENTS * 20),
    case("transfers with a limit of zero", T, limit=0, jobs=TRANSFER_JOBS, events=EVENTS),
    case("transfers with a negative limit", T, limit=-3, jobs=TRANSFER_JOBS, events=EVENTS),
    case("transfers with a detail that is a list", T, jobs=[job("t1", "TELEGRAM_TRANSFER", minute=9, error="first"),
                                                         job("t2", "TELEGRAM_TRANSFER", minute=8, detail="[1]")], events=EVENTS),
    case("transfers with a detail that is a number", T, jobs=[job("t2", "TELEGRAM_TRANSFER", detail="5")]),
    case("transfers with a detail that is null", T, jobs=[job("t2", "TELEGRAM_TRANSFER", detail="null")]),
    case("transfers with a count that is not a number", T, jobs=[job("t2", "UPLOAD_LOCAL", completed="abc")]),
    case("transfers with a count with underscores", T, jobs=[job("t2", "UPLOAD_LOCAL", completed=" 1_5 ", total="-3")]),
    case("transfers whose job list cannot be read", T, raises="jobs"),
    case("transfers whose verified count cannot be read", T, jobs=TRANSFER_JOBS[:1], raises="verified"),
    case("transfers with many failed jobs", T, limit=2, jobs=[job(f"f{i}", "UPLOAD_LOCAL", "FAILED", minute=i, error=f"e{i}") for i in range(9)]),
    case("automation", A, jobs=AUTOMATION_JOBS, events=EVENTS, items=ITEMS),
    case("automation with nothing", A),
    case("automation with a limit of one", A, limit=1, jobs=AUTOMATION_JOBS, events=EVENTS * 3, items=ITEMS),
    case("automation with a large limit", A, limit=30, jobs=AUTOMATION_JOBS, events=EVENTS, items=ITEMS),
    case("automation with a child whose detail is a list", A, jobs=[job("c1", "CONTENT_AUTOMATION", minute=9),
                                                                    job("k1", "TELEGRAM_TRANSFER", minute=8, detail=json.dumps({"parent_job_id": "c1"})),
                                                                    job("k2", "TELEGRAM_TRANSFER", minute=7, detail="[]")]),
    case("automation whose schema cannot be made", A, raises="schema"),
    case("automation whose counts cannot be read", A, jobs=AUTOMATION_JOBS, raises="counts"),
    case("automation with a count that is a list", A, jobs=[job("c1", "CONTENT_AUTOMATION", total="[1]")]),
    case("automation with many children", A, limit=1, jobs=[job("c1", "CONTENT_AUTOMATION", minute=59)] +
         [job(f"k{i:02d}", "TELEGRAM_TRANSFER", minute=i, detail=json.dumps({"parent_job_id": "c1"})) for i in range(30)]),
]

ERROR = {"jobs": sqlite3.OperationalError("database is locked"), "verified": sqlite3.OperationalError("no such table: transfer_locations"),
         "schema": sqlite3.DatabaseError("database disk image is malformed"), "counts": RuntimeError("counts stopped")}


def run_case(spec):
    from telegram_archive.core import diagnostics
    from telegram_archive.core.database import Database
    from telegram_archive.operations import automation

    tmp = tempfile.TemporaryDirectory()
    db = Database(Path(tmp.name) / "s.db")
    automation._ensure_schema(db)
    with db.lock:
        for j in spec["jobs"]:
            cols = ",".join(j)
            db.conn.execute(f"INSERT INTO jobs({cols},destructive) VALUES({','.join('?' for _ in j)},0)", list(j.values()))
        for n in range(spec["verified"]):
            db.conn.execute("INSERT INTO transfer_locations(source_channel,source_message_id,destination_channel,destination_message_id,transferred_at)"
                            " VALUES('-1001',?,'-1002',?,'2026-01-01')", (n, n))
        db.conn.execute("INSERT INTO transfer_locations(source_channel,source_message_id,destination_channel,destination_message_id,status,transferred_at)"
                        " VALUES('-1001',99,'-1002',99,'FAILED','2026-01-01')")
        for key, status, plan, cleanup in spec["items"]:
            db.conn.execute("INSERT INTO automation_items(item_key,source_url,title,status,content_plan_status,source_cleanup_state,created_at,updated_at)"
                            " VALUES(?,?,?,?,?,?,'t','t')", (key, "https://example.invalid/" + key, key, status, plan, cleanup))
        db.conn.commit()
    reads = {"jobs": {}, "active": {}, "get": {}}
    real_jobs, real_active, real_get = db.jobs, db.active_jobs, db.get_job
    raises = spec["raises"]

    def jobs(limit=50):
        if raises == "jobs":
            raise ERROR["jobs"]
        rows = real_jobs(limit)
        reads["jobs"][str(limit)] = rows
        return rows

    def active_jobs(job_type=None):
        rows = real_active(job_type)
        reads["active"][str(job_type)] = rows
        return rows

    def get_job(job_id):
        row = real_get(job_id)
        reads["get"][str(job_id)] = row
        return row
    db.jobs, db.active_jobs, db.get_job = jobs, active_jobs, get_job
    with db.lock:
        reads["verified"] = dict(db.conn.execute("SELECT COUNT(*) n FROM transfer_locations WHERE status='VERIFIED'").fetchone())["n"]
        reads["counts"] = [[r["status"], r["c"]] for r in db.conn.execute("SELECT status,COUNT(*) c FROM automation_items GROUP BY status").fetchall()]
        reads["count"] = {
            "prepared": db.conn.execute("SELECT COUNT(*) c FROM automation_items WHERE content_plan_status IN ('READY_TO_TRANSFER','TRANSFERRING','DELIVERY_VERIFIED','ALREADY_PUBLISHED','PUBLISHED')").fetchone()["c"],
            "published": db.conn.execute("SELECT COUNT(*) c FROM automation_items WHERE content_plan_status IN ('PUBLISHED','ALREADY_PUBLISHED')").fetchone()["c"],
            "cleaned": db.conn.execute("SELECT COUNT(*) c FROM automation_items WHERE source_cleanup_state='CLEANED'").fetchone()["c"],
        }
    if raises in ("verified", "counts"):
        # the area reads these with `db.conn.execute`: a connection whose reads of that table raise
        real_conn, table = db.conn, "transfer_locations" if raises == "verified" else "automation_items"

        class Conn:
            def execute(self, sql, *args):
                if table in sql:
                    raise ERROR[raises]
                return real_conn.execute(sql, *args)

            def __getattr__(self, name):
                return getattr(real_conn, name)
        db.conn = Conn()
    saved = (diagnostics.structured_event_tail, automation._ensure_schema)
    asked = []

    def tail(limit=500):
        asked.append(limit)
        return copy.deepcopy(spec["events"])
    diagnostics.structured_event_tail = tail
    if raises == "schema":
        def broken(_db):
            raise ERROR["schema"]
        automation._ensure_schema = broken
    try:
        fn = diagnostics.telegram_transfer_diagnostics if spec["area"] == T else diagnostics.content_automation_diagnostics
        answer = fn(db, limit=spec["limit"])
    finally:
        diagnostics.structured_event_tail, automation._ensure_schema = saved
        if raises in ("verified", "counts"):
            db.conn = real_conn
        db.close()
        tmp.cleanup()
    reads["active"] = dict(sorted(reads["active"].items()))     # read in the order of a set of job types, which the hash seed decides
    return {"name": spec["name"], "area": spec["area"], "limit": spec["limit"], "raises": raises,
            "raised": {k: f"{type(e).__name__}: {e}" for k, e in ERROR.items()}.get(raises),
            "reads": json.dumps(reads), "events": json.dumps(spec["events"]), "tail_asked": asked, "answer": json.dumps(answer)}


def build() -> str:
    names = [c["name"] for c in CASES]
    assert len(names) == len(set(names)), "case names must be unique"
    return json.dumps({"cases": [run_case(c) for c in CASES]}, indent=1, sort_keys=True) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text() != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_areas_vectors.py")
        print("up to date")
        return
    OUT.write_text(text)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
