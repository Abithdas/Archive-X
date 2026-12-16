"""Record what Python's job control routes answer, over stub collaborators.

    python tools/parity/gen_job_routes_vectors.py          # rewrite crates/ax-jobs/tests/job_routes_cases.json
    python tools/parity/gen_job_routes_vectors.py --check  # fail if the file is out of date

The real `register_job_routes` is mounted on a FastAPI app with a stub database, a stub job manager and a stub Media Manager runner, and
each case sends one request through FastAPI's test client. The stubs answer from the case's `world` and write down every call made to
them. Recorded per case: the status code, the JSON body and the calls, in order. `crates/ax-jobs/tests/job_routes.rs` sends the same
requests to `ax_jobs::job_routes` over a stub that answers from the same `world`.

Covered: `POST /api/jobs`, `/api/jobs/{id}/retry`, `pause`, `resume`, `recover`, `skip-current`, `cancel`, `GET /api/jobs/recovery`,
`/api/jobs/pipelines`, and `GET`/`POST /api/operations/resources` (its two-second cache is the server's, so every case starts cold).
"""
import copy
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-jobs" / "tests" / "job_routes_cases.json"


def job(jid, job_type, status="RUNNING", **extra):
    row = {"id": jid, "job_type": job_type, "status": status}
    row.update(extra)
    return row


BASE = {
    "jobs": {
        "m1": job("m1", "METADATA_SYNC"), "u1": job("u1", "UPLOAD_LOCAL", current_item="clip.mp4"), "u2": job("u2", "UPLOAD_LOCAL"),
        "f1": job("f1", "METADATA_SYNC", "FAILED"), "c1": job("c1", "THUMBNAIL_INDEXER", "CANCELLED"), "i1": job("i1", "TELEGRAM_TRANSFER", "INTERRUPTED"),
        "a1": job("a1", "ASSET_PREFETCH", "FAILED"), "p1": job("p1", "PREVIEW_PREFETCH", "INTERRUPTED"), "d1": job("d1", "METADATA_SYNC", "COMPLETED"),
        "r1": job("r1", "MEDIA_MANAGER", "RECOVERING"), "x1": job("x1", "BACKUP_RESTORE"), "q1": job("q1", "SUGGESTION_SCAN", "INTERRUPTED"),
        "mm": job("mm", "MEDIA_MANAGER"),
    },
    "active": [],
}


RES = {
    "snapshot": {"background_active": 1, "background_capacity": 3},
    "status": {"mode": "automatic", "mode_label": "Automatic", "manual_limits": {"upload": 2}, "playback_gate": True},
}
EXTRA = {"leases": [{"key": "transfer", "holder": "j1"}], "lanes": {"transfer": 2, "metadata": 1}, "governor": {"traffic_mode": "normal"},
         "processes": [{"pid": 41, "name": "ffmpeg"}]}


def case(name, method, path, body=None, **world):
    w = copy.deepcopy(BASE)
    w.update(copy.deepcopy(EXTRA))
    w.update(world)
    return {"name": name, "method": method, "path": path, "body": body, "world": w}


CASES = [
    # creating a job
    case("metadata match", "POST", "/api/jobs", {"job_type": "METADATA_SYNC", "source_channel": "-1001", "destination": "-1002", "detail": "x"}),
    case("unknown module", "POST", "/api/jobs", {"job_type": "THUMBNAIL_INDEXER"}),
    case("no module", "POST", "/api/jobs", {}),
    case("module already running", "POST", "/api/jobs", {"job_type": "METADATA_SYNC"}, active=["METADATA_SYNC"]),
    case("another module running", "POST", "/api/jobs", {"job_type": "METADATA_SYNC"}, active=["UPLOAD_LOCAL"]),
    case("sources and their fallbacks", "POST", "/api/jobs", {"job_type": "METADATA_SYNC", "source_channel": "", "source": None, "destination_channel": 0, "detail": None}),
    case("numbers and flags as text", "POST", "/api/jobs", {"job_type": "METADATA_SYNC", "source_channel": 1234, "destination_channel": True, "detail": 7.5}),
    case("a dictionary as text", "POST", "/api/jobs", {"job_type": "METADATA_SYNC", "source": {"a": [1, "b'c"]}, "detail": ["x", None, False]}),
    case("dependencies as text", "POST", "/api/jobs", {"job_type": "METADATA_SYNC", "depends_on": " a, ,b ,c,,"}),
    case("dependencies under the other name", "POST", "/api/jobs", {"job_type": "METADATA_SYNC", "dependencies": ["j1", "j2"], "priority": 5, "max_retries": 0, "deadline_at": "2027-01-01", "resource_requirements": {"cpu": 2}}),
    case("empty dependencies fall through", "POST", "/api/jobs", {"job_type": "METADATA_SYNC", "depends_on": "", "dependencies": "z", "max_retries": None, "resource_requirements": []}),
    case("dependencies of another kind", "POST", "/api/jobs", {"job_type": "METADATA_SYNC", "depends_on": 12}),
    case("local upload", "POST", "/api/jobs", {"job_type": "UPLOAD_LOCAL", "detail": json.dumps({"folder": "  /media/in  "})}),
    case("local upload without a folder", "POST", "/api/jobs", {"job_type": "UPLOAD_LOCAL", "detail": json.dumps({"folder": "   "})}),
    case("local upload with bad detail", "POST", "/api/jobs", {"job_type": "UPLOAD_LOCAL", "detail": "{not json"}),
    case("local upload with no detail", "POST", "/api/jobs", {"job_type": "UPLOAD_LOCAL"}),
    case("local upload with a folder that is not text", "POST", "/api/jobs", {"job_type": "UPLOAD_LOCAL", "detail": json.dumps({"folder": 42})}),
    case("local upload refused", "POST", "/api/jobs", {"job_type": "UPLOAD_LOCAL", "detail": json.dumps({"folder": "/media/in"})}, folder_error="That folder is inside the archive"),
    case("local upload with detail that is a list", "POST", "/api/jobs", {"job_type": "UPLOAD_LOCAL", "detail": "[1, 2]"}),
    case("a body that is a list", "POST", "/api/jobs", [1, 2]),
    # retry
    case("retry a failed job", "POST", "/api/jobs/f1/retry"),
    case("retry a cancelled job", "POST", "/api/jobs/c1/retry"),
    case("retry an interrupted job", "POST", "/api/jobs/i1/retry", recover={"return": {"ok": True, "status": "RECOVERING", "id": "i1"}}),
    case("retry an interrupted job that cannot recover", "POST", "/api/jobs/i1/retry", recover={"raise": "Job is not recoverable"}),
    case("retry maintenance", "POST", "/api/jobs/a1/retry"),
    case("retry interrupted maintenance", "POST", "/api/jobs/p1/retry", recover={"return": {"ok": True}}),
    case("retry a running job", "POST", "/api/jobs/m1/retry"),
    case("retry a completed job", "POST", "/api/jobs/d1/retry"),
    case("retry a missing job", "POST", "/api/jobs/zz/retry"),
    # pause and resume
    case("pause", "POST", "/api/jobs/m1/pause", pause={"return": "PAUSED"}),
    case("pause refused by the manager", "POST", "/api/jobs/m1/pause", pause={"raise": "Job is not running"}),
    case("pause a type without controls", "POST", "/api/jobs/x1/pause", pause={"return": "PAUSED"}),
    case("pause an interrupted job", "POST", "/api/jobs/i1/pause", pause={"return": "PAUSED"}),
    case("pause a recovering job", "POST", "/api/jobs/r1/pause", pause={"return": "PAUSED"}),
    case("pause a missing job", "POST", "/api/jobs/zz/pause", pause={"return": "PAUSED"}),
    case("resume", "POST", "/api/jobs/m1/resume", resume={"return": "RUNNING"}),
    case("resume an interrupted job", "POST", "/api/jobs/i1/resume", resume={"return": "QUEUED"}),
    case("resume refused", "POST", "/api/jobs/m1/resume", resume={"raise": "Job is not paused"}),
    case("resume a type without controls", "POST", "/api/jobs/x1/resume", resume={"return": "RUNNING"}),
    case("resume a missing job", "POST", "/api/jobs/zz/resume", resume={"return": "RUNNING"}),
    # recover, skip, cancel
    case("recover", "POST", "/api/jobs/q1/recover", recover={"return": {"ok": True, "status": "RECOVERING"}}),
    case("recover refused", "POST", "/api/jobs/q1/recover", recover={"raise": "Job is not interrupted"}),
    case("skip the current file", "POST", "/api/jobs/u1/skip-current"),
    case("skip with no current file", "POST", "/api/jobs/u2/skip-current"),
    case("skip on another job type", "POST", "/api/jobs/m1/skip-current"),
    case("skip on a missing job", "POST", "/api/jobs/zz/skip-current"),
    case("cancel", "POST", "/api/jobs/m1/cancel", cancel={"return": "CANCEL_REQUESTED", "sets": "CANCEL_REQUESTED"}),
    case("cancel that finished at once", "POST", "/api/jobs/m1/cancel", cancel={"return": "CANCEL_REQUESTED", "sets": "CANCELLED"}),
    case("cancel the row has not caught up with", "POST", "/api/jobs/m1/cancel", cancel={"return": "CANCEL_REQUESTED"}),
    case("cancel a job whose row is gone", "POST", "/api/jobs/m1/cancel", cancel={"return": "CANCELLED", "deletes": True}),
    case("cancel refused", "POST", "/api/jobs/d1/cancel", cancel={"raise": "Job already finished"}),
    case("cancel a missing job", "POST", "/api/jobs/zz/cancel", cancel={"raise": "Job not found"}),
    case("cancel the Media Manager's job", "POST", "/api/jobs/mm/cancel", cancel={"return": "CANCEL_REQUESTED", "sets": "CANCEL_REQUESTED"}, runner={"job_id": "mm", "running": True}),
    case("cancel when the Media Manager has stopped", "POST", "/api/jobs/mm/cancel", cancel={"return": "CANCEL_REQUESTED"}, runner={"job_id": "mm", "running": False}),
    case("cancel while the Media Manager runs another job", "POST", "/api/jobs/m1/cancel", cancel={"return": "CANCEL_REQUESTED"}, runner={"job_id": "mm", "running": True}),
    # resource controls
    case("resources", "GET", "/api/operations/resources", resources=RES),
    case("resources with no controller", "GET", "/api/operations/resources", lanes=None),
    case("resources while the Media Manager runs", "GET", "/api/operations/resources", resources=RES,
         runner={"job_id": "mm", "running": True, "mode": "sort", "operation": "Scanning", "live": "clip 3", "heartbeat": 987.66}),
    case("a heartbeat from the future", "GET", "/api/operations/resources", resources=RES,
         runner={"job_id": None, "running": 1, "mode": None, "operation": None, "live": 0, "heartbeat": 1003.0}),
    case("an old heartbeat", "GET", "/api/operations/resources", resources=RES,
         runner={"job_id": "mm", "running": False, "mode": "", "operation": 5, "live": ["x"], "heartbeat": 0.04}),
    case("resources when the runner cannot be read", "GET", "/api/operations/resources", resources=RES, runner={"broken": True}),
    case("set the mode", "POST", "/api/operations/resources", {"mode": "  Balanced "}, resources=RES),
    case("an unknown mode", "POST", "/api/operations/resources", {"mode": "turbo"}, resources=RES),
    case("a mode that is not text", "POST", "/api/operations/resources", {"mode": 5}, resources=RES),
    case("manual limits", "POST", "/api/operations/resources",
         {"mode": "manual", "limits": {"conversion": "3", "preview": 2.9, "thumbnail": True, "other": "x", "upload": " 4 "}, "playback_gate": False, "label": "night"},
         resources=RES),
    case("limits that are not an object", "POST", "/api/operations/resources", {"limits": [1, 2]}, resources=RES),
    case("a limit that is not a number", "POST", "/api/operations/resources", {"limits": {"conversion": "two"}}, resources=RES),
    case("a limit that is empty", "POST", "/api/operations/resources", {"limits": {"metadata": None}}, resources=RES),
    case("a limit that is a list", "POST", "/api/operations/resources", {"limits": {"upload": [3]}}, resources=RES),
    case("a limit with an underscore", "POST", "/api/operations/resources", {"limits": {"upload": "1_0"}}, resources=RES),
    case("a limit that is a decimal text", "POST", "/api/operations/resources", {"limits": {"upload": "2.5"}}, resources=RES),
    case("empty limits", "POST", "/api/operations/resources", {"limits": {}}, resources=RES),
    case("the controller refuses", "POST", "/api/operations/resources", {"limits": {"upload": 99}}, resources=dict(RES, configure_error="upload limit must be between 1 and 8")),
    case("pause background work", "POST", "/api/operations/resources", {"background_paused": True, "label": "Backing up"}, resources=RES),
    case("pause with no label", "POST", "/api/operations/resources", {"background_paused": 1}, resources=RES),
    case("pause with a number as label", "POST", "/api/operations/resources", {"background_paused": "yes", "label": 7}, resources=RES),
    case("resume background work", "POST", "/api/operations/resources", {"background_paused": False}, resources=RES),
    case("resume with an empty value", "POST", "/api/operations/resources", {"background_paused": ""}, resources=RES),
    case("a temporary override is not kept", "POST", "/api/operations/resources", {"mode": "background", "expires_seconds": 600},
         resources=dict(RES, status=dict(RES["status"], mode="background", mode_label="Background (10 min)", override_seconds_remaining=600))),
    case("an override that ran out is kept", "POST", "/api/operations/resources", {"mode": "playback"},
         resources=dict(RES, status=dict(RES["status"], mode="playback", mode_label="Playback", override_seconds_remaining=0))),
    case("nothing to change", "POST", "/api/operations/resources", {}, resources=RES),
    case("limits with signs and blanks", "POST", "/api/operations/resources", {"limits": {"conversion": "-3", "thumbnail": "+2", "preview": "\t5\n", "metadata": -1.5, "upload": False}}, resources=RES),
    case("a limit with a leading underscore", "POST", "/api/operations/resources", {"limits": {"upload": "_1"}}, resources=RES),
    case("a limit with a trailing underscore", "POST", "/api/operations/resources", {"limits": {"upload": "1_"}}, resources=RES),
    case("a limit with a double underscore", "POST", "/api/operations/resources", {"limits": {"upload": "1__0"}}, resources=RES),
    case("a limit that is only a sign", "POST", "/api/operations/resources", {"limits": {"upload": "-"}}, resources=RES),
    case("a limit that is an object", "POST", "/api/operations/resources", {"limits": {"preview": {"n": 1}}}, resources=RES),
    case("the first bad limit is the one reported", "POST", "/api/operations/resources", {"limits": {"upload": "u", "conversion": "c"}}, resources=RES),
    case("a limit text with a quote", "POST", "/api/operations/resources", {"limits": {"upload": "it's"}}, resources=RES),
    case("a mode that is true", "POST", "/api/operations/resources", {"mode": True}, resources=RES),
    case("a null mode is left alone", "POST", "/api/operations/resources", {"mode": None, "limits": None}, resources=RES),
    case("a status with no label", "POST", "/api/operations/resources", {},
         resources=dict(RES, status={"mode": "automatic", "manual_limits": {}, "playback_gate": True})),
    case("an override with no mode in the status", "POST", "/api/operations/resources", {},
         resources=dict(RES, status={"override_seconds_remaining": 5, "manual_limits": {}, "playback_gate": False, "mode_label": "Balanced"})),
    case("a status with no mode", "POST", "/api/operations/resources", {},
         resources=dict(RES, status={"manual_limits": {}, "playback_gate": False, "mode_label": "Balanced"})),
    case("a label that is not text", "POST", "/api/operations/resources", {},
         resources=dict(RES, status=dict(RES["status"], mode_label=None))),
    case("a payload that is not an object", "POST", "/api/operations/resources", ["mode"], resources=RES),
    case("resource controls with no controller", "POST", "/api/operations/resources", {"mode": "balanced"}),
    # reads
    case("recovery", "GET", "/api/jobs/recovery", recovery_snapshot={"interrupted": 2, "events": [{"id": "i1"}]}),
    case("pipelines", "GET", "/api/jobs/pipelines", pipeline_snapshot={"channels": [{"id": "-1001", "stage": "metadata"}]}),
]


def run_case(spec):
    from fastapi import APIRouter, FastAPI
    from fastapi.testclient import TestClient
    from telegram_archive.media_manager import runner as runner_module
    from telegram_archive.web.routes_jobs import register_job_routes

    world = copy.deepcopy(spec["world"])
    calls = []

    def note(*call):
        calls.append(json.loads(json.dumps(list(call), default=str)))

    class Db:
        def get_job(self, jid):
            row = world["jobs"].get(jid)
            return copy.deepcopy(row) if row is not None else None

        def create_job(self, job_type, source, destination, flag, **kw):
            note("create_job", job_type, source, destination, flag, kw)
            return "new-job"

        def update_job(self, jid, **fields):
            note("update_job", jid, fields)

        def resource_lease_snapshot(self):
            note("resource_lease_snapshot")
            return world["leases"]

        def set_setting(self, key, value):
            note("set_setting", key, value)

        def log(self, message, level="INFO"):
            note("log", message, level)

    class Resources:
        def configure(self, **kw):
            note("resources.configure", kw)
            if world["resources"].get("configure_error"):
                raise ValueError(world["resources"]["configure_error"])

        def pause_background(self, reason):
            note("resources.pause_background", reason)

        def resume_background(self):
            note("resources.resume_background")

        def status(self):
            note("resources.status")
            return copy.deepcopy(world["resources"]["status"])

        def snapshot(self):
            note("resources.snapshot")
            return copy.deepcopy(world["resources"]["snapshot"])

    class Governor:
        def status(self):
            note("governor.status")
            return world["governor"]

    class Recovery:
        def record(self, jid, event, **kw):
            note("recovery.record", jid, event, kw)

    def answer(key, *args):
        spec_ = world.get(key) or {}
        if "raise" in spec_:
            raise ValueError(spec_["raise"])
        return copy.deepcopy(spec_.get("return"))

    class Jobs:
        recovery = Recovery()

        def is_active(self, job_type):
            note("is_active", job_type)
            return job_type in world["active"]

        def submit(self, jid):
            note("submit", jid)

        def clear_maintenance_suppression(self, job_type, reason=""):
            note("clear_maintenance_suppression", job_type, reason)

        async def recover_job(self, jid):
            note("recover_job", jid)
            return answer("recover")

        def pause_job(self, jid):
            note("pause_job", jid)
            return answer("pause")

        def resume_job(self, jid):
            note("resume_job", jid)
            return answer("resume")

        def skip_current(self, jid):
            note("skip_current", jid)

        def cancel(self, jid):
            note("cancel", jid)
            out = answer("cancel")
            c = world.get("cancel") or {}
            if c.get("sets"):
                world["jobs"][jid]["status"] = c["sets"]
            if c.get("deletes"):
                world["jobs"].pop(jid, None)
            return out

        def recovery_snapshot(self):
            note("recovery_snapshot")
            return world.get("recovery_snapshot")

        def pipeline_snapshot(self):
            note("pipeline_snapshot")
            return world.get("pipeline_snapshot")

    if world.get("lanes") is not None:
        def execution_lane_capacities(self):
            note("execution_lane_capacities")
            return world["lanes"]
        Jobs.execution_lane_capacities = execution_lane_capacities

    class Runner:
        def __init__(self, r):
            import threading
            if not r.get("broken"):
                self.lock = threading.RLock()
            self.job_id = r.get("job_id", "")
            self.running = bool(r.get("running"))
            self.mode = r.get("mode")
            self.operation = r.get("operation", "")
            self.live = r.get("live", "")
            self.last_heartbeat = r.get("heartbeat", 1000.0)

        def stop(self):
            note("runner.stop")

    def validate(_db, folder):
        note("validate_local_upload_folder", folder)
        if world.get("folder_error"):
            raise ValueError(world["folder_error"])

    import types
    from telegram_archive.core import child_processes
    from telegram_archive.web import routes_jobs
    saved = (runner_module.RUNNER, child_processes.snapshot, routes_jobs.time)
    runner_module.RUNNER = Runner(world.get("runner") or {})
    child_processes.snapshot = lambda: copy.deepcopy(world["processes"])
    routes_jobs.time = types.SimpleNamespace(monotonic=lambda: 1000.0, time=lambda: 1_930_713_967.0)
    try:
        router = APIRouter()
        register_job_routes(router, db=Db(), governor=Governor(), jobs=Jobs(), telegram=None, require_auth=lambda request: None,
                            resources=Resources() if world.get("resources") else None,
                            metadata_channel_pipeline=None, transfer_lane_metrics=None, validate_local_upload_folder=validate)
        app = FastAPI()
        app.include_router(router)
        client = TestClient(app, raise_server_exceptions=False)
        # the text sent is kept as well: the case file sorts keys, and the order of the limits decides which bad one is reported
        sent = json.dumps(spec["body"]) if spec["body"] is not None else "{}"
        if spec["method"] == "GET":
            resp = client.get(spec["path"])
        else:
            resp = client.post(spec["path"], content=sent, headers={"content-type": "application/json"})
    finally:
        runner_module.RUNNER, child_processes.snapshot, routes_jobs.time = saved
    try:
        body = resp.json()
    except ValueError:
        body = resp.text
    out = dict(spec)
    out.update({"status": resp.status_code, "response": body, "calls": calls, "sent": sent})
    return out


def build():
    names = [c["name"] for c in CASES]
    assert len(names) == len(set(names)), "case names must be unique"
    return json.dumps({"cases": [run_case(c) for c in CASES]}, indent=1, sort_keys=True) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text() != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_job_routes_vectors.py")
        print("up to date")
        return
    OUT.write_text(text)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
