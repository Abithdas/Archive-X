"""Record `GET /api/status` from the real `build_router` over a real temporary database, for `ax_jobs::status_routes`.

The router is built with stub collaborators (Telegram, the job manager, the governor, the page enricher) and the calls that read clocks or
process-wide state (structured events, change counters, the dashboard counts, the resource registry, content automation) patched to answer
what each case gives. The job rows are real: the database's own `job_dashboard_snapshot`, and the channel ratings `core/job_mode.py` reads.
Each case keeps what the collaborators answered (`seams`) and the status body, which `crates/ax-jobs/tests/status.rs` replays.

    python tools/parity/gen_status_vectors.py            # rewrite the cases
    python tools/parity/gen_status_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import copy
import json
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-jobs" / "tests" / "status_cases.json"

SFW_C, NSFW_C, ODD_C, UNRATED_C = "-1009000000001", "-1009000000002", "-1009000000003", "-1009000000004"
CHANNELS = [(SFW_C, "Films", "sfw"), (NSFW_C, "Adult", "nsfw"), (ODD_C, "Odd", "mixed")]


def job(jid, job_type, status="RUNNING", created="2026-01-01T00:00:0", **extra):
    row = {"id": jid, "job_type": job_type, "status": status, "source_channel": "", "destination_channel": "", "detail": "{}",
           "created_at": created + jid[-1], "updated_at": "2026-01-02T00:00:0" + jid[-1], "progress": 0.0, "completed": 0, "total": 0,
           "current_operation": "", "current_item": "", "error": ""}
    row.update(extra)
    return row


JOBS = [
    job("t1", "TELEGRAM_TRANSFER", source_channel=NSFW_C, destination_channel=SFW_C, current_item="Adult.Scene.mp4", current_operation="Moving",
        completed=3, total=10, progress=30.0, error="FloodWait on Adult"),
    job("s2", "METADATA_SYNC", "QUEUED", detail=json.dumps({"source_channels": [SFW_C]}), current_item="Film.mkv", total=4),
    job("p3", "METADATA_CHANNEL_PIPELINE", "PAUSED", source_channel=SFW_C, completed=7, total=9, progress=12.0,
        detail=json.dumps({"progress": {"stages_total": 3, "stages_done": 1, "stage_progress": 41.5}, "parent_job_id": "x9",
                           "automation_item": "item-7"})),
    job("b4", "BACKUP_CREATE", current_operation="Copying", current_item="archive.db", progress=None, completed=None, total=None),
    job("o5", "MEDIA_MANAGER", "CANCEL_REQUESTED", source_channel=ODD_C, current_item="Odd clip"),
    job("u6", "UPLOAD_LOCAL", "INTERRUPTED", destination_channel=UNRATED_C, detail="not json", total=2, completed=5),
    job("c7", "THUMBNAIL_INDEXER", "COMPLETED", error="", completed=5, total=5),
    job("f8", "METADATA_SYNC", "FAILED", error="Adult channel unreachable", source_channel=NSFW_C),
]

WATCHDOGS = {"overall": "DEGRADED", "jobs": [
    {"name": "t1", "state": "WARNING", "reason": "No heartbeat for 40 s", "heartbeat_age": 40.2, "progress_age": 12.0, "activity_age": 3.5,
     "recovery_generation": 1},
    {"name": "p3", "state": "HEALTHY", "reason": ""},
    {"name": "o5", "state": "STALLED", "reason": "No progress"},
    {"name": "gone", "state": "HEALTHY"},
]}
GOVERNOR = {"traffic_mode": "normal", "download_flood_wait_remaining": 12.5, "download_flood_wait_message": "Telegram asked to wait",
            "download_floodwaits_by_channel": {SFW_C: 4, NSFW_C: "x"}}
SCANS = [{"channel_id": SFW_C, "name": "Films", "floodwaits": 2}, {"channel_id": NSFW_C, "name": "Adult", "floodwaits": None},
         {"channel_id": "", "name": "?", "floodwaits": "many"}]
EVENTS = [{"ts": "2026-01-02T00:00:00", "event": "job.started", "component": "jobs", "message": "", "outcome": "ok", "severity": "INFO"},
          {"ts": "2026-01-02T00:00:01", "message": "Moved Adult.Scene.mp4", "event": "transfer.item"}]
AUTOMATION = {"enabled": True, "items": [{"title": "Adult release", "state": "DOWNLOADING"}], "counts": {"active": 1}}
BASE = {
    "mode": "nsfw", "jobs": JOBS, "watchdogs": WATCHDOGS, "governor": GOVERNOR, "scans": SCANS, "events": EVENTS, "automation": AUTOMATION,
    "connected": True, "status_text": "Connected as @archive", "performance": {"rpc_ms": 120}, "stats": {"videos": 12, "channels": 4},
    "paused": False, "versions": {"videos": 3, "settings": 1}, "registry": {"resources": 2}, "orchestration": {"lanes": 3},
    "leases": [{"key": "transfer", "holder": "t1"}], "lanes": {"transfer": 2}, "background": {"active_stage": "catalogue", "queued_stages": []},
    "enricher": {"queue": 3, "snapshot_pending": 2, "metadata_queue": 1}, "dependencies": {"s2": ["t1"]},
}


def case(name, **world):
    w = copy.deepcopy(BASE)
    w.update(world)
    return {"name": name, "world": w}


CASES = [
    case("NSFW mode"),
    case("SFW mode", mode="sfw"),
    case("a manager with no watchdogs, enricher or background lane", watchdogs=None, enricher=None, background=None, orchestration=None, lanes=None,
         performance=None),
    case("a governor with no wait", governor={"traffic_mode": "normal"}),
    case("a governor that cannot be read for the job list", governor="broken-for-jobs"),
    case("no active job", jobs=[j for j in JOBS if j["status"] in ("COMPLETED", "FAILED")]),
    case("a paused manager in SFW with nothing of its own", mode="sfw", paused=True, jobs=[j for j in JOBS if j["id"] in ("t1", "f8")]),
    case("watchdogs with no job list in SFW", mode="sfw", watchdogs={"overall": "OK"}),
    case("Telegram away", connected=False, status_text="Disconnected"),
    case("a job whose detail is a list", jobs=JOBS + [job("l9", "UPLOAD_LOCAL", detail="[1]")]),
    case("a job whose detail is a number in SFW", mode="sfw", jobs=[job("n9", "BACKUP_CREATE", detail="5")]),
    case("a stage progress that is not a number", jobs=[job("q9", "METADATA_CHANNEL_PIPELINE", detail=json.dumps({"progress": {"stages_total": "2", "stage_progress": "abc"}}))]),
    case("stage counts as text and floats", jobs=[
        job("q8", "METADATA_CHANNEL_PIPELINE", detail=json.dumps({"progress": {"stages_total": "4", "stages_done": 2.9, "stage_progress": "12.5"}}), total=0),
        job("q7", "METADATA_CHANNEL_PIPELINE", detail=json.dumps({"progress": {"stages_total": 0}}), progress=55.5, total=3, completed=None),
        job("q6", "METADATA_CHANNEL_PIPELINE", detail=json.dumps({"progress": "half"}), total=8, completed=0),
        job("q5", "MYSTERY_JOB", "PAUSING", detail=json.dumps({"automation_item": 7, "parent_job_id": 0}), admission_state="WAITING",
            worker_state="", failure_class="NETWORK", next_run_at="2026-02-01"),
        job("q4", "UPLOAD_LOCAL", "RECOVERING", total=6, completed=0), job("q3", "UPLOAD_LOCAL", total=2.5, completed=1)]),
    case("a governor with a wait that is not a number", governor={"download_flood_wait_remaining": "soon", "download_flood_wait_message": "x",
                                                                  "download_floodwaits_by_channel": {}}),
    case("a governor whose flood waits are a list", governor={"download_floodwaits_by_channel": [1]}),
    case("a governor whose flood waits are a list, and scans with no count", governor={"download_floodwaits_by_channel": [1]},
         scans=[{"channel_id": SFW_C, "floodwaits": "lots"}]),
    case("a governor whose flood waits are null", governor={"download_floodwaits_by_channel": None}),
    case("a governor that is a list", governor=[1, 2]),
    case("flood waits as text and floats", governor={"download_floodwaits_by_channel": {SFW_C: "7", NSFW_C: 2.8, "": True}},
         scans=[{"channel_id": SFW_C, "floodwaits": 3}, {"channel_id": NSFW_C, "floodwaits": "9"}, {"channel_id": None, "floodwaits": 0},
                {"channel_id": 0, "floodwaits": 1.5}]),
    case("a scan that is not an object", scans=["x"]),
    case("watchdog rows with one that is not an object", watchdogs={"overall": "OK", "jobs": [{"name": "t1", "state": "WARNING"}, "x"]}),
    case("watchdog rows with one that is not an object, in SFW", mode="sfw", watchdogs={"jobs": [{"name": "t1"}, "x"]}),
    case("watchdog rows as an object", watchdogs={"jobs": {"t1": {"state": "WARNING"}}}),
    case("watchdog rows with no names, repeated", watchdogs={"jobs": [{"state": "A"}, {"name": "t1", "state": "B"}, {"name": "t1", "state": "C", "reason": None}]}),
    case("watchdogs that are a list", watchdogs=[1]),
    case("a background lane that is not an object", background=[1]),
    case("events of every shape", events=[{"ts": None, "message": "", "event": "", "component": None}, {"message": 0, "event": "e", "extra": [1]},
                                          {"message": "m", "event": None, "ts": 5, "severity": "WARN", "created_at": "old", "module": "old"}]),
    case("an event that is not an object", events=["x"]),
    case("automation that is not an object in SFW", mode="sfw", automation=None),
    case("last jobs of every shape in SFW", mode="sfw", jobs=JOBS + [job("e9", "BACKUP_CREATE", "CANCELLED", error="Adult backup", created="2026-01-03T00:00:0")]),
    case("non-ASCII text", jobs=[job("a9", "UPLOAD_LOCAL", current_item="Café · 日本 \U0001F600", source_channel=NSFW_C)],
         stats={"ünïcode": "ü", "a": 1, "B": 2, "_": 3}),
    case("an SFW move between SFW channels in SFW", mode="sfw", jobs=[job("m9", "TELEGRAM_TRANSFER", source_channel=SFW_C, destination_channel=SFW_C,
                                                                          current_item="Film.mkv", error="slow")]),
    case("watchdog rows with one that is not an object, and no job of the other mode", jobs=[j for j in JOBS if j["id"] in ("b4", "c7")],
         watchdogs={"jobs": [{"name": "b4", "state": "WARNING"}, "x"]}),
    case("only a cancel asked for", jobs=[job("k9", "BACKUP_CREATE", "QUEUED"), job("k8", "BACKUP_CREATE", "CANCEL_REQUESTED")]),
    case("a governor that cannot be read", governor="broken"),
    case("flood waits that are empty, and a count as text", governor={"download_floodwaits_by_channel": {SFW_C: None, NSFW_C: ""}},
         scans=[{"channel_id": SFW_C, "floodwaits": "3"}, {"channel_id": NSFW_C, "floodwaits": 2}]),
    case("a wait already over", governor={"download_flood_wait_remaining": -5, "download_flood_wait_message": "x"}),
]


def run_case(spec):
    from fastapi import FastAPI
    from fastapi.testclient import TestClient

    from telegram_archive import config
    from telegram_archive.core import change_tracking, content_mode, diagnostics, resource_registry, telegram_registry
    from telegram_archive.core.database import Database
    from telegram_archive.operations import automation
    from telegram_archive.web import routes

    world = spec["world"]
    seams = []

    def seam(name, value):
        seams.append([name, json.loads(json.dumps(value, default=str))])
        return value

    tmp = tempfile.TemporaryDirectory()
    db = Database(Path(tmp.name) / "s.db")
    with db.lock:
        for cid, title, rating in CHANNELS:
            db.conn.execute("INSERT INTO channels(telegram_id,title,role,in_library,content_rating,holds,updated_at) VALUES(?,?,'source',1,?,'video','2026-01-01')",
                            (cid, title, rating))
        for j in world["jobs"]:
            cols = ",".join(j)
            db.conn.execute(f"INSERT INTO jobs({cols},destructive) VALUES({','.join('?' for _ in j)},0)", list(j.values()))
        db.conn.commit()
    content_mode.set_mode(db, world["mode"])

    real_snapshot = db.job_dashboard_snapshot
    db.job_dashboard_snapshot = lambda: seam("job_dashboard_snapshot", real_snapshot())
    db.dashboard_stats = lambda: seam("dashboard_stats", copy.deepcopy(world["stats"]))
    db.resource_lease_snapshot = lambda: seam("resource_lease_snapshot", copy.deepcopy(world["leases"]))
    db.job_dependencies = lambda jid: seam("job_dependencies", copy.deepcopy(world["dependencies"].get(jid, [])))

    class Telegram:
        connected = world["connected"]
        status_text = world["status_text"]
    if world["performance"] is not None:
        Telegram.performance_status = lambda self: seam("telegram_performance", copy.deepcopy(world["performance"]))

    class Governor:
        def status(self):
            if world["governor"] == "broken":
                raise RuntimeError("governor stopped")
            if world["governor"] == "broken-for-jobs":
                # the status itself reads it once and must get an answer; the job list's read fails
                calls = getattr(self, "calls", 0)
                self.calls = calls + 1
                if calls:
                    raise RuntimeError("governor stopped")
                return seam("governor_status", {"traffic_mode": "normal"})
            return seam("governor_status", copy.deepcopy(world["governor"]))

    class Watchdogs:
        def snapshot(self):
            return seam("watchdogs", copy.deepcopy(world["watchdogs"]))

    class Background:
        def status(self):
            return seam("background_priority", copy.deepcopy(world["background"]))

    class Jobs:
        paused = world["paused"]
    if world["watchdogs"] is not None:
        Jobs.watchdogs = Watchdogs()
    if world["orchestration"] is not None:
        Jobs.orchestration_snapshot = lambda self: seam("orchestration", copy.deepcopy(world["orchestration"]))
    if world["lanes"] is not None:
        Jobs.execution_lane_capacities = lambda self: seam("execution_lanes", copy.deepcopy(world["lanes"]))
    if world["background"] is not None:
        Jobs.background_priority = Background()

    enricher = None
    if world["enricher"] is not None:
        e = world["enricher"]

        class Enricher:
            queue = [0] * e["queue"]
            metadata_queue = [0] * e["metadata_queue"]

            def snapshot_pending(self):
                return e["snapshot_pending"]
        enricher = Enricher()

    saved = (diagnostics.recent_structured_events, change_tracking.versions, change_tracking.ensure, automation.list_status,
             resource_registry.registry_stats, telegram_registry.recent_channel_scan_diagnostics, config.APP_VERSION)
    diagnostics.recent_structured_events = lambda limit=100: seam("recent_structured_events", copy.deepcopy(world["events"]))
    change_tracking.versions = lambda _db: seam("data_versions", copy.deepcopy(world["versions"]))
    change_tracking.ensure = lambda _db: None
    def list_status(_db, limit=30, active_jobs=None):
        found = copy.deepcopy(world["automation"])
        if isinstance(found, dict):
            found["active_ids"] = [j["id"] for j in active_jobs or []]
        return seam("content_automation", found)
    automation.list_status = list_status
    resource_registry.registry_stats = lambda _db: seam("resource_registry", copy.deepcopy(world["registry"]))
    telegram_registry.recent_channel_scan_diagnostics = lambda _db, limit=12: seam("channel_scans", copy.deepcopy(world["scans"]))
    config.APP_VERSION = "30.0.0"
    try:
        router = routes.build_router(db=db, governor=Governor(), telegram=Telegram(), jobs=Jobs(), sessions={"tok": {"user": "admin"}},
                                     login_limiter=None, page_enricher=enricher)
        app = FastAPI()
        app.include_router(router)
        client = TestClient(app, raise_server_exceptions=False, base_url="https://testserver")
        client.cookies.set(config.SESSION_COOKIE, "tok")
        resp = client.get("/api/status")
    finally:
        (diagnostics.recent_structured_events, change_tracking.versions, change_tracking.ensure, automation.list_status,
         resource_registry.registry_stats, telegram_registry.recent_channel_scan_diagnostics, config.APP_VERSION) = saved
        db.close()
        tmp.cleanup()
    try:
        body = resp.json()
    except ValueError:
        body = None
    return {"name": spec["name"], "mode": world["mode"], "catalog": [list(c) for c in CHANNELS], "paused": world["paused"], "world_enricher": world["enricher"],
            "connected": world["connected"], "status_text": world["status_text"], "telethon_available": routes.TELETHON_AVAILABLE, "seams": seams, "status": resp.status_code, "response": body,
            "text": resp.text}


def build() -> str:
    return json.dumps({"cases": [run_case(c) for c in CASES]}, indent=1, sort_keys=True) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text() != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_status_vectors.py")
        print("up to date")
        return
    OUT.write_text(text)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
