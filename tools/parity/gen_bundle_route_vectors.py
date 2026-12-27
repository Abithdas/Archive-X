"""Record what goes into the support bundle and its download for `ax_diag::log_bundle`: `system_text` and `collect_extras`
(`core/log_bundle.py`), and the route `GET /api/diagnostics/logs.zip` (`web/routes_tags_logs.py`).

`system` cases run the real `system_text` with the facts it reads patched (the clock, the platform, the disk, the memory, ffmpeg).
`extras` cases run the real `collect_extras` with each read patched to the case's value, or to raise; the parts are recorded in order
as JSON text. `route` cases drive the real route through `build_router`, with the bundle's making patched to write a small file or to
raise, and from this PC or not. `crates/ax-diag/tests/bundle_route.rs` replays each case. (The zip itself is recorded by
`gen_log_bundle_vectors.py`.)

    python tools/parity/gen_bundle_route_vectors.py            # rewrite the cases
    python tools/parity/gen_bundle_route_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import copy
import json
import os
import subprocess
import sys
import tempfile
import types
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-diag" / "tests" / "bundle_route_cases.json"
NOW = "2027-01-15T08:12:45+05:30"

FACTS = {"app_version": "30.1.0", "app_commit": "abc1234", "platform": "Windows-11-10.0.26100-SP0", "machine": "AMD64",
         "version": "3.12.7 (tags/v3.12.7:0b05ead, Oct  1 2024) [MSC v.1941 64 bit (AMD64)]", "executable": r"C:\Archive X\python.exe",
         "cpu": 16, "data": r"C:\Users\me\AppData\Roaming\Archive X", "log": r"C:\Users\me\AppData\Roaming\Archive X\logs",
         "disk": [512_110_190_592, 101_000_000_000, 150_049_999_999], "memory": [8_250_000_000, 34_359_738_368],
         "ffmpeg": r"C:\ffmpeg\bin\ffmpeg.exe", "ffmpeg_out": "ffmpeg version 7.1-full_build Copyright (c) 2000-2024\nbuilt with gcc\n"}


def system(name, **change):
    facts = dict(copy.deepcopy(FACTS), **change)
    return {"kind": "system", "name": name, "facts": facts}


SYSTEM = [
    system("every fact"),
    system("no commit", app_commit=""),
    system("no version or folders", app_version=None, data=None, log=None),
    system("no cpu count", cpu=None),
    system("the disk cannot be read", disk=None),
    system("no psutil", memory=None),
    system("memory that cannot be read", memory="raises"),
    system("no ffmpeg", ffmpeg=None),
    system("an empty ffmpeg path", ffmpeg=""),
    system("ffmpeg writes nothing", ffmpeg_out=""),
    system("ffmpeg writes only a newline", ffmpeg_out="\n"),
    system("ffmpeg's first line ends with a carriage return", ffmpeg_out="ffmpeg version 6\rsecond\n"),
    system("ffmpeg's first line ends at a line separator", ffmpeg_out="ffmpeg version 5\u2028rest"),
    system("ffmpeg cannot be run", ffmpeg_out="raises:FileNotFoundError"),
    system("ffmpeg takes too long", ffmpeg_out="raises:TimeoutExpired"),
    system("halves round to even", disk=[2_250_000_000, 0, 50_000_000], memory=[150_000_000, 250_000_000]),
    system("an empty disk", disk=[0, 0, 0]),
]

BASE = {
    "environ": {"ARCHIVE_X_PORT": "8899", "ARCHIVE_X_API_KEY": "k", "PATH": "/bin", "OS": "Windows_NT", "TELEGRAM_ARCHIVE_SESSION": "s"},
    "ignored": [{"where": "a.b", "count": 3, "message": "token=abc"}],
    "browser": {"sessions": {"s": {"events": [1, 2]}}, "z": 1, "a": 2},
    "recent": [{"event": "x", "limit": None}],
    "route_usage": {"routes": {"/b": 2, "/a": 1}},
    "database": {"size": 10, "ok": True},
    "report": "the report text\n",
    "rows": [{"level": "INFO", "message": "newest", "created_at": "2026-01-02"}, {"level": "WARN", "message": "older", "created_at": None},
             {"level": None, "message": 5, "created_at": 7}],
    "raises": [], "no_report": False,
}


def extras(name, **change):
    world = dict(copy.deepcopy(BASE), **change)
    return {"kind": "extras", "name": name, "world": world}


EXTRAS = [
    extras("every part"),
    extras("no report asked for", no_report=True),
    extras("no events", rows=[]),
    extras("an empty environment", environ={}),
    extras("the system facts fail", raises=["system"]),
    extras("the browser fails", raises=["browser"]),
    extras("the recent events fail", raises=["recent"]),
    extras("every read fails", raises=["system", "ignored", "browser", "recent", "route_usage", "database", "report", "events"]),
    extras("the report times out", raises=["report_timeout"]),
    extras("a text part and a list", ignored=[], database="already text"),
]

ROUTES = [
    {"name": "the bundle as a download", "save": "0", "client": "testclient", "outcome": "done"},
    {"name": "the bundle by default", "save": None, "client": "testclient", "outcome": "done"},
    {"name": "the bundle saved from this PC", "save": "1", "client": "127.0.0.1", "outcome": "done"},
    {"name": "the bundle saved from this PC over IPv6", "save": "2", "client": "::1", "outcome": "done"},
    {"name": "the bundle saved from this PC by name", "save": "-1", "client": "localhost", "outcome": "done"},
    {"name": "saving from another PC", "save": "1", "client": "192.168.1.5", "outcome": "done"},
    {"name": "saving from a name that only starts like this PC", "save": "1", "client": "127.0.0.10", "outcome": "done"},
    {"name": "a download from another PC", "save": "0", "client": "192.168.1.5", "outcome": "done"},
    {"name": "the bundle fails", "save": "0", "client": "testclient", "outcome": "raise"},
    {"name": "the bundle fails while saving", "save": "1", "client": "127.0.0.1", "outcome": "raise"},
    {"name": "the bundle times out", "save": "0", "client": "testclient", "outcome": "timeout"},
    {"name": "the bundle in SFW", "save": "1", "client": "192.168.1.5", "outcome": "done", "mode": "sfw"},
    {"name": "the report made for the bundle", "save": "0", "client": "testclient", "outcome": "report"},
    {"name": "the report for the bundle times out", "save": "0", "client": "testclient", "outcome": "report_timeout"},
]


def run_system(spec):
    from telegram_archive.core import log_bundle
    f = spec["facts"]
    cfg = types.SimpleNamespace(APP_COMMIT=f["app_commit"])
    if f["app_version"] is not None:
        cfg.APP_VERSION = f["app_version"]
    if f["data"] is not None:
        cfg.USER_DATA_DIR = f["data"]
    if f["log"] is not None:
        cfg.LOG_DIR = f["log"]

    class Now:
        @staticmethod
        def now():
            class Aware:
                def astimezone(self):
                    return self

                def isoformat(self, timespec):
                    assert timespec == "seconds"
                    return NOW
            return Aware()

    def disk_usage(path):
        if f["disk"] is None:
            raise OSError("no disk")
        return tuple(f["disk"])

    psutil = types.ModuleType("psutil")
    if f["memory"] == "raises":
        def virtual_memory():
            raise RuntimeError("no memory")
        psutil.virtual_memory = virtual_memory
    elif f["memory"] is not None:
        psutil.virtual_memory = lambda: types.SimpleNamespace(available=f["memory"][0], total=f["memory"][1])

    def run(args, **kw):
        out = f["ffmpeg_out"]
        if out == "raises:FileNotFoundError":
            raise FileNotFoundError(2, "missing")
        if out == "raises:TimeoutExpired":
            raise subprocess.TimeoutExpired(args, 8)
        return types.SimpleNamespace(stdout=out)

    fake_sys = types.SimpleNamespace(version=f["version"], executable=f["executable"])
    modules = {"psutil": psutil} if f["memory"] is not None else {"psutil": None}
    with mock.patch.object(log_bundle, "datetime", Now), mock.patch("platform.platform", lambda: f["platform"]), \
            mock.patch("platform.machine", lambda: f["machine"]), mock.patch.object(log_bundle, "sys", fake_sys), \
            mock.patch("os.cpu_count", lambda: f["cpu"]), mock.patch("shutil.disk_usage", disk_usage), \
            mock.patch("subprocess.run", run), mock.patch.dict(sys.modules, modules):
        text = log_bundle.system_text(cfg, f["ffmpeg"])
    runtime = f"{f['version'].split()[0]}  {f['executable']}"
    return {**spec, "runtime": runtime, "time": NOW, "text": text}


def run_extras(spec):
    from telegram_archive.core import diagnostics, log_bundle, route_usage, swallowed, db_maintenance
    w = spec["world"]

    def maybe(read, value):
        if read in w["raises"]:
            raise RuntimeError(f"{read} broke")
        return copy.deepcopy(value)

    class Usage:
        def __init__(self, path):
            self.path = path

        def snapshot(self):
            return maybe("route_usage", w["route_usage"])

    class Reading:
        def __enter__(self):
            if "events" in w["raises"]:
                raise RuntimeError("events broke")
            rows = copy.deepcopy(w["rows"])
            return types.SimpleNamespace(execute=lambda sql: types.SimpleNamespace(fetchall=lambda: rows))

        def __exit__(self, *a):
            return False
    db = types.SimpleNamespace(reading=Reading)
    asked = []

    def recent(limit=100):
        asked.append(["recent", limit])
        return maybe("recent", w["recent"])

    def ignored(limit=50):
        asked.append(["ignored", limit])
        return maybe("ignored", w["ignored"])

    def report():
        if "report_timeout" in w["raises"]:
            raise TimeoutError("the diagnostic report took longer than 25 s and was left out")
        return maybe("report", w["report"])

    real_system = log_bundle.system_text

    def system_text(config, ffmpeg):
        if "system" in w["raises"]:
            raise RuntimeError("system broke")
        return "system facts\n"

    class Now:
        @staticmethod
        def now():
            return types.SimpleNamespace(astimezone=lambda: types.SimpleNamespace(isoformat=lambda timespec: NOW))
    cfg = types.SimpleNamespace(LOG_DIR=Path("/logs"))
    with mock.patch.object(log_bundle, "system_text", system_text), mock.patch.object(log_bundle, "datetime", Now), \
            mock.patch.dict(os.environ, w["environ"], clear=True), mock.patch.object(swallowed, "snapshot", ignored), \
            mock.patch.object(diagnostics, "browser_diagnostics_snapshot", lambda: maybe("browser", w["browser"])), \
            mock.patch.object(diagnostics, "recent_structured_events", recent), mock.patch.object(route_usage, "RouteUsage", Usage), \
            mock.patch.object(db_maintenance, "health_snapshot", lambda d: maybe("database", w["database"])):
        got = log_bundle.collect_extras(config=cfg, db=db, report=None if w["no_report"] else report, ffmpeg=None)
    assert log_bundle.system_text is real_system
    return {"kind": "extras", "name": spec["name"], "world": json.dumps(w), "now": NOW, "asked": asked, "extras": json.dumps(list(got.items()))}


def run_route(spec):
    from fastapi import FastAPI
    from fastapi.testclient import TestClient

    from telegram_archive import config
    from telegram_archive.ai import ai_evidence
    from telegram_archive.core import content_mode, diagnostics, log_bundle
    from telegram_archive.core.database import Database
    from telegram_archive.playback import media_tools
    from telegram_archive.web import routes

    tmp = tempfile.TemporaryDirectory()
    base = Path(tmp.name)
    downloads, temp = base / "Downloads", base / "archive-x-logs-1"
    downloads.mkdir()
    db = Database(base / "s.db")
    content_mode.set_mode(db, spec.get("mode", "nsfw"))
    calls = []

    def mkdtemp(prefix=None, **kw):
        calls.append(["mkdtemp", prefix])
        temp.mkdir()
        return str(temp)

    def downloads_dir(cfg):
        calls.append(["downloads_dir"])
        return downloads

    report_seen = []

    def collect_extras(*, config, db, report, ffmpeg):
        calls.append(["collect_extras", ffmpeg])
        if spec["outcome"] in ("report", "report_timeout"):
            try:
                report_seen.append(["text", report()])
            except Exception as exc:
                report_seen.append(["raised", type(exc).__name__, str(exc)])
        return {"system/system.txt": "x"}

    def build_to_file(folder, *, log_dir, extras, app_version):
        calls.append(["build_to_file", Path(folder) == temp and "TEMP" or Path(folder) == downloads and "DOWNLOADS", sorted(extras)])
        if spec["outcome"] == "raise":
            raise OSError(28, "No space left on device")
        if spec["outcome"] == "timeout":
            import time
            time.sleep(2.0)
        path = Path(folder) / "archive-x-logs-2027-01-15_08-12-45.zip"
        path.write_bytes(b"PK" + b"z" * 98)
        return path, {"files": [{"name": "a"}, {"name": "b"}, {"name": "c"}], "skipped": [{"name": "d"}]}

    def collect_diagnostics(**kw):
        report_seen.append(["asked", {k: kw[k] for k in ("launch_id", "requested_items", "max_chars")}])
        if spec["outcome"] == "report_timeout":
            import time
            time.sleep(1.5)
        return {"text": "the report"}

    real_wait = __import__("asyncio").wait_for
    real_result = __import__("concurrent.futures", fromlist=["Future"]).Future.result

    async def wait_for(aw, timeout):
        calls.append(["wait_for", timeout])
        return await real_wait(aw, 0.5 if spec["outcome"] == "timeout" else timeout)

    def result(self, timeout=None):
        if timeout is not None:
            report_seen.append(["waited", timeout])
            timeout = 0.3 if spec["outcome"] == "report_timeout" else timeout
        return real_result(self, timeout)

    class Telegram:
        connected = False
        status_text = ""
        client = None
    flushed = []
    try:
        with mock.patch("tempfile.mkdtemp", mkdtemp), mock.patch.object(log_bundle, "downloads_dir", downloads_dir), \
                mock.patch.object(log_bundle, "collect_extras", collect_extras), mock.patch.object(log_bundle, "build_to_file", build_to_file), \
                mock.patch.object(ai_evidence, "collect_diagnostics", collect_diagnostics), \
                mock.patch.object(diagnostics, "flush_diagnostics", lambda: flushed.append(1)), \
                mock.patch.object(media_tools, "find_ffmpeg", lambda: "FFMPEG"), mock.patch("asyncio.wait_for", wait_for), \
                mock.patch("concurrent.futures.Future.result", result):
            router = routes.build_router(db=db, governor=None, telegram=Telegram(), jobs=type("Jobs", (), {"paused": False})(),
                                         sessions={"tok": {"user": "admin"}}, login_limiter=None, player_state={})
            app = FastAPI()
            app.include_router(router)
            client = TestClient(app, raise_server_exceptions=False, base_url="https://testserver", client=(spec["client"], 50000))
            client.cookies.set(config.SESSION_COOKIE, "tok")
            resp = client.get("/api/diagnostics/logs.zip" + (f"?save={spec['save']}" if spec["save"] is not None else ""))
        temp_left = temp.exists()
        saved = sorted(p.name for p in downloads.iterdir())
    finally:
        db.close()
        tmp.cleanup()
    kind = resp.headers.get("content-type", "")
    body = resp.text if "json" in kind else None
    if body is not None:
        body = body.replace(json.dumps(str(downloads))[1:-1], "DOWNLOADS")
    headers = {k: resp.headers[k] for k in ("content-type", "content-disposition", "cache-control") if k in resp.headers}
    return {"kind": "route", **spec, "status": resp.status_code, "body": body, "headers": headers,
            "file": resp.content.decode("latin-1") if body is None and resp.status_code == 200 else None,
            "calls": json.dumps(calls), "flushed": len(flushed), "temp_left": temp_left, "saved": saved, "report": json.dumps(report_seen)}


def build() -> str:
    names = [c["name"] for c in SYSTEM + EXTRAS + ROUTES]
    assert len(names) == len(set(names)), "case names must be unique"
    cases = [run_system(c) for c in SYSTEM] + [run_extras(c) for c in EXTRAS] + [run_route(r) for r in ROUTES]
    return json.dumps({"cases": cases}, indent=1, sort_keys=True) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text() != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_bundle_route_vectors.py")
        print("up to date")
        return
    OUT.write_text(text)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
