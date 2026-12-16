"""Record the parts of `core/diagnostics.py` that turn evidence into reports, for `ax_diag::diagnostics`.

- `_redact_text` (the `<REDACTED>` rules for log lines) and `_safe` (secret-named fields of a value), on many inputs;
- `_tail_file` and `structured_event_tail`: event files written byte by byte into a temporary log folder (the current file and its
  rotated copies), read back with a limit; the answer, and how many lines were noted as unreadable;
- `correlation_summary` over lists of events, with the ledger's health fixed by the case;
- `ingest_browser_diagnostics` and `browser_diagnostics_snapshot`: a script of browser reports with the clock fixed.

Each answer is kept as its JSON text (the key order is what the evidence report reads), or as the exception's type. Files are kept as
hex. `crates/ax-diag/tests/diagnostics.rs` replays the cases.

    python tools/parity/gen_diagnostics_vectors.py            # rewrite the cases
    python tools/parity/gen_diagnostics_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import json
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-diag" / "tests" / "diagnostics_cases.json"

REDACT = [
    "", "plain line", "api_hash=abc123,next", "API-HASH : deadbeef rest", "apihash=x", "api_key=k1 api-key: k2", "ApI_KeY=\u212aey",
    "password=hunter2", "PASSWORD : hunter2, ok", "pa\u017f\u017fword=x", "token=abc.def", "TO\u212aEN: t", "token =", "token=,x",
    "Authorization: Bearer abc.def.ghi rest", "authorization:bearer   tok", "AUTHORIZATION : BEARER x", "authorization: basic x",
    "phone=+44 20 7946 0958, next", "phone: 0123-456", "phone=abc", "phone=+", "phone=++1", "phone=\u0663\u0664\u0665",
    "token=a\x1cb", "token=a\u00a0b", "password=x\ttoken=y", "\u0130api_key=x", "api_key\u2003=\u2003v",
    "ap\u0131_hash=x", "Ap\u0130-key: y", "authorization: bearertok", "phone=+1\x1c234", "phone=+1 2\x1f3",
    '{"message":"token=abc def","x":1}', '{"password":"hunter2"}', '{"m":"password: x"}',
]
SAFE = [
    None, 1, "token=abc", [1, {"password": "x"}], {"Password": 1, "MY_SECRET_KEY": {"a": 1}, "tokens": [], "api_hash": None, "apikey": 2,
    "api_key": 3, "phone_number": "+1", "Phone": "x", "nested": {"deeper": {"token": "t", "ok": "y"}}, "list": [{"secret": 1}, "s"]},
    {"\u0130token": 1, "\u0130PHONE": 2, "pass": 3, "passwords": 4}, {}, [], [[{"x": {"api_key": 1}}]],
]


def hexed(data: bytes) -> str:
    return data.hex()


def line(**item) -> bytes:
    return (json.dumps(item, separators=(",", ":")) + "\n").encode()


TAILS = [
    {"name": "no files", "files": {}, "limit": 500},
    {"name": "one file, sorted by time", "files": {"": line(ts="2027-01-02", event="b") + line(ts="2027-01-01", event="a") + line(event="no time") + line(ts=None, event="null time")}, "limit": 500},
    {"name": "rotated files are read too", "files": {
        "": b"".join(line(ts=f"2027-01-03T00:{i:02d}", n=i) for i in range(30)),
        ".1": b"".join(line(ts=f"2027-01-02T00:{i:02d}", n=i) for i in range(30)),
        ".2": b"".join(line(ts=f"2027-01-01T00:{i:02d}", n=i) for i in range(30)),
        ".6": line(ts="1999", n="beyond the backups"),
    }, "limit": 500},
    {"name": "a small limit takes at least twenty a file", "files": {
        "": b"".join(line(ts=f"2027-01-03T00:{i:02d}", n=i) for i in range(30)),
        ".1": b"".join(line(ts=f"2027-01-02T00:{i:02d}", n=i) for i in range(30)),
    }, "limit": 25},
    {"name": "limits at the edges", "files": {"": b"".join(line(ts=f"t{i:04d}") for i in range(50))}, "limit": 0},
    {"name": "a negative limit", "files": {"": b"".join(line(ts=f"t{i:04d}") for i in range(50))}, "limit": -7},
    {"name": "a limit over a thousand", "files": {"": b"".join(line(ts=f"t{i:05d}") for i in range(1100))}, "limit": 5000},
    {"name": "what is not a JSON object is skipped", "files": {"": b"\n".join([
        b"", b"   ", b"not json", b"[1,2]", b"3", b'"s"', b"null", b'{"ts":"a"}', b'{"ts":"b"', b'{"ts":"c"} trailing', b'{"ts":"d"}   ',
        b'  {"ts":"e"}', b"{}", b'{"ts":"f","ts":"g"}', b'{"a":1,"b":2,"a":3}',
    ]) + b"\n"}, "limit": 500},
    {"name": "bytes that are not UTF-8, and line breaks", "files": {"": b'{"ts":"a","m":"\xff\xfe"}\r\n{"ts":"b","m":"\xe2\x82"}\r{"ts":"c"}\x0b{"ts":"d","m":"x\xc3"}\n{"ts":"e"}\xe2\x80\xa8{"ts":"f"}'}, "limit": 500},
    {"name": "redaction runs before the line is read", "files": {"": b"\n".join([
        b'{"ts":"a","message":"token=abc def"}', b'{"ts":"b","message":"password: x"}', b'{"ts":"c","m":"Authorization: Bearer abc"}',
        b'{"ts":"d","m":"phone=+1 234"}', b'{"ts":"e","m":"api_key=XYZ,ok"}',
    ])}, "limit": 500},
    {"name": "times that are not text", "files": {"": b"\n".join([b'{"ts":3}', b'{"ts":"2"}', b'{"ts":true}', b'{"ts":[1]}', b'{"ts":0}', b'{"ts":""}', b'{"ts":1.5}', b'{"ts":{"a":1}}'])}, "limit": 500},
    {"name": "numbers", "files": {"": b"\n".join([b'{"ts":"a","n":1.0}', b'{"ts":"c","n":-0.0}', b'{"ts":"d","n":1e5}', b'{"ts":"e","n":123456789012345678}',
                                                  b'{"ts":"f","n":0.1}', b'{"ts":"g","n":1.7976931348623157e308}', b'{"ts":"h","n":5e-324}', b'{"ts":"i","u":"\\u00e9\\ud83d\\ude00"}'])}, "limit": 500},
    {"name": "a folder where a file should be", "files": {"": None}, "limit": 500},
]
# lines Python's json reads and serde does not: the Rust side answers that it is not sure
UNSURE_TAILS = [
    {"name": "NaN", "files": {"": b'{"ts":"a","n":NaN}\n'}, "limit": 500},
    {"name": "Infinity", "files": {"": b'{"ts":"a","n":-Infinity}\n'}, "limit": 500},
    {"name": "a lone surrogate", "files": {"": b'{"ts":"a","n":"\\ud800"}\n'}, "limit": 500},
    {"name": "deep nesting", "files": {"": b'{"ts":"a","n":' + b"[" * 200 + b"]" * 200 + b"}\n"}, "limit": 500},
    {"name": "a huge integer", "files": {"": b'{"ts":"a","n":123456789012345678901234567890}\n'}, "limit": 500},
    {"name": "a float too large", "files": {"": b'{"ts":"a","n":1e400}\n'}, "limit": 500},
    {"name": "an integer below the 64-bit range", "files": {"": b'{"ts":"a","n":-9999999999999999999}\n'}, "limit": 500},
    {"name": "minus zero, an integer", "files": {"": b'{"ts":"a","n":-0}\n'}, "limit": 500},
]
FILE_TAILS = [
    {"name": "a log file", "data": b"one\ntwo\r\nthree\rfour token=abc\n\nfive", "limit": 3},
    {"name": "limit zero", "data": b"a\nb\nc", "limit": 0},
    {"name": "limit over a thousand", "data": b"\n".join(str(i).encode() for i in range(1200)), "limit": 9999},
    {"name": "empty", "data": b"", "limit": 10},
    {"name": "not UTF-8", "data": b"ok\n\xff\xfe\xfd\n\xf0\x9f\x98\nend\xc0\xaf", "limit": 10},
    {"name": "missing", "data": None, "limit": 10},
]

HEALTH = {"state": "DEGRADED", "recent_failures": 2, "recent_degraded": 0, "recent_fatal": 0}
E1 = {"type": "ValueError", "fingerprint": "fp1"}
CORRELATIONS = [
    {"name": "nothing", "events": [], "cli": None},
    {"name": "ids counted from the event or its context", "events": [
        {"ts": "2027-01-01T00:00:01", "level": "INFO", "event": "start", "launch_id": "L1", "request_id": "r1", "trace_id": "t1", "operation": "op1", "job_id": "j1"},
        {"ts": "2027-01-01T00:00:02", "level": "INFO", "event": "next", "context": {"launch_id": "L1", "request_id": "r2", "trace_id": "-", "operation_id": "op2", "job_id": None}},
        {"ts": "2027-01-01T00:00:03", "level": "WARN", "event": "x", "launch_id": "-", "request_id": "", "context": {"launch_id": "L2"}},
        {"ts": "2027-01-01T00:00:04", "level": "INFO", "event": "y", "job_id": 7, "operation": 0, "context": {"operation_id": "op0"}},
    ], "cli": ["a", "b"]},
    {"name": "errors and incidents", "events": [
        {"ts": "2027-01-01T00:00:05", "level": "ERROR", "event": "boom", "message": "bad", "error": E1, "launch_id": "L1"},
        {"ts": "2027-01-01T00:00:01", "level": "ERROR", "event": "boom", "message": "bad first", "error": E1, "context": {"launch_id": "L0"}},
        {"ts": "2027-01-01T00:00:03", "level": "INFO", "event": "slow", "outcome": "degraded", "message": "slow one"},
        {"ts": "2027-01-01T00:00:04", "level": "critical", "event": "crash", "severity": "S1", "outcome": "FATAL", "error": {"type": "OSError"}},
        {"ts": "2027-01-01T00:00:06", "level": "INFO", "event": "ok", "error": {"fingerprint": "-", "type": "X"}},
        {"ts": None, "level": "ERROR", "event": None},
        {"level": "ERROR", "event": "boom", "error": {"fingerprint": "fp1"}},
        {"ts": "2027-01-01T00:00:07", "level": "INFO", "event": "e", "error": "not a dict but INFO"},
    ], "cli": []},
    {"name": "the timeline stops at eighty, the errors keep the last fifty", "events": [
        {"ts": f"2027-01-01T00:{i // 60:02d}:{i % 60:02d}", "level": "ERROR", "event": f"e{i % 30}", "error": {"fingerprint": f"fp{i % 25}"}} for i in range(120)
    ], "cli": ["x"] * 3},
    {"name": "a context that is not a dict", "events": [{"ts": "a", "context": "ctx"}], "cli": None},
    {"name": "a context that is not a dict, not read", "events": [{"ts": "a", "launch_id": "L", "request_id": "r", "trace_id": "t", "operation": "o", "job_id": "j", "context": "ctx"}], "cli": None},
    {"name": "an empty context that is not a dict", "events": [{"ts": "a", "context": ""}, {"ts": "b", "context": []}, {"ts": "c", "context": 0}], "cli": None},
    {"name": "an error that is not a dict", "events": [{"ts": "a", "level": "ERROR", "event": "x", "error": "boom"}], "cli": None},
    {"name": "an incident's context that is not a dict", "events": [{"ts": "a", "level": "ERROR", "event": "x", "launch_id": "L", "context": ["c"]}], "cli": None},
    {"name": "an incident's context that is not a dict, read", "events": [{"ts": "a", "level": "ERROR", "event": "x", "request_id": "r", "trace_id": "t", "operation": "o", "job_id": "j", "context": ["c"]}], "cli": None},
]

T = ["2027-01-01T00:00:00+00:00", "2027-01-01T00:00:01+00:00", "2027-01-01T00:00:02+00:00"]
BROWSER = [
    {"session_id": "", "snapshot": {"a": 1}},
    {"session_id": None, "snapshot": {"a": 1}},
    {"session_id": "-", "snapshot": {"a": 1}},
    {"session_id": "s1", "snapshot": {"page": "/", "token": "t"}, "resources": [{"name": f"r{i}"} for i in range(45)], "events": [{"type": "browser.longtask"}, {"type": "x"}, "not a dict"]},
    {"session_id": "s1", "snapshot": None, "resources": [{"name": f"q{i}"} for i in range(70)], "events": [{"type": "browser.longtask"}] * 50},
    {"session_id": "s1", "resources": {"not": "a list"}, "events": "not a list"},
    {"session_id": "x" * 100, "snapshot": {"k": [1, 2]}},
    {"session_id": 12345, "events": []},
    {"session_id": "token-session", "snapshot": {}},
    *({"session_id": f"later{i}", "resources": [], "events": [{"type": "browser.longtask", "secret": 1}]} for i in range(8)),
    {"session_id": "s1", "snapshot": {"back": True}},
    *({"session_id": "s1", "resources": [{"name": f"z{n}-{i}"} for i in range(70)], "events": [{"n": f"{n}-{i}"} for i in range(70)]} for n in range(3)),
    {"session_id": "s1", "resources": [], "events": []},
]


def run_tail(case, tmp: Path):
    from telegram_archive import config
    from telegram_archive.core import diagnostics as dg, swallowed
    folder = tmp / case["name"].replace(" ", "_").replace(",", "")
    folder.mkdir()
    for suffix, data in case["files"].items():
        p = folder / f"system_events.jsonl{suffix}"
        if data is None:
            p.mkdir()
        else:
            p.write_bytes(data)
    saved = config.LOG_DIR
    config.LOG_DIR = folder
    swallowed.reset()
    try:
        got = dg.structured_event_tail(case["limit"])
        noted = sum(s["count"] for s in swallowed.snapshot(50) if s["where"] == "diagnostics.structured_event_tail")
    finally:
        config.LOG_DIR = saved
        swallowed.reset()
    return {"name": case["name"], "files": {k: (None if v is None else hexed(v)) for k, v in case["files"].items()}, "limit": case["limit"],
            "backups": config.DIAGNOSTICS_EVENT_BACKUPS, "events": json.dumps(got), "noted": noted}


def run_file_tail(case, tmp: Path):
    from telegram_archive.core import diagnostics as dg
    p = tmp / ("file_" + case["name"].replace(" ", "_"))
    if case["data"] is not None:
        p.write_bytes(case["data"])
    return {"name": case["name"], "data": None if case["data"] is None else hexed(case["data"]), "limit": case["limit"], "lines": dg._tail_file(p, case["limit"])}


def run_correlation(case):
    from telegram_archive.core import diagnostics as dg, observability as obs
    saved = obs.diagnostic_health
    obs.diagnostic_health = lambda: dict(HEALTH)
    try:
        answer = json.dumps(dg.correlation_summary(case["events"], case["cli"]))
    except Exception as exc:   # noqa: BLE001 - the type is what is recorded
        answer = {"raises": type(exc).__name__}
    finally:
        obs.diagnostic_health = saved
    return {"name": case["name"], "events": json.dumps(case["events"]), "cli": None if case["cli"] is None else len(case["cli"]), "answer": answer}


def run_browser():
    from telegram_archive import config
    from telegram_archive.core import diagnostics as dg
    saved_state = json.loads(json.dumps(dg._BROWSER_STATE))
    saved_now = config.now_iso
    out = []
    try:
        for i, op in enumerate(BROWSER):
            config.now_iso = lambda i=i: T[i % 3]
            dg.ingest_browser_diagnostics(**op)
            out.append(json.dumps(dg.browser_diagnostics_snapshot()))
    finally:
        config.now_iso = saved_now
        dg._BROWSER_STATE.clear()
        dg._BROWSER_STATE.update(saved_state)
    return {"ops": json.dumps(BROWSER), "times": T, "max_resources": config.BROWSER_DIAGNOSTICS_MAX_RESOURCES, "snapshots": out}


def build() -> str:
    from telegram_archive import config
    from telegram_archive.core import diagnostics as dg
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        tails = [run_tail(c, tmp) for c in TAILS]
        unsure = [run_tail(c, tmp) for c in UNSURE_TAILS]
        file_tails = [run_file_tail(c, tmp) for c in FILE_TAILS]
    data = {
        "redact": [[t, dg._redact_text(t)] for t in REDACT],
        "safe": [[json.dumps(v), json.dumps(dg._safe(v))] for v in SAFE],
        "tails": tails, "unsure_tails": unsure, "file_tails": file_tails,
        "health": json.dumps(HEALTH), "incident_window": config.DIAGNOSTICS_INCIDENT_WINDOW_SECONDS,
        "correlations": [run_correlation(c) for c in CORRELATIONS],
        "browser": run_browser(),
    }
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_diagnostics_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
