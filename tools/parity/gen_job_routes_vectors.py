"""Record what Python's job control routes answer, over stub collaborators.

    python tools/parity/gen_job_routes_vectors.py          # rewrite crates/ax-jobs/tests/job_routes_cases.json
    python tools/parity/gen_job_routes_vectors.py --check  # fail if the file is out of date

The real `register_job_routes` is mounted on a FastAPI app with a stub database, a stub job manager and a stub Media Manager runner, and
each case sends one request through FastAPI's test client. The stubs answer from the case's `world` and write down every call made to
them. Recorded per case: the status code, the JSON body and the calls, in order. `crates/ax-jobs/tests/job_routes.rs` sends the same
requests to `ax_jobs::job_routes` over a stub that answers from the same `world`.

Covered: `POST /api/jobs`, `/api/jobs/{id}/retry`, `pause`, `resume`, `recover`, `skip-current`, `cancel`, `GET /api/jobs/recovery`,
`/api/jobs/pipelines`, `POST /api/suggestions/scan`, `/api/metadata/sync`, the Media Manager's `/api/media-manager` routes, the Telegram Transfer Manager's `start`, state, `input`, `stop`, `scan-photos` and `lanes`, `POST /api/metadata-assets/preflight`, and `GET`/`POST /api/operations/resources` (its two-second cache is the server's, so every case starts cold).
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
         "processes": [{"pid": 41, "name": "ffmpeg"}],
         "catalog": {"channels": ["-1001", "-1002", "Kanal \u00fc"], "performers": [1, 2, 3], "studios": [1, 10, 11]}}
SCAN = "/api/suggestions/scan"
MM = "/api/media-manager"
TT = "/api/telegram-transfer"
LOCAL = {"source": "local", "folder": "/media/in", "destination_channel": "-1002"}
TG = {"source": "telegram", "source_channels": ["-1001"], "destination_channel": "-1002"}
SYNC = "/api/metadata/sync"
NO_SYNC = {k: v for k, v in BASE["jobs"].items() if v["job_type"] != "METADATA_SYNC"}
NO_MM = {k: v for k, v in BASE["jobs"].items() if v["job_type"] != "MEDIA_MANAGER"}
NO_SCAN = {k: v for k, v in BASE["jobs"].items() if v["job_type"] != "SUGGESTION_SCAN"}


SFW_C, NSFW_C, ODD_C = "-1009000000001", "-1009000000002", "-1009000000003"
LANE_CATALOG = {"channels": ["-1001", "-1002", SFW_C, NSFW_C, ODD_C], "performers": [], "studios": [],
                "titles": {"-1001": "Adult clips", SFW_C: "Films", NSFW_C: "", ODD_C: "Odd"},
                "ratings": {"-1001": "nsfw", "-1002": "NSFW", SFW_C: "sfw", NSFW_C: None, ODD_C: "mixed"}}


def lane(jid, job_type, status="RUNNING", **extra):
    row = {"id": jid, "job_type": job_type, "status": status, "source_channel": "", "destination_channel": "", "detail": None,
           "completed": 0, "total": 0, "progress": 0.0, "current_operation": None, "current_item": None, "created_at": "2026-01-0" + jid[-1]}
    row.update(extra)
    return row


LANES = {
    "t1": lane("t1", "TELEGRAM_TRANSFER", source_channel="-1001", destination_channel="-1002", completed=5, total=10, progress=None,
               detail=json.dumps({"source": "telegram", "workflow": "PROCESS", "stage": "Moving"}), current_item="clip.mp4"),
    "u3": lane("u3", "UPLOAD_LOCAL", "QUEUED", destination_channel=SFW_C, detail=json.dumps({"source": "local", "current_item": "a.mp4"})),
    "c4": lane("c4", "CONTENT_AUTOMATION", progress=33.25, current_operation="Checking"),
    "p5": lane("p5", "METADATA_CHANNEL_PIPELINE", completed=7, total=9, source_channel=SFW_C,
               detail=json.dumps({"progress": {"stages_total": 3, "stages_done": "1", "stage_progress": 41.66}})),
    "m6": lane("m6", "METADATA_ASSETS", completed="2", total="abc", progress="150", source_channel=NSFW_C, detail="[1, 2]"),
    "b7": lane("b7", "BACKUP_CREATE", source_channel=SFW_C),
    "x8": lane("x8", "MEDIA_MANAGER", "PAUSED", progress=-4, completed=3.9, total=True, source_channel=ODD_C, detail="not json"),
    "f9": lane("f9", "METADATA_CHANNEL_PIPELINE", "RECOVERING", completed=1, total=4, progress=0.05, destination_channel=SFW_C,
               detail=json.dumps({"progress": {"stages_total": "x", "stages_done": 2}, "source": 5})),
    "k1": lane("k1", "CONTENT_AUTOMATION", progress=True, detail=json.dumps({"channel": {"telegram_id": NSFW_C}})),
    "k2": lane("k2", "TELEGRAM_TRANSFER", "QUEUED", detail=json.dumps({"target_channel": {"channel_id": NSFW_C},
                                                                         "progress": {"stages_total": 2, "stages_done": 1, "stage_progress": 50}})),
    "k3": lane("k3", "METADATA_CHANNEL_PIPELINE", destination_channel=SFW_C,
               detail=json.dumps({"progress": {"stages_total": "4.0", "stages_done": "1e0", "stage_progress": "12.5"}})),
}
LOCAL_ROWS = [{"id": "local:7", "status": "RUNNING", "type": "LOCAL_SCAN", "progress": 10.0},
              {"id": "local:x", "status": "RUNNING", "type": "LOCAL_SCAN"},
              {"id": "scan-other", "status": "QUEUED", "type": "LOCAL_SCAN"},
              {"id": "local:8", "status": "running", "type": "LOCAL_SCAN"},
              {"id": "local:+5", "status": "RUNNING", "type": "LOCAL_SCAN"}]
TELEMETRY = {"t1": {"rate": 4}, "c4": {"rate": 1}}
NO_SYNC_LANES = {"b7": LANES["b7"]}


def queued_sync(*rows):
    jobs = dict(NO_SYNC)
    for jid, created, detail in rows:
        jobs[jid] = job(jid, "METADATA_SYNC", "QUEUED", created_at=created, detail=detail)
    return jobs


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
    # scan starters
    case("a scan with nothing chosen", "POST", SCAN, {}),
    case("a channel scan", "POST", SCAN, {"channel_ids": ["-1001"]}),
    case("a scan of two channels", "POST", SCAN, {"channel_ids": [" -1001 ", None, "", "-1002", "-1001", "Kanal \u00fc"], "limit": "300"}),
    case("a scan of a channel that is not there", "POST", SCAN, {"channel_ids": ["-1001", "-1009"]}),
    case("a scan of a channel given by number", "POST", SCAN, {"channel_ids": -1002}),
    case("a scan of the channel_id", "POST", SCAN, {"channel_id": 0, "source_channel": "-1002"}),
    case("null lists fall back to the single ids", "POST", SCAN,
         {"scopes": ["channel", "performer"], "channel_ids": None, "channel_id": "-1001", "performer_ids": None, "performer_id": "3"}),
    case("a scan of the source channel", "POST", SCAN, {"source_channel": "-1001", "unbounded": 1, "force_recheck": "yes"}),
    case("performer and site scopes", "POST", SCAN,
         {"scopes": ["Performer ", "SITE", "site", "bogus", None, 3], "performer_ids": "all", "site_ids": [10, "11", 0, -3, "x", 10.9, True]}),
    case("scopes that are not a list", "POST", SCAN, {"scopes": "performer", "channel_ids": ["-1001"]}),
    case("no known scope falls back to the mode", "POST", SCAN, {"scopes": ["bogus"], "mode": " Performer_Recheck", "performer_id": 2}),
    case("the old site recheck", "POST", SCAN, {"mode": "site_recheck", "site_id": "ALL "}),
    case("the old site mode", "POST", SCAN, {"mode": "site", "site_ids": [" 10 "]}),
    case("the old performer mode", "POST", SCAN, {"mode": "PERFORMER", "performer_ids": ["2", 2, 3.7, "3"]}),
    case("an unknown old mode", "POST", SCAN, {"mode": "whatever", "channel_ids": ["-1002"]}),
    case("a performer scan with no performer", "POST", SCAN, {"scopes": ["performer"], "performer_ids": []}),
    case("a performer that is not there", "POST", SCAN, {"scopes": ["performer"], "performer_ids": [2, 9]}),
    case("all performers when there are none", "POST", SCAN, {"scopes": ["performer"], "performer_ids": ["all", 2]},
         catalog={"channels": [], "performers": [], "studios": []}),
    case("a site scan with no site", "POST", SCAN, {"scopes": ["site"], "site_id": None}),
    case("a site that is not there", "POST", SCAN, {"scopes": ["site"], "site_ids": "12"}),
    case("every scope at once", "POST", SCAN,
         {"scopes": ["channel", "performer", "site"], "channel_ids": ["-1001", "-1002"], "performer_ids": [1], "site_ids": "all", "limit": 10}),
    case("a scan with a channel missing among other scopes", "POST", SCAN, {"scopes": ["performer", "channel"], "performer_ids": [1]}),
    case("a scan limit that is too large", "POST", SCAN, {"channel_ids": ["-1001"], "limit": 99999}),
    case("a scan limit that is not a number", "POST", SCAN, {"channel_ids": ["-1001"], "limit": "lots"}),
    case("a scan limit that is empty", "POST", SCAN, {"channel_ids": ["-1001"], "limit": None}),
    case("a scan limit that is a decimal", "POST", SCAN, {"channel_ids": ["-1001"], "limit": 260.8}),
    case("a scan limit that is true", "POST", SCAN, {"channel_ids": ["-1001"], "limit": True}),
    case("a scan while one runs", "POST", SCAN, {"channel_ids": ["-1001"]}, active=["SUGGESTION_SCAN"]),
    case("a scan said to run with no row", "POST", SCAN, {"channel_ids": ["-1001"]}, active=["SUGGESTION_SCAN"], jobs=NO_SCAN),
    case("a refused scan while one runs", "POST", SCAN, {"channel_ids": ["-1009"]}, active=["SUGGESTION_SCAN"]),
    case("a scan payload that is not an object", "POST", SCAN, ["channel"]),
    case("a metadata sync with no channel", "POST", SYNC, {}),
    case("a metadata sync", "POST", SYNC, {"source_channels": [" -1001", "", None, "-1001", -1002, "Kanal \u00fc"]}),
    case("a metadata sync of the source channel", "POST", SYNC, {"source_channels": "-1001", "source_channel": " -1002 ", "force": 1}),
    case("a metadata sync of the channel_id", "POST", SYNC, {"source_channel": "", "channel_id": 5, "limit": "1000", "unbounded": True}),
    case("a metadata sync with blank channels only", "POST", SYNC, {"source_channels": ["  ", None], "channel_id": "  "}),
    case("a metadata sync limit that is small", "POST", SYNC, {"source_channel": "-1001", "limit": 3}),
    case("a metadata sync limit that is not a number", "POST", SYNC, {"source_channel": "-1001", "limit": [5]}),
    case("a metadata sync with none running", "POST", SYNC, {"source_channel": "-1001"}, jobs=NO_SYNC),
    case("a metadata sync joins the waiting one", "POST", SYNC, {"source_channels": ["-1002", "-1003"], "limit": 400},
         jobs=queued_sync(("s2", "2026-01-02", json.dumps({"limit": 900, "unbounded": False, "force": False, "source_channels": ["-1009"]})),
                          ("s1", "2026-01-01", json.dumps({"limit": 100, "unbounded": False, "force": False, "source_channels": ["-1001", "-1002"]})))),
    case("a metadata sync joins an unbounded one", "POST", SYNC, {"source_channel": "-1001", "force": True},
         jobs=queued_sync(("s1", "2026-01-01", json.dumps({"limit": 0, "unbounded": True, "force": False, "source_channels": ["-1002"]})))),
    case("a metadata sync joins one with a broken detail", "POST", SYNC, {"source_channel": "-1001", "unbounded": True},
         jobs=queued_sync(("s1", "2026-01-01", "{not json"))),
    case("a metadata sync joins one whose limit is not a number", "POST", SYNC, {"source_channel": "-1001"},
         jobs=queued_sync(("s1", "2026-01-01", json.dumps({"limit": "many", "source_channels": []})))),
    case("a metadata sync payload that is not an object", "POST", SYNC, "sync"),
    # the Telegram Media Manager
    case("the Media Manager", "GET", MM, mm_snapshot={"running": True, "lines": [{"n": 4, "t": "Scanning"}], "seq": 4}),
    case("the Media Manager since a line", "GET", MM + "?since=3"),
    case("the Media Manager since a padded number", "GET", MM + "?since=%207%20"),
    case("the Media Manager since a negative number", "GET", MM + "?since=-2"),
    case("the Media Manager since nothing", "GET", MM + "?since="),
    case("the Media Manager since a word", "GET", MM + "?since=later"),
    case("the Media Manager since a decimal", "GET", MM + "?since=2.5"),
    case("the Media Manager's tools", "GET", MM + "/preflight"),
    case("start the Media Manager", "POST", MM + "/start", {"mode": "DUPLICATE"}),
    case("start the Media Manager with no workflow", "POST", MM + "/start", {}),
    case("start the Media Manager with a lower-case workflow", "POST", MM + "/start", {"mode": "transfer"}),
    case("start the Media Manager with a number", "POST", MM + "/start", {"mode": 3}),
    case("start the Media Manager while it runs", "POST", MM + "/start", {"mode": "TRANSFER"}, runner={"job_id": "mm", "running": True}),
    case("start the Media Manager while its job is active", "POST", MM + "/start", {"mode": "CLEANUP"}, active=["MEDIA_MANAGER"]),
    case("start the Media Manager with Telegram away", "POST", MM + "/start", {"mode": "TRANSFER"}, connected=False),
    case("start the Media Manager with a refused workflow first", "POST", MM + "/start", {"mode": ""}, connected=False, active=["MEDIA_MANAGER"]),
    case("start the Media Manager with a payload that is not an object", "POST", MM + "/start", "TRANSFER"),
    case("answer the Media Manager", "POST", MM + "/input", {"text": "2"}, answers=True),
    case("answer the Media Manager with a number", "POST", MM + "/input", {"text": 5}, answers=True),
    case("answer the Media Manager with nothing", "POST", MM + "/input", {"text": None}, answers=True),
    case("answer the Media Manager when it does not ask", "POST", MM + "/input", {"text": "y"}),
    case("stop the Media Manager", "POST", MM + "/stop", runner={"job_id": "mm", "running": True}, cancel={"return": "CANCEL_REQUESTED"}),
    case("stop the Media Manager with no job of its own", "POST", MM + "/stop", cancel={"return": "CANCEL_REQUESTED"}),
    case("stop the Media Manager when a cancel fails", "POST", MM + "/stop", runner={"job_id": "mm", "running": True}, cancel={"raise": "Job not found"}),
    case("stop the Media Manager when cancelling an active job fails", "POST", MM + "/stop", cancel={"raise": "Job not found"}),
    case("stop the Media Manager with nothing active", "POST", MM + "/stop", jobs=NO_MM, cancel={"return": "CANCEL_REQUESTED"}),
    # the Telegram Transfer Manager
    case("a local upload", "POST", TT + "/start", LOCAL),
    case("a local upload with every choice", "POST", TT + "/start",
         dict(LOCAL, folder="  /media/in  ", destination_channel=" -1002 ", media_type=" photos ", resolution_filter="1080p", max_duration_minutes="12,5",
              oversized_file_policy=" SPLIT ", orientation="vertical", include_subfolders=1, delete_local_after_delivery=None, source="  LOCAL ")),
    case("a local upload of videos under a time", "POST", TT + "/start", dict(LOCAL, max_duration_minutes=30, resolution_filter=" 720 ")),
    case("a local upload of the old split setting", "POST", TT + "/start", dict(LOCAL, split_upload=True)),
    case("a local upload that skips large files", "POST", TT + "/start", dict(LOCAL, oversized_file_policy="skip", split_upload=True, delete_local_after_delivery=0)),
    case("a local upload with a bad large-file choice", "POST", TT + "/start", dict(LOCAL, oversized_file_policy="shrink")),
    case("a large-file choice in another letter case", "POST", TT + "/start", dict(LOCAL, oversized_file_policy="ſkip")),
    case("a local upload with no folder", "POST", TT + "/start", dict(LOCAL, folder="  ")),
    case("a local upload with no destination", "POST", TT + "/start", dict(LOCAL, destination_channel=None)),
    case("a local upload from a refused folder", "POST", TT + "/start", LOCAL, folder_error="That folder is inside the archive"),
    case("a local upload with a bad orientation", "POST", TT + "/start", dict(LOCAL, orientation=" both")),
    case("a transfer with no source", "POST", TT + "/start", {}),
    case("a transfer from somewhere else", "POST", TT + "/start", {"source": "dropbox"}),
    case("a transfer of music", "POST", TT + "/start", dict(LOCAL, media_type="AUDIO")),
    case("a transfer of photos from Telegram", "POST", TT + "/start", dict(TG, media_type="photos")),
    case("a transfer at a resolution that is not offered", "POST", TT + "/start", dict(TG, resolution_filter="900p")),
    case("a transfer with a resolution of letters", "POST", TT + "/start", dict(TG, resolution_filter="hd")),
    case("a transfer with a duration that is not a number", "POST", TT + "/start", dict(TG, max_duration_minutes="soon")),
    case("a transfer with a negative duration", "POST", TT + "/start", dict(TG, max_duration_minutes=-5)),
    case("a transfer with a duration that is too long", "POST", TT + "/start", dict(TG, max_duration_minutes="1441")),
    case("a transfer with a duration of zero", "POST", TT + "/start", dict(TG, max_duration_minutes="0")),
    case("a transfer with a duration that is true", "POST", TT + "/start", dict(TG, max_duration_minutes=True)),
    case("a transfer with Telegram away", "POST", TT + "/start", TG, connected=False),
    case("a transfer with a bad source checked before Telegram", "POST", TT + "/start", dict(TG, source=""), connected=False),
    case("a Telegram transfer", "POST", TT + "/start", TG),
    case("a Telegram transfer with every choice", "POST", TT + "/start",
         dict(TG, source_channels=[" -1001 ", "", None, -1003, "-1001"], destination_channel="-1002", source_mode="file", destination_mode="video",
              orientation="horizontal", duplicate_check={"source": 0, "database": "yes"}, cleanup={"enabled": 1, "trash_channel": " -1009 "},
              snapshot_policy=" Generate ", mode=" 4 ", prepare_metadata="yes", delete_source=False, max_duration_minutes="7.5", resolution_filter="2160P")),
    case("a Telegram transfer of a known workflow", "POST", TT + "/start", dict(TG, mode="cleanup")),
    case("a Telegram transfer of an unknown workflow", "POST", TT + "/start", dict(TG, mode="shuffle", prepare_metadata=0)),
    case("a Telegram transfer with sources that are not a list", "POST", TT + "/start", dict(TG, source_channels="-1001")),
    case("a Telegram transfer with no destination", "POST", TT + "/start", dict(TG, destination_channel="")),
    case("a Telegram transfer into one of its sources", "POST", TT + "/start", dict(TG, destination_channel=" -1001")),
    case("a Telegram transfer with a bad format", "POST", TT + "/start", dict(TG, destination_mode="gif")),
    case("a Telegram transfer with a padded source format", "POST", TT + "/start", dict(TG, source_mode=" file")),
    case("a Telegram transfer with a spaced resolution", "POST", TT + "/start", dict(TG, resolution_filter=" 1080 p")),
    case("a Telegram transfer with a blank resolution", "POST", TT + "/start", dict(TG, resolution_filter="  ")),
    case("a Telegram transfer with a bad orientation", "POST", TT + "/start", dict(TG, orientation="square")),
    case("a Telegram transfer with cleanup and no trash", "POST", TT + "/start", dict(TG, cleanup={"enabled": True, "trash_channel": " "})),
    case("a Telegram transfer with options that are not objects", "POST", TT + "/start", dict(TG, cleanup=["enabled"], duplicate_check="none")),
    case("a Telegram transfer with a bad snapshot choice", "POST", TT + "/start", dict(TG, snapshot_policy="later")),
    case("a transfer payload that is not an object", "POST", TT + "/start", ["local"]),
    case("the transfer console", "GET", TT + "?since=2", mm_snapshot={"running": True, "lines": [{"n": 3, "t": "Moving clip.mp4"}]}, transfer_active=True),
    case("the transfer console in SFW", "GET", TT, mm_snapshot={"running": True, "lines": [{"n": 3, "t": "Moving clip.mp4"}]}, content_mode="sfw"),
    case("the transfer console since a word", "GET", TT + "?since=x"),
    case("answer the transfer console", "POST", TT + "/input", {"text": "y"}, answers=True),
    case("answer the transfer console when it does not ask", "POST", TT + "/input", {"text": 1}),
    case("stop the transfers", "POST", TT + "/stop", runner={"job_id": "mm", "running": True}, cancel={"return": "CANCEL_REQUESTED"}),
    case("stop the transfers with no runner job", "POST", TT + "/stop", cancel={"return": "CANCEL_REQUESTED"}),
    case("stop the transfers when a cancel fails", "POST", TT + "/stop", cancel={"raise": "Job not found"}),
    case("scan a photo folder", "POST", TT + "/scan-photos", {"folder": " /media/photos/ "}),
    case("scan a photo folder in the home folder", "POST", TT + "/scan-photos", {"folder": "~/photos"}),
    case("scan a photo folder that is not there", "POST", TT + "/scan-photos", {"folder": "~/missing//pics"}),
    case("scan a photo folder with no folder", "POST", TT + "/scan-photos", {"folder": None}),
    case("scan a refused photo folder", "POST", TT + "/scan-photos", {"folder": "/media/photos"}, folder_error="That folder is inside the archive"),
    case("scan a photo folder payload that is not an object", "POST", TT + "/scan-photos", "x"),
    # the transfer lanes
    case("the lanes in NSFW", "GET", TT + "/lanes", jobs=LANES, catalog=LANE_CATALOG, telemetry=TELEMETRY, resources=RES, local_rows=LOCAL_ROWS),
    case("the lanes in SFW", "GET", TT + "/lanes", jobs=LANES, catalog=LANE_CATALOG, telemetry=TELEMETRY, resources=RES, local_rows=LOCAL_ROWS,
         content_mode="sfw"),
    case("the lanes when the folder scanner fails", "GET", TT + "/lanes", jobs=LANES, catalog=LANE_CATALOG, local_broken=True, content_mode="sfw"),
    case("the lanes when the governor fails", "GET", TT + "/lanes", jobs=LANES, catalog=LANE_CATALOG, governor_broken=True),
    case("the lanes with nothing running", "GET", TT + "/lanes", jobs=NO_SYNC_LANES, local_rows=[{"id": "local:12", "status": "RUNNING"}]),
    case("the lanes with a stage progress that is not a number", "GET", TT + "/lanes",
         jobs={"k9": lane("k9", "METADATA_CHANNEL_PIPELINE", detail=json.dumps({"progress": {"stages_total": 2, "stage_progress": "half"}}))}),
    case("the lanes with only local folders in SFW", "GET", TT + "/lanes", jobs={}, local_rows=LOCAL_ROWS, content_mode="sfw"),
    # the Metadata & Assets preflight
    case("the metadata preflight", "POST", "/api/metadata-assets/preflight",
         {"channel_ids": [" -1001", "-1002", "", None, "-1001", 5], "stages": ["Metadata_Match", "performers", "performer_data", " SNAPSHOTS ", "bogus", None]}),
    case("the metadata preflight of one channel", "POST", "/api/metadata-assets/preflight", {"channel_id": "-1001", "stages": ["inventory", "related_entities"]}),
    case("the metadata preflight with a null list", "POST", "/api/metadata-assets/preflight", {"channel_ids": None, "channel_id": " -1002 ", "stages": ["snapshots"]}),
    case("the metadata preflight with no channel", "POST", "/api/metadata-assets/preflight", {"channel_ids": [], "stages": ["inventory"]}),
    case("the metadata preflight with no known stage", "POST", "/api/metadata-assets/preflight", {"channel_ids": ["-1001"], "stages": ["bogus"]}),
    case("the metadata preflight with no stages", "POST", "/api/metadata-assets/preflight", {"channel_ids": ["-1001"], "stages": None}),
    case("the metadata preflight with channels as text", "POST", "/api/metadata-assets/preflight", {"channel_ids": "-1001", "stages": ["metadata"]}),
    case("the metadata preflight with stages as text", "POST", "/api/metadata-assets/preflight", {"channel_ids": ["-1001"], "stages": "metadata"}),
    case("the metadata preflight with channels as an object", "POST", "/api/metadata-assets/preflight", {"channel_ids": {"-1001": 1}, "stages": ["metadata"]}),
    case("the metadata preflight with a channel number", "POST", "/api/metadata-assets/preflight", {"channel_ids": 5, "stages": ["metadata"]}),
    case("the metadata preflight with a zero", "POST", "/api/metadata-assets/preflight", {"channel_ids": 0, "stages": ["metadata"]}),
    case("the metadata preflight with stages that are true", "POST", "/api/metadata-assets/preflight", {"channel_ids": ["-1001"], "stages": True}),
    case("the metadata preflight payload that is not an object", "POST", "/api/metadata-assets/preflight", [1]),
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

    import sqlite3
    import threading

    conn = sqlite3.connect(":memory:", check_same_thread=False)
    conn.row_factory = sqlite3.Row
    conn.executescript("CREATE TABLE channels (id INTEGER PRIMARY KEY, telegram_id TEXT UNIQUE, title TEXT, content_rating TEXT);"
                       "CREATE TABLE performers (id INTEGER PRIMARY KEY); CREATE TABLE studios (id INTEGER PRIMARY KEY);")
    cat = world["catalog"]
    conn.executemany("INSERT INTO channels (telegram_id, title, content_rating) VALUES (?, ?, ?)",
                     [(c, cat.get("titles", {}).get(c), cat.get("ratings", {}).get(c)) for c in cat["channels"]])
    conn.executemany("INSERT INTO performers (id) VALUES (?)", [(i,) for i in world["catalog"]["performers"]])
    conn.executemany("INSERT INTO studios (id) VALUES (?)", [(i,) for i in world["catalog"]["studios"]])

    import contextlib

    class Db:
        lock = threading.RLock()

        def __init__(self):
            self.conn = conn

        @contextlib.contextmanager
        def reading(self):
            note("channel_ratings")
            yield conn

        def get_job_transfer_telemetry(self, ids):
            note("get_job_transfer_telemetry", ids)
            return {k: v for k, v in copy.deepcopy(world.get("telemetry", {})).items() if k in ids}

        def active_jobs(self, job_type=None):
            note("active_jobs", job_type)
            live = ("QUEUED", "RUNNING", "PAUSING", "PAUSED", "CANCEL_REQUESTED", "INTERRUPTED", "RECOVERING")
            rows = [r for r in world["jobs"].values() if r["status"] in live and (not job_type or r["job_type"] == job_type)]
            return copy.deepcopy(sorted(rows, key=lambda r: (r.get("created_at", ""), r["id"])))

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
        def snapshot(self):
            note("governor.snapshot")
            if world.get("governor_broken"):
                raise RuntimeError("governor stopped")
            return {"lanes": {"rpc": 1}}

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

        async def cancel_and_wait(self, jid):
            return self.cancel(jid)   # as `JobManager.cancel_and_wait` does while this process runs the jobs

        def recovery_snapshot(self):
            note("recovery_snapshot")
            return world.get("recovery_snapshot")

        def transfer_active(self):
            note("transfer_active")
            return bool(world.get("transfer_active"))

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
            self.prompt = r.get("prompt", "")

        def stop(self):
            note("runner.stop")

        def snapshot(self, since=0):
            note("runner.snapshot", since)
            return copy.deepcopy(world.get("mm_snapshot") or {"running": self.running, "lines": []})

        def answer(self, text):
            note("runner.answer", text)
            return bool(world.get("answers"))

    class Telegram:
        connected = bool(world.get("connected", True))

    import pathlib
    from telegram_archive.core import content_mode
    from telegram_archive.engines import local_scanner, photo_uploader

    class FakePath(pathlib.PurePosixPath):
        """The folders the recorder pretends exist; `~` is /home/ax."""
        def expanduser(self):
            text = str(self)
            return FakePath("/home/ax" + text[1:]) if text == "~" or text.startswith("~/") else self

        def is_dir(self):
            note("is_dir", str(self))
            return str(self) in world.get("folders", ["/media/photos", "/home/ax/photos"])

    def scan_photo_folder(folder):
        note("scan_photo_folder", str(folder))
        return {"folder": str(folder), "direct_files": 3, "recursive_files": 5}

    def metrics(job, telemetry):
        note("transfer_lane_metrics", job.get("id"), telemetry)
        return {"rate": telemetry.get("rate", 0)}

    class Pipeline:
        @staticmethod
        def dependency_plan(_db, channels, stages):
            note("dependency_plan", channels, stages)
            return {"ok": True, "channels": channels, "stages": stages, "missing": []}

    def lane_rows(_db):
        note("local_scanner.lane_rows")
        if world.get("local_broken"):
            raise RuntimeError("scanner stopped")
        return copy.deepcopy(world.get("local_rows", []))

    def validate(_db, folder):
        note("validate_local_upload_folder", folder)
        if world.get("folder_error"):
            raise ValueError(world["folder_error"])

    import types
    from telegram_archive.core import child_processes
    from telegram_archive.web import routes_jobs
    from telegram_archive.core import media_deps
    saved = (runner_module.RUNNER, child_processes.snapshot, routes_jobs.time, media_deps.preflight, pathlib.Path, content_mode.get_mode,
             photo_uploader.scan_photo_folder, local_scanner.lane_rows)
    local_scanner.lane_rows = lane_rows
    if spec["path"].endswith("/scan-photos"):
        pathlib.Path = FakePath   # only here: modules imported later build real paths at import
    content_mode.get_mode = lambda _db: world.get("content_mode", "nsfw")
    photo_uploader.scan_photo_folder = scan_photo_folder

    def preflight():
        note("media_deps.preflight")
        return {"ok": True, "ffmpeg": "7.1", "missing": []}
    media_deps.preflight = preflight
    runner_module.RUNNER = Runner(world.get("runner") or {})
    child_processes.snapshot = lambda: copy.deepcopy(world["processes"])
    routes_jobs.time = types.SimpleNamespace(monotonic=lambda: 1000.0, time=lambda: 1_930_713_967.0)
    try:
        router = APIRouter()
        register_job_routes(router, db=Db(), governor=Governor(), jobs=Jobs(), telegram=Telegram(), require_auth=lambda request: None,
                            resources=Resources() if world.get("resources") else None,
                            metadata_channel_pipeline=Pipeline(), transfer_lane_metrics=metrics, validate_local_upload_folder=validate)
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
        (runner_module.RUNNER, child_processes.snapshot, routes_jobs.time, media_deps.preflight, pathlib.Path, content_mode.get_mode,
         photo_uploader.scan_photo_folder, local_scanner.lane_rows) = saved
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
