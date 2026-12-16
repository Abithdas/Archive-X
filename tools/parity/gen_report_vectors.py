"""Record the diagnostic report for `ax_diag::report`: `collect_diagnostics` and `render_diagnostics_html` (`ai/ai_evidence.py`), and
the report routes `GET /api/diagnostics/report` and `/report/html` (`web/routes_tags_logs.py`).

`collect` cases run the real `collect_diagnostics` with what it reads patched to the case's values (the ledger, the event tail, the
browser telemetry, the environment, the feature areas, the database's events), over real files where it reads files (the log folder's
listing, the runtime snapshot); each log tail answers the case's lines and a marker of the limit asked. Small budgets make the trimming
run. `render` cases run the real `render_diagnostics_html`. `route` cases drive the real routes with the report made, timed out or
failed. `crates/ax-diag/tests/report.rs` replays each case and compares the text.

    python tools/parity/gen_report_vectors.py            # rewrite the cases
    python tools/parity/gen_report_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import copy
import json
import os
import re
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-diag" / "tests" / "report_cases.json"
LAUNCH = "launch-42"
PLAYBACK = "/archive-x/logs/playback.log"


def event(i, **extra):
    e = {"ts": f"2026-01-01T00:00:{i:02d}", "event": f"job.step{i % 3}", "level": "INFO", "message": f"step {i} of Film.mkv",
         "launch_id": LAUNCH if i % 2 else "other-launch", "job_id": f"j{i % 4}"}
    e.update(extra)
    return e


EVENTS = [event(i) for i in range(12)] + [
    event(12, level="ERROR", outcome="FAILURE", error={"type": "OSError", "fingerprint": "fp1"}, message="disk full"),
    event(13, launch_id=None, context={"launch_id": LAUNCH, "request_id": "r1"}, message="from the context"),
    event(14, launch_id="", context={}, message="no launch"),
]
OBS = {"schema": 1, "recent": [event(i) for i in range(5)], "recent_errors": [event(12, level="ERROR")], "duplicate_events": 3,
       "diagnostic_health": {"state": "DEGRADED", "recent_failures": 2}, "incident_analysis": {"first_failure": {"event": "x"}, "incidents": []},
       "api_token": "should go"}
BASE = {
    "obs": OBS, "events": EVENTS, "browser": {"sessions": {"s": {"events": [{"t": i} for i in range(6)]}}, "password": "x"},
    "environment": {"app_version": "30.0.0", "pid": 1, "launch_id": LAUNCH, "runtime_topology": {"processes": [{"pid": 1}, {"pid": 2}]}},
    "areas": {"metadata_assets": {"active": [], "issues": [{"job_id": "m1"}]}, "telegram_transfer": {"active": [{"job_id": "t1"}]},
              "content_automation": {"counts": {"DONE": 1}}},
    "db_events": [{"id": 1, "level": "INFO", "message": "hello", "launch_id": LAUNCH, "phone": "+100"}, {"id": 2, "message": "two", "launch_id": None}],
    "db_raises": False, "runtime": {"pid": 1, "api_key": "k", "jobs": [1, 2, 3]},
    "logs": ["a.log", "B.log", "playback.log", "launcher-cli.log", "z.txt", "c.log"],
    "tails": {"playback.log": ["play 1", "play 2"], "a.log": ["a1"], "B.log": [], "c.log": ["c" * 50] * 4, "launcher-cli.log": ["cli 1"]},
    "health": {"state": "HEALTHY"}, "window": 15.0, "env_launch": LAUNCH,
}


def collect(name, items=None, max_chars=120_000, launch_id=None, playback_status=None, **world):
    w = copy.deepcopy(BASE)
    w.update(world)
    return {"kind": "collect", "name": name, "items": items, "max_chars": max_chars, "launch_id": launch_id, "playback_status": playback_status,
            "world": w}


ALL = ["PLAYBACK_LOG", "PLAYBACK_STATUS", "APPLICATION_LOGS", "APPLICATION_EVENTS", "CLI_LAUNCHER_LOG", "RUNTIME_SNAPSHOT", "ENVIRONMENT",
       "PROCESS_TOPOLOGY", "CORRELATION_INDEX", "BROWSER_DIAGNOSTICS", "METADATA_ASSETS", "TELEGRAM_TRANSFER", "CONTENT_AUTOMATION"]
LONG = "é" * 3000 + "end"
CASES = [
    collect("the default items"),
    collect("every item", items=ALL, playback_status={"running": True, "session_token": "t"}),
    collect("items in lower case, unknown and repeated", items=["playback_log", "NOPE", "PLAYBACK_LOG", "process_topology"]),
    collect("only unknown items", items=["nope"]),
    collect("the correlation index for one launch", items=["CORRELATION_INDEX", "APPLICATION_EVENTS"], launch_id=f"  {LAUNCH} "),
    collect("a launch id of spaces", items=["CORRELATION_INDEX"], launch_id="   "),
    collect("the correlation index with an event whose context is not an object", items=["CORRELATION_INDEX"], launch_id=LAUNCH,
            events=[event(1, launch_id=None, context="x")]),
    collect("events that cannot be read", items=["APPLICATION_EVENTS"], db_raises=True),
    collect("no runtime snapshot", items=["RUNTIME_SNAPSHOT"], runtime=None),
    collect("a runtime snapshot that is not JSON", items=["RUNTIME_SNAPSHOT"], runtime="broken"),
    collect("an empty playback status", items=["PLAYBACK_STATUS"], playback_status={}),
    collect("no launch in the environment", items=["PLAYBACK_LOG"], env_launch=None),
    collect("a budget of 5000 over every item", items=ALL, max_chars=5000, playback_status={"running": True}),
    collect("a budget of 20000 with many events", items=["CORRELATION_INDEX"], max_chars=20000, events=[event(i % 60) for i in range(300)]),
    collect("a budget under the least", items=["CORRELATION_INDEX"], max_chars=10, events=EVENTS * 4),
    collect("a budget of zero", items=["PLAYBACK_LOG"], max_chars=0),
    collect("a negative budget", items=["PLAYBACK_LOG"], max_chars=-5),
    collect("a long string over budget", items=["ENVIRONMENT"], max_chars=1500, environment={"long": LONG, "other": "x" * 1200, "n": 1}),
    collect("two long strings of the same length", items=["ENVIRONMENT"], max_chars=1200, environment={"a": "a" * 1500, "b": "b" * 1500}),
    collect("lists of the same size", items=["ENVIRONMENT"], max_chars=1000, environment={"a": ["x"] * 40, "b": ["y"] * 40}),
    collect("histories before other lists", items=["ENVIRONMENT"], max_chars=1400,
            environment={"plain": ["p" * 20] * 30, "event_list": ["e"] * 10, "nested": [[1, 2, 3], ["log line"] * 5]}),
    collect("application logs over budget", items=["APPLICATION_LOGS", "PLAYBACK_LOG"], max_chars=1200,
            tails={"playback.log": ["p" * 80] * 20, "a.log": ["a" * 80] * 20, "B.log": ["b" * 80] * 20, "c.log": [], "launcher-cli.log": []}),
    collect("redactions counted", items=["RUNTIME_SNAPSHOT", "BROWSER_DIAGNOSTICS"], runtime={"token": 1, "x": "<REDACTED>", "Credential": 2}),
    collect("a budget of exactly the report's length", items=["nope"], max_chars="exact"),
    collect("a string of 1000 characters is not trimmed", items=["ENVIRONMENT"], max_chars=1000, environment={"s": "s" * 1000}),
    collect("one of two long strings trimmed", items=["ENVIRONMENT"], max_chars=4000, environment={"a": "a" * 1500, "b": "b" * 1500}),
    collect("one of two lists of the same size trimmed", items=["ENVIRONMENT"], max_chars=4000, obs={},
            environment={"a": ["x" * 40] * 30, "b": ["y" * 40] * 30}),
    collect("a pipeline is a history", items=["ENVIRONMENT"], max_chars=3000, obs={},
            environment={"plain": ["p" * 40] * 20, "pipeline": ["q" * 40] * 20}),
    collect("a list of single digits trimmed", items=["ENVIRONMENT"], max_chars=9000, obs={}, environment={"digits": [7] * 900}),
] + [collect(f"a budget of {n} over every item", items=ALL, max_chars=n, playback_status={"running": True}) for n in (3000, 3700, 4400, 6100, 7900, 9800, 12000)]

RENDER_TEXTS = {
    "not JSON": "<b>not json</b> & 'more'",
    "a list": "[1, 2]",
    "a text": "\"just text\"",
    "an empty object": "{}",
    "incidents and a timeline": json.dumps({
        "schema": 6, "diagnostic_scope": {"launch_id": "<launch>"}, "items": ["A"],
        "observability": {"diagnostic_health": {"state": "DEGRADED <now>", "recent_failures": 2.5}, "duplicate_events": True,
                          "incident_analysis": {"incidents": [{"event": "from obs"}]}},
        "correlation_index": {"incident_analysis": {"first_failure": {"event": "disk", "message": "<full> & 'done'"}, "active_incident_count": 2,
                                                    "incidents": [{"severity": "ERROR", "event": "e", "first_seen": "t", "occurrences": 3,
                                                                   "message": "a <b>"}] * 25},
                              "timeline": [{"ts": i, "level": None, "event": "ev", "message": "m"} for i in range(90)]},
        "evidence": {"é": "ü", "list": [1, {"a": None}]}}),
    "incidents from the ledger": json.dumps({"observability": {"incident_analysis": {"incidents": [{"event": "only here"}], "active_incident_count": 0}}}),
    "a schema of null and no scope": json.dumps({"schema": None, "diagnostic_scope": {}, "observability": {"duplicate_events": [1]}}),
    "a ledger that is a list": json.dumps({"observability": [1]}),
    "incidents that are text": json.dumps({"correlation_index": {"incident_analysis": {"incidents": "abc"}}}),
    "incidents that are an object": json.dumps({"correlation_index": {"incident_analysis": {"incidents": {"a": 1}}}}),
    "a timeline that is text": json.dumps({"correlation_index": {"timeline": "x"}}),
    "a long evidence": json.dumps({"evidence": "x" * 130_000}),
    "a long text that is not JSON": "<" + "y" * 180_010,
}

ROUTES = [
    {"kind": "route", "name": "the JSON report", "route": "report", "outcome": "done"},
    {"kind": "route", "name": "the JSON report for every launch", "route": "report", "outcome": "done", "scope": "ALL"},
    {"kind": "route", "name": "the JSON report timed out", "route": "report", "outcome": "timeout"},
    {"kind": "route", "name": "the JSON report timed out for every launch", "route": "report", "outcome": "timeout", "scope": "all"},
    {"kind": "route", "name": "the JSON report failed", "route": "report", "outcome": "raise"},
    {"kind": "route", "name": "the JSON report failed with no launch", "route": "report", "outcome": "raise", "env_launch": None},
    {"kind": "route", "name": "the JSON report timed out with an empty launch", "route": "report", "outcome": "timeout", "env_launch": ""},
    {"kind": "route", "name": "the JSON report in SFW", "route": "report", "outcome": "done", "mode": "sfw"},
    {"kind": "route", "name": "the HTML report", "route": "report/html", "outcome": "done"},
    {"kind": "route", "name": "the HTML report timed out", "route": "report/html", "outcome": "timeout"},
    {"kind": "route", "name": "the HTML report failed", "route": "report/html", "outcome": "raise"},
    {"kind": "route", "name": "the HTML report of a list", "route": "report/html", "outcome": "done", "text": "[1]"},
    {"kind": "route", "name": "the HTML report in SFW", "route": "report/html", "outcome": "done", "mode": "sfw"},
]
ROUTE_TEXT = json.dumps({"schema": 6, "observability": {"diagnostic_health": {"state": "HEALTHY"}}, "note": "ü <x>"}, indent=2, ensure_ascii=False)


def run_collect(spec):
    if spec["max_chars"] == "exact":
        # the budget is the length of the report made within a large one
        probe = json.loads(run_collect(dict(spec, max_chars=120_000))["answer"])
        spec = dict(spec, max_chars=probe["summary"]["characters"])
    from telegram_archive import config
    from telegram_archive.ai import ai_evidence
    from telegram_archive.core import observability

    world = spec["world"]
    tmp = tempfile.TemporaryDirectory()
    logs = Path(tmp.name) / "logs"
    logs.mkdir()
    for name in world["logs"]:
        (logs / name).write_text("")
    runtime_path = Path(tmp.name) / "runtime_snapshot.json"
    if world["runtime"] == "broken":
        runtime_path.write_text("{not json")
    elif world["runtime"] is not None:
        runtime_path.write_text(json.dumps(world["runtime"]))
    # the runtime snapshot as the report reads it (the same code), for the Rust side to answer
    try:
        runtime_raw = json.loads(runtime_path.read_text(encoding="utf-8")) if runtime_path.exists() else {"available": False}
    except Exception as exc:
        runtime_raw = {"available": False, "error": f"{type(exc).__name__}: {exc}"}
    listed = [p.name for p in sorted(logs.glob("*.log")) if p.name not in {"playback.log", "launcher-cli.log"}]

    class Db:
        def recent_events(self, limit=100):
            if world["db_raises"]:
                raise RuntimeError("events table is locked")
            return copy.deepcopy(world["db_events"]) + [{"id": 99, "message": f"limit={limit}", "launch_id": LAUNCH}]

    def tail(path, limit=250):
        return copy.deepcopy(world["tails"].get(Path(path).name, [])) + [f"limit={limit}"]

    names = ("observability_snapshot", "structured_event_tail", "browser_diagnostics_snapshot", "collect_environment", "runtime_snapshot_path",
             "metadata_assets_diagnostics", "telegram_transfer_diagnostics", "content_automation_diagnostics", "_tail_lines")
    saved = {n: getattr(ai_evidence, n) for n in names}
    saved_config = (config.LOG_DIR, config.PLAYBACK_LOG_PATH, config.CLI_LOG_PATH, getattr(config, "DIAGNOSTICS_INCIDENT_WINDOW_SECONDS", None))
    saved_health, saved_env = observability.diagnostic_health, os.environ.get("ARCHIVE_X_LAUNCH_ID")
    ai_evidence.observability_snapshot = lambda recent_limit=80, errors_limit=40: dict(copy.deepcopy(world["obs"]), asked=[recent_limit, errors_limit])
    ai_evidence.structured_event_tail = lambda limit=500: copy.deepcopy(world["events"]) + [{"ts": "9999", "event": "asked", "limit": limit}]
    ai_evidence.browser_diagnostics_snapshot = lambda: copy.deepcopy(world["browser"])
    ai_evidence.collect_environment = lambda: copy.deepcopy(world["environment"])
    ai_evidence.runtime_snapshot_path = lambda: runtime_path

    def area(kind):
        return lambda _db, limit=12: dict(copy.deepcopy(world["areas"][kind]), asked_limit=limit)
    for kind in ("metadata_assets", "telegram_transfer", "content_automation"):
        setattr(ai_evidence, f"{kind}_diagnostics", area(kind))
    ai_evidence._tail_lines = tail
    # the log folder is real (it is listed); the two named logs are fixed paths, so the report's text is the same on every machine
    config.LOG_DIR, config.PLAYBACK_LOG_PATH, config.CLI_LOG_PATH = logs, Path(PLAYBACK), Path(PLAYBACK).with_name("launcher-cli.log")
    config.DIAGNOSTICS_INCIDENT_WINDOW_SECONDS = world["window"]
    observability.diagnostic_health = lambda: copy.deepcopy(world["health"])
    if world["env_launch"] is None:
        os.environ.pop("ARCHIVE_X_LAUNCH_ID", None)
    else:
        os.environ["ARCHIVE_X_LAUNCH_ID"] = world["env_launch"]
    try:
        try:
            answer = ai_evidence.collect_diagnostics(db=Db(), requested_items=spec["items"], max_chars=spec["max_chars"], launch_id=spec["launch_id"],
                                                     playback_status=copy.deepcopy(spec["playback_status"]))
            out, raised = json.dumps(answer), None
        except Exception as exc:
            out, raised = None, type(exc).__name__
        playback_path = str(Path(config.PLAYBACK_LOG_PATH).resolve())
    finally:
        for n, v in saved.items():
            setattr(ai_evidence, n, v)
        config.LOG_DIR, config.PLAYBACK_LOG_PATH, config.CLI_LOG_PATH = saved_config[:3]
        if saved_config[3] is None:
            del config.DIAGNOSTICS_INCIDENT_WINDOW_SECONDS
        else:
            config.DIAGNOSTICS_INCIDENT_WINDOW_SECONDS = saved_config[3]
        observability.diagnostic_health = saved_health
        if saved_env is None:
            os.environ.pop("ARCHIVE_X_LAUNCH_ID", None)
        else:
            os.environ["ARCHIVE_X_LAUNCH_ID"] = saved_env
        tmp.cleanup()
    return {"kind": "collect", "name": spec["name"], "items": spec["items"], "max_chars": spec["max_chars"], "launch_id": spec["launch_id"],
            "playback_status": json.dumps(spec["playback_status"]), "world": json.dumps(world), "runtime_raw": json.dumps(runtime_raw),
            "listed": listed, "playback_path": playback_path, "answer": out, "raised": raised}


def run_render(name, text):
    from telegram_archive.ai import ai_evidence
    try:
        return {"kind": "render", "name": name, "text": text, "page": ai_evidence.render_diagnostics_html(text), "raised": None}
    except Exception as exc:
        return {"kind": "render", "name": name, "text": text, "page": None, "raised": type(exc).__name__}


def run_route(spec):
    from fastapi import FastAPI
    from fastapi.testclient import TestClient

    from telegram_archive import config
    from telegram_archive.ai import ai_evidence
    from telegram_archive.core import content_mode, diagnostics
    from telegram_archive.core.database import Database
    from telegram_archive.web import routes

    tmp = tempfile.TemporaryDirectory()
    db = Database(Path(tmp.name) / "s.db")
    content_mode.set_mode(db, spec.get("mode", "nsfw"))
    logged = []
    db.log = lambda message, level="INFO", **kw: logged.append([message, level, kw.get("event")])
    asked = []

    def collect_diagnostics(**kw):
        asked.append({k: kw[k] for k in ("launch_id", "requested_items", "max_chars")})
        if spec["outcome"] == "timeout":
            raise TimeoutError()
        if spec["outcome"] == "raise":
            raise RuntimeError("the report broke é " + "x" * 1100)
        return {"text": spec.get("text", ROUTE_TEXT)}
    flushed = []
    saved = (ai_evidence.collect_diagnostics, diagnostics.flush_diagnostics, os.environ.get("ARCHIVE_X_LAUNCH_ID"))
    ai_evidence.collect_diagnostics = collect_diagnostics
    diagnostics.flush_diagnostics = lambda: flushed.append(1)
    env_launch = spec.get("env_launch", LAUNCH)
    if env_launch is None:
        os.environ.pop("ARCHIVE_X_LAUNCH_ID", None)
    else:
        os.environ["ARCHIVE_X_LAUNCH_ID"] = env_launch

    class Telegram:
        connected = False
        status_text = ""
        client = None
    try:
        router = routes.build_router(db=db, governor=None, telegram=Telegram(), jobs=type("Jobs", (), {"paused": False})(), sessions={"tok": {"user": "admin"}},
                                     login_limiter=None, player_state={})
        app = FastAPI()
        app.include_router(router)
        client = TestClient(app, raise_server_exceptions=False, base_url="https://testserver")
        client.cookies.set(config.SESSION_COOKIE, "tok")
        resp = client.get(f"/api/diagnostics/{spec['route']}" + (f"?scope={spec['scope']}" if spec.get("scope") else ""))
    finally:
        ai_evidence.collect_diagnostics, diagnostics.flush_diagnostics = saved[:2]
        if saved[2] is None:
            os.environ.pop("ARCHIVE_X_LAUNCH_ID", None)
        else:
            os.environ["ARCHIVE_X_LAUNCH_ID"] = saved[2]
        db.close()
        tmp.cleanup()
    keep = ("content-type", "content-disposition", "content-length", "cache-control", "pragma", "x-archive-x-diagnostic-report")
    headers = {k: re.sub(r"\d{8}T\d{6}Z", "STAMP", resp.headers[k]) for k in keep if k in resp.headers}
    return {**spec, "env_launch": env_launch, "status": resp.status_code, "body": resp.text, "headers": headers, "logged": logged,
            "asked": asked, "flushed": len(flushed), "report_text": spec.get("text", ROUTE_TEXT)}


def build() -> str:
    names = [c["name"] for c in CASES] + list(RENDER_TEXTS) + [r["name"] for r in ROUTES]
    assert len(names) == len(set(names)), "case names must be unique"
    cases = [run_collect(c) for c in CASES] + [run_render(n, t) for n, t in RENDER_TEXTS.items()] + [run_route(r) for r in ROUTES]
    return json.dumps({"cases": cases}, indent=1, sort_keys=True) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text() != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_report_vectors.py")
        print("up to date")
        return
    OUT.write_text(text)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
