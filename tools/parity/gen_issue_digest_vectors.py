"""Record `core/issue_digest.py` (the ranked issue list made by rules from the log, the failed jobs and the ignored errors) for
`ax_diag::issue_digest`.

Each case gives the log events, the failed jobs, the ignored-error snapshot, the clock and the mode, and records what `build` returns
(as JSON text: the key order is what the AI page and the text read) and what `as_text` makes of it. The failed jobs are read through a
small stand-in database; in SFW the case says which of them belong to the other mode (`job_mode.split_by_mode` is replaced by that).
`crates/ax-diag/tests/issue_digest.rs` replays the cases.

    python tools/parity/gen_issue_digest_vectors.py            # rewrite the cases
    python tools/parity/gen_issue_digest_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import json
import sqlite3
import sys
from contextlib import contextmanager
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-diag" / "tests" / "issue_digest_cases.json"

NOW = 1_800_000_000.0     # 2027-01-15T08:00:00Z
WORDS = [a + b for a in ("alpha", "bravo", "delta", "kilo", "lima") for b in ("one", "two", "six", "ten", "zero")]


def ev(level, message, at="2027-01-15T07:59:00+00:00", key="created_at", **more):
    return {"level": level, "message": message, key: at, **more}


def job(job_type, error, updated_at="2027-01-15T07:00:00+00:00", other=False):
    return {"job_type": job_type, "error": error, "updated_at": updated_at, "other": other}


def ign(where, error, message, count, last=NOW - 30):
    return {"where": where, "error": error, "message": message, "count": count, "first": last - 100, "last": last}


SIGNATURE_LINES = [
    "FloodWait: a wait of 33 seconds is required", "flood wait 10", "AuthKeyUnregistered", "Session revoked by the server", "not logged in",
    "Connection reset by peer", "TimeoutError while talking to telegram", "network is unreachable", "No space left on device", "errno 28",
    "database is locked", "sqlite3.OperationalError: database is busy", "Permission denied: '/x'", "WinError 5 access", "WinError 50 ok",
    "ffmpeg not found", "ffprobe is missing", "ffmpeg exited with code 1", "cublas64_12.dll not found", "CUDA error: out of memory",
    "Live captions failed", "speech model missing", "Invalid API key", "HTTP 401 from tmdb", "does not recognise this key",
    "unauthorized for stashdb", "HTTP 429", "rate limit reached", "tmdb timed out", "omdb http 503", "Local folder scan failed",
    "folder identification failed", "updates: check failed", "address already in use", "port 8080 is in use", "MemoryError", "cannot allocate memory",
    "FLOODWAIT", "Database Is Locked", "\u212aelvin flood wait", "ſession revoked", "İnvalid api key", "ınvalid api key", "WinError 5²",
    "WinError 5_x", "WinError 5\u0301", "a wait of ٣ seconds", "port ٣ in use", "http 5٣٣ tmdb",
]
NORM_LINES = [
    r"Could not read C:\Users\a\clip1.mp4 at byte 1000", "Could not read /media/x/y/clip2.mp4 at byte 2000", "id 0xDEADbeef and abcdef0123 and ABCDEF01",
    "Number ٣٤ and ² and 12", "Tabs\tand\nnew\x1clines   here  ", "x" * 300, "/single", "a/b", "/a/b", "/é/ü/clip.mp4", "path /a/b-c/d.e_f/g done",
    "Weird ‿ and _ joined/a‿b/c", "Ünïcode Title Here!", "--Leading and trailing--", "", "   ", "😀 emoji line", "c:\\x", r"D:\dir with space\f.txt",
    "id deadbeef", "dead beef", "0x", "0xg", "abc1234", "abcd1234", "read C:\\a\x1cb failed", "y" * 139 + "a", "y" * 139 + "b",
]


TIMES = [
    None, "", 0, 1, True, False, 1234567, 12345678, 1.5, 1800000000.0, [], {}, "garbage!!", "12345", "123456", "2027-01", "2027011", "2027W02", "2027-W02",
    "2027-W02-3", "2027W023", "20270114", "20270114T080000", "2027-01-14", "2027-01-14T", "2027-01-14T08", "2027-01-14T08:00", "2027-01-14 08:00",
    "2027-01-14x08:00:00", "2027-01-14T08:00:00", "2027-01-14T08:00:00Z", "2027-01-14T08:00:00+05:00", "2027-01-14T08:00:00-05:30", "2027-01-14T08:00:00+0500",
    "2027-01-14T08:00:00+05", "2027-01-14T08:00:00+05:00:30", "2027-01-14T08:00:00.1", "2027-01-14T08:00:00.123", "2027-01-14T08:00:00.123456",
    "2027-01-14T08:00:00.1234567", "2027-01-14T08:00:00,5", "2027-01-14T08:00:00.999999Z", "2027-01-14T0800", "2027-01-14T080000", "2027-01-14T24:00:00",
    "2027-01-14T25:00:00", "2027-01-14T23:60:00", "2027-01-14T23:59:60", "2027-00-14", "2027-13-14", "2027-01-00", "2027-01-32", "2027-02-29", "2028-02-29",
    "2100-02-29", "2000-02-29", "0000-01-01", "0001-01-01", "1969-12-31T23:59:59", "1970-01-01T00:00:00", "9999-12-31T23:59:59", "２０２７-01-14",
    "2027-01-14T08:00:00 ", " 2027-01-14", "2027/01/14", "2027-1-14", "abcd-01-14", "2027-01-14T08:00:00ZZ", "2027-01-14Té08:00", "2027-01-14T08:00:00+24:00",
    "2027-01-14T08:00:00+23:59", "2027-01-14T08:00:00+05:99", "2027-01-14T08:00:00.", "2027-01-14T08:00:00.5+00:00",
]


def times():
    from telegram_archive.core import issue_digest as dg
    return [[v, dg._ts(v)] for v in TIMES]


def cases():
    out = []
    out.append({"name": "named problems, worst first", "events": [ev("WARN", s, at=f"2027-01-15T07:{i % 60:02d}:00+00:00") for i, s in enumerate(SIGNATURE_LINES)], "limit": 100})
    out.append({"name": "unknown lines group by what they say", "events": [ev(lv, s) for lv in ("ERROR", "WARN") for s in NORM_LINES], "limit": 100})
    out.append({"name": "levels and what is skipped", "events": [
        ev("INFO", "Started"), ev("info", "ffmpeg not found"), ev("DEBUG", "database is locked"), ev("INFO", "FloodWait 3"),       # a high signature counts at any level
        ev("warning", "Slow"), ev("Critical", "Boom"), ev("FATAL", "Dead"), ev("", "No level, no space left"), ev(None, "x"), ev("WARNING", None),
        ev("ERROR", 12), ev(3, "level three"), ev("success", "fine"),
    ], "limit": 8})
    out.append({"name": "counts, two lines of evidence, first and last seen", "events": [
        ev("WARN", f"FloodWait: a wait of {n} seconds is required", at=f"2027-01-15T0{n % 8}:00:00Z") for n in (10, 20, 30, 40, 50)
    ] + [ev("WARN", "FloodWait: a wait of 10 seconds is required", at="2027-01-15T06:00:00")] + [ev("ERROR", "same", at="")] * 3, "limit": 8})
    out.append({"name": "times", "events": [
        ev("ERROR", WORDS[1], at="2027-01-14T08:00:00+05:00"), ev("ERROR", WORDS[2], at="2027-01-14T08:00:00.123456"), ev("ERROR", WORDS[3], at="2027-01-14"),
        ev("ERROR", WORDS[4], at="2027-01-14 08:00"), ev("ERROR", WORDS[5], at="2027-01-14T08:00:00.5-03:00"), ev("ERROR", WORDS[6], at="garbage!!"),
        ev("ERROR", WORDS[7], at="2027-13-14T08:00:00"), ev("ERROR", WORDS[8], at="2027-02-30"), ev("ERROR", WORDS[9], at=None), ev("ERROR", WORDS[10], at=0),
        ev("ERROR", WORDS[11], at="", ts="2027-01-10T00:00:00Z"), ev("ERROR", WORDS[12], key="ts", at="2027-01-09T00:00:00Z"), ev("ERROR", WORDS[13], at="2027-01-15T07:59:59.999Z"),
        ev("ERROR", WORDS[14], at="2025-01-15T07:59:59Z"), ev("ERROR", WORDS[15], at="2027-01-15T08:30:00Z"), ev("ERROR", WORDS[16], at="1970-01-01T00:00:00Z"),
        ev("ERROR", WORDS[17], at="2027-01-15T07:00:00"), ev("ERROR", WORDS[18], at="2027-01-14T23:59:60"), ev("ERROR", WORDS[19], at="12345"), ev("ERROR", WORDS[20], at=1234567),
    ], "limit": 30})
    out.append({"name": "ago", "events": [ev("ERROR", "no time", at=None),
        ev("ERROR", "just under a minute", at="2027-01-15T07:59:01Z"), ev("ERROR", "a minute", at="2027-01-15T07:59:00Z"), ev("ERROR", "just under an hour", at="2027-01-15T07:00:01Z"),
        ev("ERROR", "an hour", at="2027-01-15T07:00:00Z"), ev("ERROR", "just under a day", at="2027-01-14T08:00:01Z"), ev("ERROR", "a day", at="2027-01-14T08:00:00Z"),
        ev("ERROR", "future", at="2027-01-16T08:00:00Z"), ev("ERROR", "half a second after 1970", at="1970-01-01T00:00:00.5Z"),
    ], "limit": 30, "now": NOW + 0.75})
    out.append({"name": "failed jobs", "events": [], "jobs": [
        job("UPLOAD_LOCAL", "No space left on device"), job("METADATA_SYNC", None), job("METADATA_SYNC", "boom one", "2027-01-15T06:00:00"),
        job("METADATA_SYNC", "boom two"), job(None, ""), job("TELEGRAM_TRANSFER", "FloodWait 30", ""), job("Ünï", "x\ny"),
    ], "limit": 20})
    out.append({"name": "ignored errors", "events": [], "ignored": [
        ign("routes_media.cover", "KeyError", "'x'", 30), ign("a.b", "ValueError", "bad /media/Adult/clip.mp4", 3), ign("too.few", "E", "m", 2),
        ign("Mixed Case.Where-1", "OSError", "", 25), ign("x" * 50, "E", "m" * 300, 24, last=NOW - 4000), ign("dup", "E", "first", 5), ign("round.up", "E", "m", 4, last=NOW - 0.0000004),
    ], "events_extra": [], "limit": 20})
    out.append({"name": "an ignored error and a log line in one issue", "events": [ev("WARN", "FloodWait 5")], "ignored": [ign("w", "E", "m", 40)], "limit": 8})
    out.append({"name": "secrets are hidden in the evidence", "events": [ev("ERROR", "Request failed with token=" + "sk-" + "abcdef1234567890" * 2 + " for api_key=" + "ABCDEFGH" + "12345678"),
                                                                       ev("ERROR", "Bearer abc.def.ghi failed\nsecond line " + "y" * 200)], "limit": 8})
    out.append({"name": "the limit", "events": [ev("ERROR", f"Different failure {chr(97 + n)} here") for n in range(12)], "limit": 3})
    out.append({"name": "a negative limit", "events": [ev("ERROR", f"Different failure {chr(97 + n)} here") for n in range(5)], "limit": -2})
    out.append({"name": "nothing wrong", "events": [ev("INFO", "Started")], "limit": 8})
    sfw = {"events": [ev("WARN", "Could not read /media/Adult/secret.mp4"), ev("WARN", "Second warning about /media/Adult/other.mp4"), ev("ERROR", "ffmpeg failed on Adult/secret.mp4"), ev("ERROR", "Another secret.mp4 error")],
           "jobs": [job("TELEGRAM_TRANSFER", "Copy failed for Adult/secret.mp4", other=True), job("METADATA_SYNC", "boom on Films/clip.mp4"), job("UPLOAD_LOCAL", "No space left on device")],
           "ignored": [ign("w.x", "OSError", "/media/Adult/secret.mp4", 30)], "limit": 8}
    out.append({"name": "SFW", "sfw": True, **sfw})
    out.append({"name": "the same in NSFW", "sfw": False, **sfw})
    out.append({"name": "SFW with nothing", "sfw": True, "events": [], "limit": 8})
    return out


class _Db:
    """What `build` reads: the newest log events and the failed jobs."""

    def __init__(self, events, jobs):
        self.events = events
        self.conn = sqlite3.connect(":memory:")
        self.conn.row_factory = sqlite3.Row
        self.conn.execute("CREATE TABLE jobs(id INTEGER PRIMARY KEY, job_type TEXT, status TEXT, error TEXT, updated_at TEXT, source_channel TEXT, destination_channel TEXT, detail TEXT)")
        # the query orders by updated_at DESC: the case lists them in that order, and equal times keep it (rowid)
        for i, j in enumerate(jobs):
            self.conn.execute("INSERT INTO jobs(id,job_type,status,error,updated_at,source_channel,destination_channel,detail) VALUES(?,?,'FAILED',?,?,?,'','{}')",
                              (i + 1, j["job_type"], j["error"], j["updated_at"], "other" if j["other"] else "mine"))

    def recent_events(self, limit):
        return list(self.events)[-limit:]

    @contextmanager
    def reading(self):
        yield self.conn


def run(case):
    from telegram_archive.core import issue_digest as dg, swallowed
    jobs = case.get("jobs", [])
    db = _Db(case["events"], jobs)
    saved = dg._job_mode.split_by_mode
    dg._job_mode.split_by_mode = lambda _db, rows, _mode: ([r for r in rows if r["source_channel"] != "other"], [r for r in rows if r["source_channel"] == "other"])
    swallowed.reset()
    for i, s in enumerate(case.get("ignored", [])):
        swallowed._seen[(s["where"], f"{s['error']}#{i}")] = dict(s)
    try:
        ignored = swallowed.snapshot(20)
        digest = dg.build(db, limit=case["limit"], now=case.get("now", NOW), sfw=case.get("sfw", False))
        text = dg.as_text(digest)
    finally:
        dg._job_mode.split_by_mode = saved
        swallowed.reset()
    # what the Rust function is given: the failed jobs as read (by updated_at, newest first), with the other mode's marked
    rows = db.conn.execute("SELECT job_type, error, updated_at, source_channel FROM jobs WHERE status='FAILED' ORDER BY updated_at DESC LIMIT 40").fetchall()
    return {"name": case["name"], "events": json.dumps(case["events"]), "jobs": [[r["job_type"], r["error"], r["updated_at"], r["source_channel"] == "other"] for r in rows],
            "ignored": json.dumps(ignored), "limit": case["limit"], "now": case.get("now", NOW), "sfw": case.get("sfw", False),
            "digest": json.dumps(digest), "text": text}


def build() -> str:
    from telegram_archive.core import issue_digest as dg
    return json.dumps({"signatures": [list(s) for s in dg.SIGNATURES], "cases": [run(c) for c in cases()], "times": times()}, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_issue_digest_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
