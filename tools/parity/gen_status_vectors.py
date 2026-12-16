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
    case("children's operations in SFW", mode="sfw", jobs=[j for j in JOBS if j["id"] in ("s2", "p3", "b4")], watchdogs={"overall": "OK", "jobs": [
        {"name": "p3", "state": "HEALTHY", "metadata": {"active_child_count": 1, "active_child_operations": ["Uploading Film.mkv"]}},
        {"name": "b4", "metadata": "not an object"}, {"name": "x", "metadata": {"active_child_count": 0}}, "not a row"]}),
    case("children's operations in NSFW", watchdogs={"overall": "OK", "jobs": [
        {"name": "t1", "metadata": {"active_child_operations": ["Uploading Adult.mp4"]}}]}),
    case("a wait already over", governor={"download_flood_wait_remaining": -5, "download_flood_wait_message": "x"}),
]

LONG_HASH = "0123456789abcdef0123456789abcdef"
BOOT = {"route": "bootstrap", "tg_config": {}, "client": False, "settings": {}, "secrets": {}, "media": [], "preflight": {"ffmpeg": True, "ffprobe": False},
        "send": {"target": "", "fixed": False, "template": "{title}"}, "automation_config": {"enabled": False, "qbittorrent_password": "set"},
        "default_login": True}


def boot(name, **world):
    w = copy.deepcopy(BOOT)
    w.update(world)
    return case(name, **w)


CASES += [
    boot("bootstrap with nothing set"),
    boot("bootstrap with everything set", tg_config={"api_id": 12345, "api_hash": LONG_HASH, "phone": "+100"}, client=True,
         settings={"stashdb_api_key": "stash-key-0123456789", "tpdb_api_token": "tpdb-token-0123456789", "ta_autoplay": "false", "ta_autonext": "0",
                   "ta_autonext_mode": "random", "ax_theme_mode": "auto-time", "ax_theme_preset": "teal-coral", "ax_grid_density": "spacious",
                   "ta_live_seek_preview": "False", "ta_hover_trailers": "yes", "ta_pages_sfw": "/photos,/nope,,/ai,/photos",
                   "ta_pages_nsfw": "/operations", "ta_resume_prompt": "0", "ta_partial_cache_prompt": "1"},
         secrets={"web_username": "keeper"}, default_login=False,
         media=[(1, SFW_C), (2, SFW_C), (3, NSFW_C)]),
    boot("bootstrap with short keys and a Telegram error", tg_config={"api_id": "7", "api_hash": "abcd1234", "phone": None}, client=True,
         status_text="ERROR: bad hash", settings={"stashdb_api_key": "abc", "tpdb_token": "legacy-token-123", "ax_theme_mode": "dark",
                                                 "ax_theme_preset": "plain", "ax_grid_density": "huge", "ta_partial_cache_prompt": "false"}),
    boot("bootstrap with a hash and no id, or no client", tg_config={"api_id": 0, "api_hash": "ü" * 9}, client=False, status_text=None,
         settings={"tpdb_api_token": "", "tpdb_token": "", "stashdb_api_key": "123456789"}),
    boot("bootstrap with an id and no client", tg_config={"api_id": 5, "api_hash": "h" * 12}, client=False),
    boot("bootstrap in SFW", mode="sfw", media=[(4, SFW_C)]),
    boot("bootstrap with values an older version left unquoted", raw_settings={"ta_autoplay": "0", "ta_autonext": "false", "ta_hover_trailers": "False",
                                                                                "ta_resume_prompt": "1", "ta_partial_cache_prompt": "true", "ta_pages_sfw": "5",
                                                                                "ax_theme_mode": "null", "ax_grid_density": "3"}),
    boot("bootstrap with a numeric key", raw_settings={"stashdb_api_key": "123456789"}),
    boot("bootstrap with keys that are lists", settings={"stashdb_api_key": [1, 2], "tpdb_api_token": {"a": 1}, "ax_theme_preset": "neon-lime"}),
    boot("bootstrap with a long list for a key", settings={"stashdb_api_key": list(range(9))}),
    boot("bootstrap with a list for a flag", settings={"ta_autoplay": ["0"]}),
    boot("bootstrap with a list for a choice", settings={"ax_grid_density": ["compact"]}),
    boot("bootstrap with a Telegram config that is a list", tg_config=[1]),
    boot("bootstrap with an id and no hash", tg_config={"api_id": 5, "api_hash": ""}, client=True),
    boot("bootstrap with an error later in the status", tg_config={"api_id": 5, "api_hash": LONG_HASH}, client=True, status_text="Connected (ERROR before)",
         connected=False),
    boot("bootstrap with a zero token and the older one", settings={"tpdb_api_token": 0, "tpdb_token": "legacy-token-xyz"}),
    boot("bootstrap with text where a flag is", settings={"ta_autoplay": "off", "ta_resume_prompt": "", "ta_pages_nsfw": None}),
    boot("bootstrap with a status that fails", jobs=JOBS + [job("l9", "UPLOAD_LOCAL", detail="[1]")]),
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
        seams.append([name, json.dumps(value, default=str)])   # as text: the case file is sorted, and the order of keys is what Python sends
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
    route = world.get("route", "status")
    if route == "bootstrap":
        with db.lock:
            # stored as `set_setting` stores them, JSON; `raw_settings` as an older version may have left them
            rows = [(k, json.dumps(v)) for k, v in world["settings"].items()] + list(world.get("raw_settings", {}).items())
            for key, value in rows:
                db.conn.execute("INSERT OR REPLACE INTO settings(key, value) VALUES(?, ?)", (key, value))
            for mid, channel in world["media"]:
                db.conn.execute("INSERT INTO media(id, source_channel, source_message_id, filename) VALUES(?, ?, ?, ?)", (mid, channel, mid, f"{mid}.mp4"))
                db.conn.execute("INSERT INTO ax_library_ready(media_id, source_channel) VALUES(?, ?)", (mid, channel))
            db.conn.commit()
    side = {}

    def side_seam(name, value):
        side[name] = json.dumps(value, default=str)
        return value
    real_setting = db.setting
    settings_read = []

    def setting(key, default=None):
        value = real_setting(key, default)
        settings_read.append([key, json.dumps(default), json.dumps(value)])
        return value

    real_snapshot = db.job_dashboard_snapshot
    db.job_dashboard_snapshot = lambda: seam("job_dashboard_snapshot", real_snapshot())
    db.dashboard_stats = lambda: seam("dashboard_stats", copy.deepcopy(world["stats"]))
    db.resource_lease_snapshot = lambda: seam("resource_lease_snapshot", copy.deepcopy(world["leases"]))
    db.job_dependencies = lambda jid: seam("job_dependencies", copy.deepcopy(world["dependencies"].get(jid, [])))

    class Telegram:
        connected = world["connected"]
        status_text = world["status_text"]
        client = object() if world.get("client") else None

        def config(self):
            return copy.deepcopy(world.get("tg_config") or {})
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

    from telegram_archive.core import auth, media_deps
    from telegram_archive.engines import telegram_sender
    saved_boot = (config.load_secrets, media_deps.preflight, telegram_sender.settings, automation.get_config, auth.is_default_login)
    secrets = dict(world.get("secrets") or {})
    config.load_secrets = lambda: dict(secrets)
    media_deps.preflight = lambda: side_seam("preflight", copy.deepcopy(world.get("preflight")))
    telegram_sender.settings = lambda _db: side_seam("send_settings", copy.deepcopy(world.get("send")))
    automation.get_config = lambda _db, masked=False: side_seam("automation_config", dict(copy.deepcopy(world.get("automation_config")), masked=masked))
    auth.is_default_login = lambda _db: side_seam("default_login", world.get("default_login"))
    # The route runs the status on its own thread pool and the rest with `asyncio.to_thread`; here each runs where it is called, in the
    # order Python starts them, so the reads are the same every run (and no worker thread outlives the case's database).
    import asyncio
    import concurrent.futures

    class Inline:
        def __init__(self, *a, **k):
            pass

        def submit(self, fn, *args, **kwargs):
            done = concurrent.futures.Future()
            try:
                done.set_result(fn(*args, **kwargs))
            except BaseException as exc:   # handed to the awaiting route as the thread pool would
                done.set_exception(exc)
            return done

        def shutdown(self, *a, **k):
            pass

    async def to_thread(fn, *args, **kwargs):
        return fn(*args, **kwargs)
    saved_threads = (routes.ThreadPoolExecutor, asyncio.to_thread)
    routes.ThreadPoolExecutor, asyncio.to_thread = Inline, to_thread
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
        if route == "bootstrap":
            db.setting = setting      # after the sign-in, which reads its own settings
        resp = client.get(f"/api/{route}")
    finally:
        (config.load_secrets, media_deps.preflight, telegram_sender.settings, automation.get_config, auth.is_default_login) = saved_boot
        routes.ThreadPoolExecutor, asyncio.to_thread = saved_threads
        (diagnostics.recent_structured_events, change_tracking.versions, change_tracking.ensure, automation.list_status,
         resource_registry.registry_stats, telegram_registry.recent_channel_scan_diagnostics, config.APP_VERSION) = saved
        db.close()
        tmp.cleanup()
    try:
        body = resp.json()
    except ValueError:
        body = None
    return {"name": spec["name"], "mode": world["mode"], "catalog": [list(c) for c in CHANNELS], "paused": world["paused"], "world_enricher": world["enricher"],
            "connected": world["connected"], "status_text": world["status_text"], "telethon_available": routes.TELETHON_AVAILABLE, "seams": seams, "route": route, "side": side,
            "settings_read": settings_read, "tg_config": json.dumps(world.get("tg_config")), "client": bool(world.get("client")), "status": resp.status_code, "response": body,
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
