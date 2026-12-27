"""Record the Metadata & Assets diagnostics for `ax_diag`: `progress_snapshot` (`engines/metadata_channel_pipeline.py`) for
`ax_diag::metadata_progress`, and `metadata_assets_diagnostics` (`core/diagnostics.py`) for `ax_diag::areas::metadata_assets`.

`progress` cases run the real `progress_snapshot` on saved checkpoints of every shape, with the clock fixed; what it noted as an ignored
error is recorded too. `area` cases run the real `metadata_assets_diagnostics` over a real temporary database holding the case's jobs,
with the event tail and the publication counts patched (or made to raise); each read is kept as text (the case file is sorted, and
the order of keys is what the database answers with). `crates/ax-diag/tests/metadata_area.rs` replays both.

    python tools/parity/gen_metadata_area_vectors.py            # rewrite the cases
    python tools/parity/gen_metadata_area_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import copy
import json
import sqlite3
import sys
import tempfile
import types
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-diag" / "tests" / "metadata_area_cases.json"
NOW = 1_800_000_000.0


def phase(state, completed=None, total=None, **extra):
    pp = {k: v for k, v in (("completed", completed), ("total", total)) if v is not None}
    pp.update(extra)
    return state, pp


def channel(cid, state="PROCESSING", phases=None, **extra):
    phases = phases or {}
    entry = {"channel_id": cid, "state": state, "phases": {k: v[0] for k, v in phases.items()},
             "phase_progress": {k: v[1] for k, v in phases.items()}}
    entry.update(extra)
    return entry


FULL = {
    "stages": ["inventory", "Metadata_Match", " performer_data ", "related_entities", "playback_snapshots", "metadata", 5, None],
    "channel_queue": [
        channel("-1001", "COMPLETED", {"inventory": phase("COMPLETED", 40, 40), "metadata": phase("completed_with_errors", 30, 40),
                                       "performers": phase("COMPLETED"), "channel_data": phase("FAILED", 2, 9), "snapshots": phase("COMPLETED", 0, 0)},
                counts={"videos": 40, "failed": "2", "published_ready": 9}, readiness={"published_ready": 0, "needs_review": 3, "snapshot_pending": "4"},
                videos=[1, 2, 3], error=""),
        channel("-1002", "processing", {"inventory": phase("COMPLETED", 10, 10), "metadata": phase("PROCESSING", 4, 12, current_item="Film.mkv",
                                                                                                   eta_seconds=125.5, eta_text="2m 06s"),
                                        "performers": phase("PROCESSING", " 3 ", "9.7", current_item="Jane", eta_seconds="61"),
                                        "snapshots": phase(None, 1, 5)},
                counts={"needs_review": 2}, videos=["a", "b"], error="FloodWait for 30 s"),
        "not an entry",
        channel("-1003", None, {}, videos="many"),
    ],
    "current_channel_index": 1, "current_phase": "", "progress_started_at": NOW - 100.0,
    "caption_reconciliation": {"state": "PENDING", "total": 10, "completed": 3},
    "_stage_progress_peak": 12.5,
}


def with_(base, **change):
    out = copy.deepcopy(base)
    out.update(change)
    return out


def ints(*values):
    """A checkpoint whose numbers are each of `values` in turn (completed, total and the counts)."""
    return {"stages": ["metadata"], "progress_started_at": NOW - 10, "channel_queue": [
        channel(f"c{i}", "PROCESSING", {"metadata": phase("PROCESSING", v, 10)}, counts={"videos": v, "failed": v}, readiness={"snapshot_pending": v})
        for i, v in enumerate(values)]}


PROGRESS = {
    "a full checkpoint": json.dumps(FULL),
    "a checkpoint handed over as an object": FULL,
    "empty text": "",
    "an empty object": "{}",
    "text that is not JSON": "{not json",
    "a list": "[]",
    "a number": "123",
    "null": "null",
    "nothing": None,
    "a number that is not text": 7,
    "numbers of every shape": json.dumps(ints(" 12 ", "1_000", "1.9", "-2.5", "1e3", "inf", "nan", "abc", True, 3.7, [1], {}, "+7", "1__0",
                                              "_1", ".5", "5.", "1_0.5", "0x10", "1_", "1e+2", "Infinity", "1e", "e5", ".", "  -3.99e1  ", "1.5e-3", None, False)),
    "an endless time left": json.dumps(with_(FULL, channel_queue=[channel("x", "PROCESSING", {"metadata": phase("PROCESSING", 1, 4, eta_seconds="inf")})])),
    "an endless time left as a big exponent": json.dumps({"stages": ["metadata"], "channel_queue": [
        channel("x", "PROCESSING", {"metadata": phase("PROCESSING", 1, 4, eta_seconds="1e400")})]}),
    "a time left that is not a number": json.dumps({"stages": ["metadata", "snapshots"], "progress_started_at": NOW - 50, "channel_queue": [
        channel("x", "PROCESSING", {"metadata": phase("PROCESSING", 1, 4, eta_seconds="soon"), "snapshots": phase("PROCESSING", 1, 4, eta_seconds=[1])})]}),
    "a time left of nan and true": json.dumps({"stages": ["metadata", "snapshots"], "progress_started_at": NOW - 50, "channel_queue": [
        channel("x", "PROCESSING", {"metadata": phase("PROCESSING", 1, 4, eta_seconds="nan"), "snapshots": phase("PROCESSING", 1, 4, eta_seconds=True)})]}),
    "a negative time left": json.dumps({"stages": ["metadata"], "channel_queue": [channel("x", "PROCESSING", {"metadata": phase("PROCESSING", 1, 4, eta_seconds=-30)})]}),
    "a time left only once it is processing": json.dumps({"stages": ["metadata"], "channel_queue": [
        channel("x", "PENDING", {"metadata": phase("PENDING", 1, 4, eta_seconds=9999)})]}),
    "an endless time left in other words": json.dumps({"stages": ["metadata"], "channel_queue": [
        channel("x", "PROCESSING", {"metadata": phase("PROCESSING", 1, 4, eta_seconds=" Infinity ")})]}),
    "a time left with spaces": json.dumps({"stages": ["metadata"], "channel_queue": [channel("x", "PROCESSING", {"metadata": phase("PROCESSING", 1, 4, eta_seconds=" 75 ")})]}),
    "a time left of minus zero": json.dumps({"stages": ["metadata"], "progress_started_at": NOW - 50, "channel_queue": [
        channel("x", "PROCESSING", {"metadata": phase("PROCESSING", 4, 4, eta_seconds=-0.0)})]}),
    "a time left of nan before a number": json.dumps({"stages": ["metadata", "snapshots"], "channel_queue": [
        channel("x", "PROCESSING", {"metadata": phase("PROCESSING", 1, 4, eta_seconds="nan"), "snapshots": phase("PROCESSING", 1, 4, eta_seconds=61)})]}),
    "exactly an hour left": json.dumps({"stages": ["metadata"], "channel_queue": [channel("x", "PROCESSING", {"metadata": phase("PROCESSING", 1, 4, eta_seconds=3600)})]}),
    "a stage named by its alias alone": json.dumps(with_(FULL, stages=["metadata_match"])),
    "captions done at their total": json.dumps(with_(FULL, caption_reconciliation={"total": 4, "completed": 4})),
    "hours left": json.dumps({"stages": ["metadata"], "channel_queue": [channel("x", "PROCESSING", {"metadata": phase("PROCESSING", 1, 4, eta_seconds=7322.1)})]}),
    "a minute and a second left": json.dumps({"stages": ["metadata"], "channel_queue": [channel("x", "PROCESSING", {"metadata": phase("PROCESSING", 1, 4, eta_seconds=60.4)})]}),
    "the rate gives the time left": json.dumps({"stages": ["metadata"], "progress_started_at": NOW - 37.0, "channel_queue": [
        channel("x", "PROCESSING", {"metadata": phase("PROCESSING", 7, 100)})]}),
    "the rate under a second": json.dumps({"stages": ["metadata"], "progress_started_at": NOW - 0.5, "channel_queue": [
        channel("x", "PROCESSING", {"metadata": phase("PROCESSING", 7, 100)})]}),
    "the slowest phase wins over the rate": json.dumps({"stages": ["metadata", "snapshots"], "progress_started_at": NOW - 10, "channel_queue": [
        channel("x", "PROCESSING", {"metadata": phase("PROCESSING", 5, 10, eta_seconds=3), "snapshots": phase("PROCESSING", 1, 10, eta_seconds=4000)})]}),
    "a clock as text": json.dumps(with_(FULL, progress_started_at=str(NOW - 3600))),
    "a clock of true": json.dumps(with_(FULL, progress_started_at=True)),
    "a clock of nan": json.dumps(with_(FULL, progress_started_at="nan")),
    "a clock of inf": json.dumps(with_(FULL, progress_started_at="inf")),
    "a clock in the future": json.dumps(with_(FULL, progress_started_at=NOW + 100)),
    "a negative clock": json.dumps(with_(FULL, progress_started_at=-5)),
    "a clock that is not a number": json.dumps(with_(FULL, progress_started_at="later")),
    "a clock that is a list": json.dumps(with_(FULL, progress_started_at=[1])),
    "a peak above the progress": json.dumps(with_(FULL, _stage_progress_peak=99.5)),
    "a peak that is true": json.dumps(with_(FULL, _stage_progress_peak=True)),
    "a peak that is text": json.dumps(with_(FULL, _stage_progress_peak="50")),
    "a whole-number peak": json.dumps(with_(FULL, _stage_progress_peak=100)),
    "the current channel out of range": json.dumps(with_(FULL, current_channel_index=9)),
    "a negative current channel": json.dumps(with_(FULL, current_channel_index=-1)),
    "the current channel as text": json.dumps(with_(FULL, current_channel_index="0")),
    "the current phase given": json.dumps(with_(FULL, current_phase="snapshots")),
    "caption reconciliation running": json.dumps(with_(FULL, current_phase="caption_reconciliation", current_file="caption 4 of 10")),
    "captions done past their total": json.dumps(with_(FULL, caption_reconciliation={"total": "4", "completed": 9, "updated": 1})),
    "captions that are a list": json.dumps(with_(FULL, caption_reconciliation=[1, 2])),
    "stages that are not a list": json.dumps(with_(FULL, stages="metadata")),
    "no stages": json.dumps(with_(FULL, stages=[])),
    "a queue that is not a list": json.dumps(with_(FULL, channel_queue={"a": 1})),
    "a state that is a number": json.dumps({"channel_queue": [channel("x", 5, {"metadata": phase(7, 1, 2)})], "stages": ["metadata"]}),
    "phases and progress that are lists": json.dumps({"channel_queue": [{"channel_id": 5, "phases": [1], "phase_progress": [2], "counts": [3],
                                                                         "readiness": "x", "videos": [0, 0, 0, 0]}]}),
    "completed past the total": json.dumps({"stages": ["metadata"], "channel_queue": [channel("x", "PROCESSING", {"metadata": phase("PROCESSING", 15, 10)})]}),
    "completed below zero": json.dumps({"stages": ["metadata"], "channel_queue": [channel("x", "PROCESSING", {"metadata": phase("PROCESSING", -4, 10)})]}),
    "completed with no total": json.dumps({"stages": ["metadata"], "channel_queue": [channel("x", "PROCESSING", {"metadata": phase("PROCESSING", 6, None)})]}),
    "a negative total": json.dumps({"stages": ["metadata"], "channel_queue": [channel("x", "PROCESSING", {"metadata": phase("COMPLETED", 3, -2)})]}),
    "incomplete channels": json.dumps({"stages": ["metadata"], "channel_queue": [channel("a", "INCOMPLETE"), channel("b", "completed"), channel("c", "FAILED")]}),
    "every phase done": json.dumps({"progress_started_at": NOW - 5, "channel_queue": [
        channel("a", "COMPLETED", {p: phase("COMPLETED", 3, 3) for p in ("inventory", "metadata", "performers", "channel_data", "snapshots")})]}),
}

STATE = {"inventory": phase("COMPLETED", 5, 5), "metadata": phase("FAILED", 2, 5), "snapshots": phase("PROCESSING", 1, 4, current_item="clip.mp4")}
CHECKPOINT = json.dumps({"stages": ["inventory", "metadata", "snapshots"], "progress_started_at": NOW - 60, "current_channel_index": 0,
                         "channel_queue": [channel("-1001", "PROCESSING", STATE, error="x" * 1200), channel("-1002", "PENDING", {"metadata": phase("FAILED")})]})


def job(jid, job_type="METADATA_CHANNEL_PIPELINE", status="RUNNING", minute=0, **extra):
    row = {"id": jid, "job_type": job_type, "status": status, "source_channel": "", "destination_channel": "", "detail": "{}",
           "created_at": f"2026-01-01T00:{minute:02d}:00", "updated_at": f"2026-01-02T00:{minute:02d}:00", "progress": 0.0, "completed": 0,
           "total": 0, "current_operation": "", "current_item": "", "error": ""}
    row.update(extra)
    return row


JOBS = [
    job("m1", minute=30, completed=3, total="10", current_operation="Matching", current_item="Film.mkv", detail=CHECKPOINT),
    job("m2", status="FAILED", minute=29, error="pipeline failed " + "e" * 1100, detail=json.dumps({"channel_queue": [channel("-1003", "FAILED", error="no access")]})),
    job("t1", "TELEGRAM_TRANSFER", minute=28),
    job("m3", status="COMPLETED", minute=27, detail="not json"),
    job("m4", status="QUEUED", minute=26, detail=""),
]
EVENTS = [
    {"ts": "1", "event": "metadata_assets.phase_failed", "level": "ERROR", "job_id": "m1", "operation": "match", "message": "phase failed",
     "error": {"type": "OSError", "api_token": "t"}, "details": {"phone": "+1", "channel": "-1001"}},
    {"ts": "2", "event": "x", "level": "warn", "job_id": "m2", "message": "m" * 1100},
    {"ts": "3", "event": "x", "level": "INFO", "job_id": "m1", "message": "fine"},
    {"ts": "4", "event": "x", "level": "ERROR", "job_id": "t1", "message": "another job"},
    {"ts": "5", "event": "x", "level": "critical", "job_id": "m3", "message": None, "error": "text error", "details": [1]},
    {"ts": "6", "event": "x", "level": None, "job_id": "m1"},
    {"ts": "7", "event": "x", "level": "ERROR", "message": "no job"},
]
READINESS = {"total": 12, "published_ready": 7, "metadata_pending": 1, "entity_pending": 2, "snapshot_pending": 3, "catalogue_pending": 0,
             "needs_review": 1, "card_image_pending": 0, "not_streamable": 0, "suggestion_pending_review": 0, "not_in_library": 5}


def area(name, limit=12, jobs=JOBS, events=EVENTS, raises=None):
    return {"name": name, "limit": limit, "jobs": list(jobs), "events": list(events), "raises": raises}


AREAS = [
    area("the area"),
    area("no jobs", jobs=[]),
    area("nothing at all", jobs=[], events=[]),
    area("a limit of one", limit=1),
    area("a limit of zero", limit=0),
    area("a limit past the cap", limit=99, jobs=[job(f"j{i:02d}", minute=i) for i in range(30)]),
    area("the job list cannot be read", raises="jobs"),
    area("the active jobs cannot be read", raises="active"),
    area("the publication counts cannot be read", raises="readiness"),
    area("a count that is not a number", jobs=[JOBS[1], job("m9", minute=5, completed="abc")]),
    area("a count that is a list", jobs=[job("m9", minute=5, total="[1]")]),
    area("a count with a fraction", jobs=[job("m9", minute=5, completed=" 4 ", total=7.9)]),
    area("an event that is not an object", events=[EVENTS[0], "text event"]),
    area("an event with no job and a job with no id", jobs=[job("", minute=5)], events=[EVENTS[6], {"level": "WARN", "message": "x"}]),
    area("many issues", jobs=[job("m1", minute=5)], events=[{"ts": str(i), "level": "ERROR", "job_id": "m1", "message": f"e{i}"} for i in range(130)]),
    area("a checkpoint with an endless time left", jobs=[job("m1", minute=5, detail=json.dumps({"stages": ["metadata"], "channel_queue": [
        channel("x", "PROCESSING", {"metadata": phase("PROCESSING", 1, 4, eta_seconds="inf")})]}))]),
    area("secrets in the job fields", jobs=[job("m1", minute=5, current_item="token=abc", error="password=hunter2")]),
]

ERROR = {"jobs": sqlite3.OperationalError("database is locked"), "active": RuntimeError("active jobs stopped"),
         "readiness": sqlite3.OperationalError("no such table: resource_state " + "x" * 1100)}


def fixed_clock(module):
    return mock.patch.object(module, "time", types.SimpleNamespace(time=lambda: NOW, monotonic=lambda: 0.0))


def run_progress(name, detail):
    from telegram_archive.engines import metadata_channel_pipeline as mcp
    noted = []
    with fixed_clock(mcp), mock.patch.object(mcp, "_swallowed_note", lambda where, exc=None: noted.append(where)):
        answer = mcp.progress_snapshot(copy.deepcopy(detail))
    return {"kind": "progress", "name": name, "detail": json.dumps(detail), "now": NOW, "answer": json.dumps(answer), "noted": noted}


def run_area(spec):
    from telegram_archive.core import diagnostics, resource_registry
    from telegram_archive.core.database import Database
    from telegram_archive.engines import metadata_channel_pipeline as mcp

    tmp = tempfile.TemporaryDirectory()
    db = Database(Path(tmp.name) / "s.db")
    with db.lock:
        for j in spec["jobs"]:
            db.conn.execute(f"INSERT INTO jobs({','.join(j)},destructive) VALUES({','.join('?' for _ in j)},0)", list(j.values()))
        db.conn.commit()
    reads = {"jobs": {}, "active": {}}
    real_jobs, real_active = db.jobs, db.active_jobs
    raises = spec["raises"]

    def jobs(limit=50):
        if raises == "jobs":
            raise ERROR["jobs"]
        rows = real_jobs(limit)
        reads["jobs"][str(limit)] = rows
        return rows

    def active_jobs(job_type=None):
        if raises == "active":
            raise ERROR["active"]
        rows = real_active(job_type)
        reads["active"][str(job_type)] = rows
        return rows

    def readiness(_db, **kw):
        assert not kw
        if raises == "readiness":
            raise ERROR["readiness"]
        return copy.deepcopy(READINESS)
    db.jobs, db.active_jobs = jobs, active_jobs
    asked, noted = [], []

    def tail(limit=500):
        asked.append(limit)
        return copy.deepcopy(spec["events"])
    try:
        with fixed_clock(mcp), mock.patch.object(mcp, "_swallowed_note", lambda where, exc=None: noted.append(where)), \
                mock.patch.object(diagnostics, "structured_event_tail", tail), mock.patch.object(resource_registry, "media_readiness_stats", readiness):
            answer = diagnostics.metadata_assets_diagnostics(db, limit=spec["limit"])
    finally:
        db.close()
        tmp.cleanup()
    return {"kind": "area", "name": spec["name"], "limit": spec["limit"], "raises": raises,
            "raised": {k: f"{type(e).__name__}: {e}" for k, e in ERROR.items()}.get(raises), "readiness": json.dumps(READINESS), "now": NOW,
            "reads": json.dumps(reads), "events": json.dumps(spec["events"]), "tail_asked": asked, "noted": noted, "answer": json.dumps(answer)}


def build() -> str:
    names = list(PROGRESS) + [a["name"] for a in AREAS]
    assert len(names) == len(set(names)), "case names must be unique"
    cases = [run_progress(n, d) for n, d in PROGRESS.items()] + [run_area(a) for a in AREAS]
    return json.dumps({"cases": cases}, indent=1, sort_keys=True) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text() != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_metadata_area_vectors.py")
        print("up to date")
        return
    OUT.write_text(text)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
