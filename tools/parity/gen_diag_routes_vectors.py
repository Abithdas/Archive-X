"""Record the `/api/diagnostics/*` routes of `web/routes_system.py`, and `/api/watchdogs`, for `ax_jobs::diag_routes`.

The router is the real `build_router` over a real temporary database (the job rows and the channel ratings the mode split reads are
real). What the routes read from the ledger, the event stream, the browser telemetry, the ignored errors, the playback engine and the
log files is patched to answer what each case gives; each patched reader adds a marker of what it was asked (its limit), so the Rust
side shows it asks the same. What the routes change (an event recorded, the browser telemetry merged, the metrics reset) is kept as
calls, in order. `crates/ax-jobs/tests/diag_routes.rs` replays each case.

    python tools/parity/gen_diag_routes_vectors.py            # rewrite the cases
    python tools/parity/gen_diag_routes_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import copy
import json
import re
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-jobs" / "tests" / "diag_routes_cases.json"

SFW_C, NSFW_C = "-1009000000001", "-1009000000002"
CHANNELS = [(SFW_C, "Films", "sfw"), (NSFW_C, "Adult", "nsfw")]
LOG_PATH = "/archive-x-logs/playback.log"
NOW = "2026-03-04T05:06:07.123456+00:00"


def job(jid, job_type, status="RUNNING", **extra):
    row = {"id": jid, "job_type": job_type, "status": status, "source_channel": "", "destination_channel": "", "detail": "{}",
           "created_at": "2026-01-01T00:00:0" + jid[-1], "updated_at": "2026-01-02T00:00:0" + jid[-1], "progress": 0.0, "completed": 0,
           "total": 0, "current_operation": "", "current_item": "", "error": ""}
    row.update(extra)
    return row


JOBS = [
    job("t1", "TELEGRAM_TRANSFER", source_channel=NSFW_C, destination_channel=SFW_C, current_item="Adult.Scene.mp4", current_operation="Moving",
        completed=3, total=10, error="FloodWait on Adult"),
    job("m2", "METADATA_CHANNEL_PIPELINE", source_channel=SFW_C, current_item="Film.mkv", current_operation="Matching", total=4),
    job("b3", "BACKUP_CREATE", "QUEUED", current_operation="Copying"),
    job("c4", "CONTENT_AUTOMATION", "FAILED", error="Adult release failed", source_channel=NSFW_C),
    job("s5", "TELEGRAM_TRANSFER", "COMPLETED", source_channel=SFW_C, destination_channel=SFW_C, current_item="Film.mkv"),
]

WATCHDOGS = {"overall": "DEGRADED", "jobs": [
    {"name": "t1", "state": "WARNING", "reason": "No heartbeat", "metadata": {"active_child_operations": ["Uploading Adult.mp4"], "n": 1}},
    {"name": "m2", "state": "HEALTHY", "reason": "", "metadata": {"active_child_operations": ["Matching Film.mkv"]}},
    {"name": "b3", "state": "HEALTHY", "metadata": "not an object"},
    "not a row",
    {"name": "gone", "state": "STALLED"},
]}

OBS = {
    "schema": 1, "recent": [{"event": "job.started", "message": "Moved Adult.Scene.mp4"}],
    "recent_errors": [{"event": "job.failed", "message": "Adult release failed"}],
    "error_fingerprints": {"abc": {"count": 2, "message": "Adult"}},
    "incident_analysis": {"first_failure": {"message": "Adult"}, "incidents": [{"x": 1}], "count": 1},
    "diagnostic_health": {"dropped": 0, "ok": True}, "counts": {"ERROR": 1},
}
IGNORED = [{"where": "a.b", "type": "OSError", "message": "C:/Adult/file.mp4", "count": 3, "last": 5.0},
           {"where": "c.d", "type": "ValueError", "count": 1, "last": 2.0},
           "not a row"]


def area_rows(kind):
    return {
        "metadata_assets": {"job_type": "METADATA_CHANNEL_PIPELINE",
                            "active": [{"job_id": "m2", "status": "RUNNING", "current_item": "Film.mkv", "error": "", "progress": {"p": 1}}],
                            "recent": [{"job_id": "t1", "status": "RUNNING", "current_item": "Adult.mp4", "error": "x"},
                                       {"job_id": "zz", "status": "FAILED", "error": "a job no longer saved"}],
                            "issues": [{"job_id": "m2", "source": "job", "message": "Film.mkv failed"},
                                       {"job_id": "m2", "source": "structured_event", "message": "an event"},
                                       {"job_id": "", "source": "job", "message": "no job"},
                                       "not a row"],
                            "publication": {"ready": 3}},
        "telegram_transfer": {"job_type": "TELEGRAM_TRANSFER", "active": [{"job_id": "t1", "source_channels": [NSFW_C], "destination_channel": SFW_C}],
                              "recent": [{"job_id": "s5", "source_channels": [SFW_C], "destination_channel": SFW_C, "message": "done", "error": ""}],
                              "issues": [], "verified_transfers": 4, "collection_error": "OperationalError: locked"},
        "content_automation": {"job_type": "CONTENT_AUTOMATION", "active": [], "recent": [{"job_id": "c4", "error": "Adult release failed"}],
                               "children": [{"job_id": "b3", "parent_job_id": "c4", "current_operation": "Copying"}],
                               "issues": [{"job_id": "c4", "source": "job", "message": "Adult"}], "counts": {"DONE": 1}},
    }[kind]


EVENTS = [
    {"event": "playback.start", "level": "INFO", "message": "Adult.mp4"},
    {"event": "job.started", "level": "WARN", "message": "x"},
    {"event": "playback.stall", "level": "warn", "message": "stall"},
    {"event": None, "level": None, "message": "nothing"},
    {"level": "ERROR", "message": "no name"},
    {"event": "playbackish", "level": "INFO", "message": "not a playback event"},
]

ENGINE = {"running": True, "current_video": {"title": "Adult Scene", "id": 5}, "transfer_connections": 2, "queued": 1, "speed": 1.5,
          "playback_qos": {"state": "PLAYING"}, "not_kept": "x", "metrics": {"a": 1}, "range_policy": None}

BASE = {
    "mode": "nsfw", "jobs": JOBS, "watchdogs": WATCHDOGS, "governor": {"traffic_mode": "normal"}, "obs": OBS, "ignored": IGNORED,
    "health": {"dropped_events": 0}, "performance": {"rpc_ms": 120}, "engine": ENGINE, "browser": {"sessions": {"s1": {}}, "events_received": 3},
    "events": EVENTS, "tail": ["line one", "line two"], "metrics": {"started_at": "t0", "routes": {"GET /x": {"n": 1}}, "ünï": "ü"},
    "reset": {"ok": True, "started_at": "t1"}, "ingest_raises": False, "since_last": None, "deps": {},
}


def case(name, method, path, body=None, raw=None, **world):
    w = copy.deepcopy(BASE)
    w.update(world)
    given = w.pop("areas", None) or {}
    w["areas"] = {k: given.get(k, area_rows(k)) for k in ("metadata_assets", "telegram_transfer", "content_automation")}
    return {"name": name, "method": method, "path": path, "body": body, "raw": raw, "world": w}


G, P = "GET", "POST"
INCIDENT = {"reason": "stalled for a long time, more than forty characters here", "channel_id": SFW_C, "message_id": 7,
            "session_id": "browser-1", "media": {"current_time": 12.5, "duration": 60, "ready_state": 2, "network_state": 1, "paused": False,
                                                 "seeking": True, "buffered": [[0, 1]] * 14, "seekable": [[0, 60]], "error": None}}
CLIENT = {"session_id": "sess-1", "events": [{"type": "browser.longtask", "level": "INFO"}], "snapshot": {"session_id": "inner", "url": "/x"},
          "resources": [{"name": "a.js"}]}

CASES = [
    case("watchdogs in NSFW", G, "/api/watchdogs"),
    case("watchdogs in SFW", G, "/api/watchdogs", mode="sfw"),
    case("watchdogs with no watchdogs", G, "/api/watchdogs", watchdogs=None),
    case("watchdogs that are a list", G, "/api/watchdogs", watchdogs=[1, 2]),
    case("watchdogs with no job list", G, "/api/watchdogs", mode="sfw", watchdogs={"overall": "OK"}),
    case("ignored errors in NSFW", G, "/api/diagnostics/ignored-errors"),
    case("ignored errors in SFW", G, "/api/diagnostics/ignored-errors", mode="sfw", ignored=IGNORED[:2]),
    case("ignored errors with a row that is not an object, in SFW", G, "/api/diagnostics/ignored-errors", mode="sfw"),
    case("summary in NSFW", G, "/api/diagnostics/summary"),
    case("summary in SFW", G, "/api/diagnostics/summary", mode="sfw"),
    case("summary with no watchdogs or Telegram performance", G, "/api/diagnostics/summary", watchdogs=None, performance=None),
    case("summary in SFW with no watchdogs", G, "/api/diagnostics/summary", mode="sfw", watchdogs=None, performance=None),
    case("summary in SFW with incidents that are not an object", G, "/api/diagnostics/summary", mode="sfw",
         obs={"recent": [1], "incident_analysis": [1], "ignored_errors": "replaced"}),
    case("summary in SFW with empty areas", G, "/api/diagnostics/summary", mode="sfw", areas={
        "metadata_assets": {"active": None, "recent": "text"}, "telegram_transfer": [], "content_automation": {"children": [{"job_id": None}]}}),
    case("summary in SFW with a list where rows go", G, "/api/diagnostics/summary", mode="sfw", areas={"metadata_assets": {"issues": {"k": 1}}}),
    case("summary in SFW with a number where rows go", G, "/api/diagnostics/summary", mode="sfw", areas={"metadata_assets": {"issues": 5}}),
    case("summary in SFW with no ignored errors", G, "/api/diagnostics/summary", mode="sfw", ignored=[]),
    case("summary with a governor that cannot be read", G, "/api/diagnostics/summary", governor="broken"),
    case("summary in SFW with only SFW jobs", G, "/api/diagnostics/summary", mode="sfw", jobs=[j for j in JOBS if j["id"] in ("m2", "b3", "s5")]),
    case("playback in NSFW", G, "/api/diagnostics/playback"),
    case("playback in SFW", G, "/api/diagnostics/playback", mode="sfw"),
    case("playback with no engine", G, "/api/diagnostics/playback", engine=None),
    case("playback with an engine whose video is not an object, in SFW", G, "/api/diagnostics/playback", mode="sfw",
         engine={"running": False, "current_video": "x"}),
    case("playback with no diagnostic health", G, "/api/diagnostics/playback", obs={"recent": []}),
    case("playback with an empty diagnostic health", G, "/api/diagnostics/playback", obs={"diagnostic_health": {}}),
    case("playback with a null diagnostic health", G, "/api/diagnostics/playback", obs={"diagnostic_health": None}),
    case("playback with an event that is not an object", G, "/api/diagnostics/playback", events=["x"]),
    case("playback with many playback events", G, "/api/diagnostics/playback",
         events=[{"event": f"playback.e{i}", "n": i} for i in range(50)] + [{"event": 5}]),
    case("a playback incident", P, "/api/diagnostics/playback-incident", INCIDENT),
    case("a playback incident in SFW", P, "/api/diagnostics/playback-incident", INCIDENT, mode="sfw"),
    case("a playback incident with no engine", P, "/api/diagnostics/playback-incident", {"reason": ""}, engine=None),
    case("a playback incident whose body is not JSON", P, "/api/diagnostics/playback-incident", raw="not json"),
    case("a playback incident whose body is a list", P, "/api/diagnostics/playback-incident", [1, 2]),
    case("a playback incident with odd values", P, "/api/diagnostics/playback-incident",
         {"reason": 12, "session_id": ["a", "b"], "media": {"buffered": "x", "seekable": None, "current_time": "soon"}}),
    case("a playback incident whose media is a list", P, "/api/diagnostics/playback-incident", {"reason": True, "media": [1], "session_id": 0}),
    case("a playback incident with text past the limits", P, "/api/diagnostics/playback-incident",
         {"reason": "é" * 50, "session_id": "日本" * 50, "channel_id": {"a": 1}}),
    case("a playback incident with many playback events", P, "/api/diagnostics/playback-incident", {},
         events=[{"event": f"playback.e{i}"} for i in range(40)]),
    case("metrics", G, "/api/diagnostics/metrics"),
    case("metrics reset", P, "/api/diagnostics/metrics/reset"),
    case("metrics export", G, "/api/diagnostics/metrics/export"),
    case("metrics export with nested keys", G, "/api/diagnostics/metrics/export",
         metrics={"b": {"z": 1, "a": [{"y": 2, "x": "日本"}]}, "a": None, "A": 1.5, "_": "\u2028"}),
    case("logs", G, "/api/diagnostics/logs"),
    case("logs in SFW", G, "/api/diagnostics/logs", mode="sfw"),
    case("logs with a limit and a level", G, "/api/diagnostics/logs?limit=3&level=%20warn%20"),
    case("logs with a limit of zero", G, "/api/diagnostics/logs?limit=0"),
    case("logs with a negative limit", G, "/api/diagnostics/logs?limit=-5"),
    case("logs with a large limit", G, "/api/diagnostics/logs?limit=9000"),
    case("logs at an error level", G, "/api/diagnostics/logs?level=ERROR"),
    case("logs at a level no event has", G, "/api/diagnostics/logs?level=debug"),
    case("logs at a level made of space", G, "/api/diagnostics/logs?level=%1C%20"),
    case("logs whose events have levels of every shape", G, "/api/diagnostics/logs?level=1",
         events=[{"level": 1}, {"level": "1"}, {"level": 0}, {"level": True}, {"event": "x"}]),
    case("logs at a level with an event that is not an object", G, "/api/diagnostics/logs?level=INFO", events=[{"level": "INFO"}, "x"]),
    case("logs with an event that is not an object", G, "/api/diagnostics/logs", events=["x"]),
    case("a browser report", P, "/api/diagnostics/client", CLIENT),
    case("a browser report with events of every type and no level", P, "/api/diagnostics/client", {"events": [
        {"type": "resource.load_error"}, {"type": "js.exception"}, {"type": "api.network_error", "level": ""}, {"type": "api.error"},
        {"type": "js.unhandled_rejection"}, {"type": "x" * 90, "message": "m" * 1100, "url": 5, "data": [1], "level": "success"},
        {"level": "debug"}, {"level": "fatal"}]}, since_last=4.0),
    case("a browser report soon after the last one", P, "/api/diagnostics/client", CLIENT, since_last=4.0),
    case("a browser report a while after the last one", P, "/api/diagnostics/client", CLIENT, since_last=20.0),
    case("a browser report with a warning soon after the last one", P, "/api/diagnostics/client",
         dict(CLIENT, events=[{"level": "info"}, "x", {"level": "warn"}]), since_last=4.0),
    case("a browser report with an error past the first 40 events", P, "/api/diagnostics/client",
         dict(CLIENT, events=[{"level": "INFO"}] * 40 + [{"level": "ERROR"}]), since_last=4.0),
    case("a browser report whose body is not JSON", P, "/api/diagnostics/client", raw="{"),
    case("a browser report whose body is a list", P, "/api/diagnostics/client", [1]),
    case("a browser report with no events", P, "/api/diagnostics/client", {"snapshot": {}}),
    case("a browser report whose events are an object", P, "/api/diagnostics/client", {"events": {}}),
    case("a browser report with the session in the snapshot", P, "/api/diagnostics/client",
         {"events": [], "snapshot": {"session_id": "inner-only"}, "resources": "x"}),
    case("a browser report with no session", P, "/api/diagnostics/client", {"events": [], "snapshot": [1], "session_id": ""}),
    case("a browser report with a numeric session", P, "/api/diagnostics/client", {"events": [], "session_id": 42, "snapshot": {"session_id": 7}}),
    case("a browser report with a long session", P, "/api/diagnostics/client", {"events": [], "session_id": "ü" * 100}),
    case("a browser report the telemetry cannot take", P, "/api/diagnostics/client", CLIENT, ingest_raises=True),
    case("a browser report with a level that is not text", P, "/api/diagnostics/client", {"events": [{"level": ["warn"]}, {"level": None}]},
         since_last=4.0),
]


def run_case(spec):
    from fastapi import FastAPI
    from fastapi.testclient import TestClient

    from telegram_archive import config
    from telegram_archive.ai import ai_evidence
    from telegram_archive.core import content_mode, diagnostics, observability, swallowed
    from telegram_archive.core.database import Database
    from telegram_archive.web import routes

    world = spec["world"]
    calls = []

    def note(*call):
        # the incident's server playback comes from a set, whose order changes with the hash seed: its calls are kept sorted
        calls.append(json.dumps(list(call), default=str, sort_keys=spec["path"].endswith("/playback-incident")))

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
    seen = {"active_jobs": None, "jobs": {}}
    real_active, real_get = db.active_jobs, db.get_job

    def active_jobs(job_type=None):
        rows = real_active(job_type)
        seen["active_jobs"] = json.loads(json.dumps(rows, default=str))
        return rows

    def get_job(job_id):
        row = real_get(job_id)
        seen["jobs"][str(job_id)] = json.loads(json.dumps(row, default=str))
        return row
    db.active_jobs, db.get_job = active_jobs, get_job
    db.job_dependencies = lambda jid: copy.deepcopy(world["deps"].get(jid, []))

    class Telegram:
        connected = True
        status_text = "Connected"
        client = None
    if world["performance"] is not None:
        Telegram.performance_status = lambda self: copy.deepcopy(world["performance"])

    class Governor:
        def status(self):
            if world["governor"] == "broken":
                raise RuntimeError("governor stopped")
            return copy.deepcopy(world["governor"])

    class Watchdogs:
        def snapshot(self):
            return copy.deepcopy(world["watchdogs"])

    class Jobs:
        paused = False
    if world["watchdogs"] is not None:
        Jobs.watchdogs = Watchdogs()

    player_state = {}
    if world["engine"] is not None:
        class Engine:
            running = False          # no Active Jobs playback row: `/api/status`'s cases cover it
            current_key = None
            active_http_requests = 0
            messages = {}

            def status(self):
                return copy.deepcopy(world["engine"])
        player_state["engine"] = Engine()

    def recent_structured_events(limit=100):
        return copy.deepcopy(world["events"]) + [{"event": "playback.asked", "level": "ASKED", "limit": limit}]

    def observability_snapshot(recent_limit=80, errors_limit=40):
        found = dict(copy.deepcopy(world["obs"]), asked=[recent_limit, errors_limit])
        if isinstance(found.get("diagnostic_health"), dict) and found["diagnostic_health"]:
            found["diagnostic_health"]["asked"] = [recent_limit, errors_limit]
        return found

    def area(kind):
        def read(_db, limit=12):
            found = copy.deepcopy(world["areas"][kind])
            if isinstance(found, dict):
                found["asked_limit"] = limit
            return found
        return read

    def ingest(*, session_id, snapshot=None, resources=None, events=None):
        note("ingest_browser", session_id, snapshot, resources, events)
        if world["ingest_raises"]:
            raise RuntimeError("telemetry is full")

    def record_event(*, event, level="INFO", message="", details=None, **_):
        note("record_event", event, level, message, details)

    def reset():
        note("reset_http_metrics")
        return copy.deepcopy(world["reset"])

    def tail(path, limit=250):
        return copy.deepcopy(world["tail"]) + [f"{path} limit={limit}"]

    import asyncio
    saved = (diagnostics.recent_structured_events, diagnostics.observability_snapshot, diagnostics.metadata_assets_diagnostics,
             diagnostics.telegram_transfer_diagnostics, diagnostics.content_automation_diagnostics, diagnostics.browser_diagnostics_snapshot,
             diagnostics.ingest_browser_diagnostics, diagnostics.record_event, swallowed.snapshot, observability.diagnostic_health,
             observability.http_metrics_snapshot, observability.reset_http_metrics, ai_evidence._tail_lines, config.PLAYBACK_LOG_PATH,
             config.now_iso, asyncio.to_thread, dict(diagnostics._BROWSER_STATE))
    diagnostics.recent_structured_events = recent_structured_events
    diagnostics.observability_snapshot = observability_snapshot
    diagnostics.metadata_assets_diagnostics = area("metadata_assets")
    diagnostics.telegram_transfer_diagnostics = area("telegram_transfer")
    diagnostics.content_automation_diagnostics = area("content_automation")
    diagnostics.browser_diagnostics_snapshot = lambda: copy.deepcopy(world["browser"])
    diagnostics.ingest_browser_diagnostics = ingest
    diagnostics.record_event = record_event
    swallowed.snapshot = lambda limit=50: copy.deepcopy(world["ignored"]) + [{"where": "asked", "count": limit, "message": "m"}]
    observability.diagnostic_health = lambda: copy.deepcopy(world["health"])
    observability.http_metrics_snapshot = lambda: copy.deepcopy(world["metrics"])
    observability.reset_http_metrics = reset
    ai_evidence._tail_lines = tail
    config.PLAYBACK_LOG_PATH = LOG_PATH
    config.now_iso = lambda: NOW

    async def to_thread(fn, *args, **kwargs):     # each read where it is called, so the database stays on this thread
        return fn(*args, **kwargs)
    asyncio.to_thread = to_thread
    # the browser report reads its throttle from the real clock: set the last write that long ago (none: never written)
    last_before = 0.0 if world["since_last"] is None else time.monotonic() - world["since_last"]
    diagnostics._BROWSER_STATE["last_log_monotonic"] = last_before
    try:
        router = routes.build_router(db=db, governor=Governor(), telegram=Telegram(), jobs=Jobs(), sessions={"tok": {"user": "admin"}},
                                     login_limiter=None, player_state=player_state)
        app = FastAPI()
        app.include_router(router)
        client = TestClient(app, raise_server_exceptions=False, base_url="https://testserver")
        client.cookies.set(config.SESSION_COOKIE, "tok")
        sent = None
        if spec["method"] == "GET":
            resp = client.get(spec["path"])
        else:
            sent = spec["raw"] if spec["raw"] is not None else json.dumps(spec["body"]) if spec["body"] is not None else ""
            resp = client.post(spec["path"], content=sent, headers={"content-type": "application/json"})
        throttle_set = diagnostics._BROWSER_STATE.get("last_log_monotonic") != last_before
    finally:
        (diagnostics.recent_structured_events, diagnostics.observability_snapshot, diagnostics.metadata_assets_diagnostics,
         diagnostics.telegram_transfer_diagnostics, diagnostics.content_automation_diagnostics, diagnostics.browser_diagnostics_snapshot,
         diagnostics.ingest_browser_diagnostics, diagnostics.record_event, swallowed.snapshot, observability.diagnostic_health,
         observability.http_metrics_snapshot, observability.reset_http_metrics, ai_evidence._tail_lines, config.PLAYBACK_LOG_PATH,
         config.now_iso, asyncio.to_thread, browser_state) = saved
        diagnostics._BROWSER_STATE.clear()
        diagnostics._BROWSER_STATE.update(browser_state)
        db.close()
        tmp.cleanup()
    try:
        body = resp.json()
    except ValueError:
        body = resp.text
    # what the routes read is kept as text: the case file is sorted, and the order of keys is what Python answers with
    out = {k: spec[k] for k in ("name", "method", "path", "body", "raw")}
    out.update({"sent": sent, "world": json.dumps(spec["world"]), "catalog": [list(c) for c in CHANNELS], "status": resp.status_code, "response": body,
                "calls": calls, "active_jobs": json.dumps(seen["active_jobs"]), "saved_jobs": json.dumps(seen["jobs"]),
                "throttle_moved": bool(throttle_set)})
    # the incident's server playback is built from a set, whose order changes with each run's hash seed: only its parsed body is kept
    if not spec["path"].endswith("/playback-incident"):
        out["text"] = resp.text
    if spec["path"].endswith("/export"):
        out["headers"] = {"content-type": resp.headers.get("content-type"), "cache-control": resp.headers.get("cache-control"),
                          "content-disposition": re.sub(r"\d{8}T\d{6}Z", "STAMP", resp.headers.get("content-disposition") or "")}
    return out


def build() -> str:
    names = [c["name"] for c in CASES]
    assert len(names) == len(set(names)), "case names must be unique"
    return json.dumps({"log_path": LOG_PATH, "now": NOW, "cases": [run_case(c) for c in CASES]}, indent=1, sort_keys=True) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text() != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_diag_routes_vectors.py")
        print("up to date")
        return
    OUT.write_text(text)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
