"""Record `core/observability.py`, the in-memory diagnostic ledger, for `ax_diag::observability`.

Each case starts the ledger empty and runs a script of calls (events in, HTTP requests in, snapshots out) against the real module, with
its clock, its caller lookup and the request context fixed by the case. Every answer is kept as its JSON text (key order is what the
report and the UI read), and `crates/ax-diag/tests/observability.rs` replays the same script.

    python tools/parity/gen_observability_vectors.py            # rewrite the cases
    python tools/parity/gen_observability_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import json
import sys
from collections import Counter, deque
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-diag" / "tests" / "observability_cases.json"

CONTEXT = {"request_id": "req-1", "trace_id": "-", "span_id": "-", "operation_id": "-", "job_id": "-", "component": "http",
           "launch_id": "launch-7"}
CALLER = {"file": "routes.py", "line": 42, "function": "status"}
STARTED = 1000.0


def ev(at, **item):
    return {"op": "ingest", "at": at, "item": item}


def http(at, method, path, status, ms):
    return {"op": "http", "at": at, "method": method, "path": path, "status": status, "ms": ms}


def snap(at, recent=80, errors=40):
    return {"op": "snapshot", "at": at, "recent_limit": recent, "errors_limit": errors}


ERR = {"type": "ValueError", "message": "bad id", "fingerprint": "abc123"}

CASES = [
    {"name": "levels, repeats and errors", "ops": [
        ev(1000.5, ts="2026-01-01T00:00:01", level="info", event="job.started", message="Started", job_id="j1"),
        ev(1001.0, ts="2026-01-01T00:00:02", level="INFO", event="job.started", message="Started", job_id="j1"),   # a repeat within the window
        ev(1070.0, ts="2026-01-01T00:01:10", level="INFO", event="job.started", message="Started", job_id="j1"),   # 69 s after the last one
        ev(1071.0, ts="2026-01-01T00:01:11", level="WARN", event="telegram.floodwait", message="Waiting 30 s"),
        ev(1072.0, ts="2026-01-01T00:01:12", level="WARN", event="disk", message="Low space"),
        ev(1073.0, ts="2026-01-01T00:01:13", level="ERROR", event="transfer.failed", message="Failed", error=ERR, job_id="j2"),
        ev(1074.0, ts="2026-01-01T00:01:14", level="ERROR", event="transfer.failed", message="Failed again", error=ERR),
        ev(1075.0, ts="2026-01-01T00:01:15", level="CRITICAL", event="db.corrupt", message="Corrupt", error={"type": "DatabaseError", "message": "x"}),
        ev(1076.0, ts="2026-01-01T00:01:16", level="SUCCESS", event="backup", message="Done"),
        ev(1077.0, ts="2026-01-01T00:01:17", level="INFO", event="login", message="login_required"),
        ev(1078.0, ts="2026-01-01T00:01:18", level="DEBUG", event="scan.completed", message="ok", details={"component": "scanner"}),
        ev(1079.0, ts="2026-01-01T00:01:19", event="", message=None),
        snap(1080.0), snap(1080.0, recent=2, errors=1), snap(1080.0, recent=0, errors=-5),
        {"op": "recent", "limit": 3}, {"op": "recent", "limit": 10_000}, {"op": "health"},
    ]},
    {"name": "every tenth repeat is kept on disk", "ops": [
        ev(1000.0 + i, ts=f"2026-01-01T00:00:{i:02d}", level="WARN", event="poll", message="Slow poll") for i in range(12)
    ] + [snap(1013.0)]},
    {"name": "a small ledger drops the oldest", "max_recent": 3, "max_errors": 2, "ops": [
        ev(1000.0 + i, ts=f"t{i}", level="ERROR", event=f"e{i}", message=f"m{i}", error={"type": "E", "fingerprint": f"f{i}"}) for i in range(5)
    ] + [snap(1010.0), snap(1010.0, recent=50, errors=50), {"op": "health"}]},
    {"name": "context, caller and age given by the event", "ops": [
        ev(1000.25, context={"job_id": "ctx-job", "launch_id": "L2"}, caller={"file": "x.py"}, mono_age_ms=5, level="ERROR", event="a",
           message="m", error={"fingerprint": "zz", "type": "T", "message": "boom"}),
        ev(1000.5, level="ERROR", event="b", message="m", error={"type": "T"}),                 # an error with no fingerprint
        ev(1000.75, level="ERROR", event="c", message="m", error={}),
        ev(1001.0, level="warn", event="X.Retry", message=""),
        ev(1001.0, level=3, event=7, message=12.5, job_id=0),
        ev(1001.5, level="INFO", event="a.success", message="", details={"component": ""}),
        ev(1001.5, level="INFO", event="a.ready", message="", details=None),
        ev(1002.0, level="INFO", event="call", message="x" * 300),
        ev(1002.0, level="INFO", event="call", message="x" * 240 + "different tail"),       # the same key: only 240 characters count
        snap(1003.0),
    ]},
    {"name": "what cannot be read raises", "ops": [
        ev(1000.0, level="ERROR", event="a", error="not an object"),
        ev(1000.0, level="INFO", event="b", context="not an object"),
        ev(1000.0, level="INFO", event="c", details="not an object"),
        ev(1000.0, level="INFO", event="d", message="fine"),
        ev(1000.0, level="ERROR", event="e", job_id="j", context=None, error={"fingerprint": "late"}),   # raises after it was counted
        ev(1000.0, level="ERROR", event="f", job_id="j", launch_id="L", context=[1], error={"fingerprint": "late2"}),
        ev(1000.0, level="INFO", event="g", job_id="j", context="text", details=[]),
        snap(1001.0),
    ]},
    {"name": "a kept error whose context cannot be read stops the snapshot", "ops": [
        ev(1000.0, level="ERROR", event="h", job_id="j", context="text", error={"fingerprint": "late3"}),   # kept, then raises
        ev(1000.5, level="INFO", event="i", message="fine"),
        snap(1001.0),
    ]},
    {"name": "incidents in time order", "ops": [
        ev(1000.0, ts="2026-01-01T00:00:05", level="ERROR", event="b", message="second", error={"fingerprint": "F2"}),
        ev(1000.1, ts="2026-01-01T00:00:01", level="WARN", event="a", message="first"),
        ev(1000.2, ts=None, level="WARN", event="c", message="no time"),
        ev(1000.3, ts=5, level="ERROR", event="d", message="number time"),
        ev(1000.4, ts="2026-01-01T00:00:09", level="ERROR", event="b", message="third", error={"fingerprint": "F2"}),
        ev(1000.5, ts="2026-01-01T00:00:07", level="INFO", event="e", message="fine"),
        snap(1001.0),
    ]},
    {"name": "edges of the window and the clock", "ops": [
        ev(1000.00025, level="ERROR", event="one", message="m"),
        {"op": "health"},
        ev(1060.00025, level="ERROR", event="one", message="m"),         # exactly the window later: still a repeat
        ev(1120.0003, ts="2026-01-01T00:02:00", level="ERROR", event="one", message="m"),
        snap(1121.0),
    ]},
    {"name": "a repeat after the window is a new incident row", "ops": [
        ev(1000.0, ts="2026-01-01T00:00:01", level="ERROR", event="b", message="first", error={"fingerprint": "F9"}),
        ev(1100.0, ts="2026-01-01T00:01:41", level="ERROR", event="b", message="later", error={"fingerprint": "F9"}),
        snap(1101.0),
    ]},
    {"name": "HTTP rounding", "ops": [
        http(1000.0, "GET", "/a", 200, -4.0),
        {"op": "http_snapshot", "at": 1000.5},
        http(1000.6, "GET", "/a", 500, 1.0), http(1000.6, "GET", "/a", 200, 2.0), http(1000.6, "GET", "/a", 200, 3.0),
        http(1000.6, "GET", "/a", 200, 4.0), http(1000.6, "GET", "/a", 200, 5.0),
        {"op": "http_snapshot", "at": 1001.0},
        http(1001.1, "GET", "/a", 200, 6.0),
        {"op": "http_snapshot", "at": 1001.5},
    ]},
    {"name": "no incident, healthy", "ops": [ev(1000.0, level="INFO", event="x", message="y"), snap(1000.5), {"op": "health"}]},
    {"name": "HTTP telemetry", "ops": [
        http(1000.0, "get", "/api/status?x=1", 200, 12.5),
        http(1000.1, "GET", "/api/videos/123/play#t", 200, 30.0),
        http(1000.2, "POST", "/api/jobs/0123456789abcdef0123/cancel", 500, 2.25),
        http(1000.3, "", "/api/jobs/0123456789ABCDEF-123/x", 503, -4.0),
        http(1000.4, "PUT", "/", 404, 7.0),
        http(1000.5, "GET", "", 200, 0.125),
        http(1000.6, "GET", "//api//" + "p" * 100 + "/x²", 200, 1.005),
        http(1000.7, "GET", "/api/abcdef0123456789-", 201, 1.015),
        {"op": "http_snapshot", "at": 1001.0},
        {"op": "reset_http", "at": 1002.0, "started_at": "2026-02-02T00:00:00+00:00"},
        http(1003.0, "GET", "/a", 200, 5.0),
        {"op": "http_snapshot", "at": 1004.0},
        snap(1005.0),
    ]},
    {"name": "HTTP percentiles over many requests", "ops": [
        http(1000.0 + i / 100, "GET", f"/p{i % 23}", 500 if i % 7 == 0 else 200, (i * 37) % 101 + 0.5) for i in range(60)
    ] + [{"op": "http_snapshot", "at": 1002.0}]},
    {"name": "no HTTP request yet", "ops": [{"op": "http_snapshot", "at": 1000.0}]},
]

TRACEPARENTS = [None, "", "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01", " 00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01 ",
                "01-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01", "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331",
                "00-" + "0" * 32 + "-b7ad6b7169203331-01", "00-0af7651916cd43dd8448eb211c80319c-" + "0" * 16 + "-01",
                "00-0af7651916cd43dd8448eb211c80319g-b7ad6b7169203331-01", "00-0AF7651916CD43DD8448EB211C80319C-B7AD6B7169203331-zz",
                "00-0af7651916cd43dd8448eb211c8031-b7ad6b7169203331-01", "00-+af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
                "00-0af7651916cd43dd8448eb211c80319c-b7ad_b7169203331-01", "00-0x" + "a" * 30 + "-b7ad6b7169203331-01",
                "00-0x_" + "a" * 29 + "-b7ad6b7169203331-01", "00-_" + "a" * 31 + "-b7ad6b7169203331-01",
                "00- " + "a" * 30 + " -b7ad6b7169203331-01", "00-" + "٣" * 32 + "-b7ad6b7169203331-01",
                "00-" + "a" * 31 + "²-b7ad6b7169203331-01", "00-" + "a" * 30 + "__-b7ad6b7169203331-01",
                "00-+0x" + "a" * 29 + "-b7ad6b7169203331-01", "00-" + "a" * 31 + "_-b7ad6b7169203331-01", "00-" + "a" * 32 + "-\u3000" + "b" * 15 + "-01"]
FINGERPRINTS = [
    {"event": "a", "error_type": "ValueError", "message": "bad", "traceback_text": ""},
    {"event": "a", "error_type": "ValueError", "message": "bad", "traceback_text": "Traceback\n  File x\n\n   line 1  \nValueError: bad"},
    {"event": "ü", "error_type": "E", "message": "é" * 300, "traceback_text": "\n".join(f"line {i}" for i in range(20))},
    {"event": "a", "error_type": "E", "message": "", "traceback_text": "one\r\ntwo three\x0cfour\x1cfive\x85six\vseven"},
]
PATHS = ["/", "", "?q", "/a/b/", "/123", "/12a", "/²", "/٣٤", "/0123456789abcdef", "/0123456789abcde", "/----------------", "/" + "é" * 90,
         "/a#b/c", "/api/v1/items/42?x=/1"]


def run_case(case):
    from telegram_archive import config
    from telegram_archive.core import observability as obs

    clock = {"now": STARTED}

    class Clock:
        @staticmethod
        def monotonic():
            return clock["now"]

    class FixedNow:
        value = None

        @classmethod
        def now(cls, tz=None):
            from datetime import datetime
            return datetime.fromisoformat(cls.value)

    saved = (obs.time, obs.context_snapshot, obs._caller, obs.datetime)
    obs.time, obs.context_snapshot, obs._caller, obs.datetime = Clock, (lambda: dict(CONTEXT)), (lambda: dict(CALLER)), FixedNow
    obs._MAX_RECENT = case.get("max_recent", config.DIAGNOSTICS_RECENT_EVENT_LIMIT)
    obs._MAX_ERRORS = case.get("max_errors", 100)
    obs._RECENT, obs._ERROR_RECENT = deque(maxlen=obs._MAX_RECENT), deque(maxlen=obs._MAX_ERRORS)
    for name in ("_LEVELS", "_EVENTS", "_COMPONENTS", "_ERROR_FINGERPRINTS", "_DUPLICATES", "_HTTP_BY_METHOD", "_HTTP_BY_STATUS", "_HTTP_BY_PATH"):
        setattr(obs, name, Counter())
    obs._LAST_EVENT = {}
    obs._HTTP_TOTAL = obs._HTTP_ERRORS = 0
    obs._HTTP_LATENCY_MS = deque(maxlen=1000)
    obs._STARTED = STARTED
    from datetime import datetime
    obs._HTTP_STARTED_AT = datetime.fromisoformat("2026-01-01T00:00:00+00:00")
    out = []
    try:
        for op in case["ops"]:
            clock["now"] = op.get("at", clock["now"])
            kind = op["op"]
            try:
                if kind == "ingest":
                    got = obs.ingest(op["item"])
                elif kind == "http":
                    obs.record_http_request(method=op["method"], path=op["path"], status=op["status"], duration_ms=op["ms"])
                    got = None
                elif kind == "snapshot":
                    got = obs.snapshot(recent_limit=op["recent_limit"], errors_limit=op["errors_limit"])
                elif kind == "recent":
                    got = obs.recent(op["limit"])
                elif kind == "health":
                    got = obs.diagnostic_health()
                elif kind == "http_snapshot":
                    got = obs.http_metrics_snapshot()
                else:
                    FixedNow.value = op["started_at"]
                    got = obs.reset_http_metrics()
                out.append(json.dumps(got))
            except Exception as exc:     # the Rust port answers an error where Python raises
                out.append(json.dumps({"raises": type(exc).__name__}))
    finally:
        obs.time, obs.context_snapshot, obs._caller, obs.datetime = saved
    return {"name": case["name"], "max_recent": case.get("max_recent", config.DIAGNOSTICS_RECENT_EVENT_LIMIT),
            "max_errors": case.get("max_errors", 100), "ops": json.dumps(case["ops"]), "answers": out}


def build() -> str:
    from telegram_archive import config
    from telegram_archive.core import observability as obs
    return json.dumps({
        "context": json.dumps(CONTEXT), "caller": json.dumps(CALLER), "started": STARTED,
        "dedup_window": config.DIAGNOSTICS_DEDUP_WINDOW_SECONDS, "incident_window": config.DIAGNOSTICS_INCIDENT_WINDOW_SECONDS,
        "cases": [run_case(c) for c in CASES],
        "traceparents": [[t, obs.parse_traceparent(t)] for t in TRACEPARENTS],
        "fingerprints": [[f, obs.error_fingerprint(**f)] for f in FINGERPRINTS],
        "paths": [[p, obs._normalize_http_path(p)] for p in PATHS],
    }, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_observability_vectors.py")
        print("up to date")
        return
    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
