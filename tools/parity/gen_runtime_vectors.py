"""Record the runtime facts of the diagnostics for `ax_diag::runtime`: `_process_topology`, its 15 s cache, `collect_environment` and
`write_runtime_snapshot` (`core/diagnostics.py`).

`topology` cases run the real `_process_topology` with what it reads patched: `os.name`, the two PowerShell commands (their output, or
what they raise), the package directory (a temporary one holding the case's source files), and the Telegram modules the import finds.
The temporary package directory, its parent and this checkout are written as `<PKG>`, `<APP>` and `<ROOT>`, and the hash of `diagnostics.py` itself is left out,
so the cases do not change with the machine or the source. `cache` cases call it at the case's monotonic times. `environment` and
`snapshot` cases run the real `collect_environment` and `write_runtime_snapshot` with the facts of the run patched; a snapshot case
records the text of the file written (or that nothing was written and the failure was noted). `crates/ax-diag/tests/runtime.rs`
replays them all.

    python tools/parity/gen_runtime_vectors.py            # rewrite the cases
    python tools/parity/gen_runtime_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import json
import sys
import tempfile
import types
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-diag" / "tests" / "runtime_cases.json"

FILES = {"config": "config.py", "routes": "web/routes.py", "stream_server": "playback/stream_server.py",
         "telegram_service": "telegram/service.py", "telegram_client_policy": "telegram/client_policy.py"}
ALL_FILES = {name: f"# {name}\nprint('ok')\n" for name in FILES}
MODULES = {"service": "<PKG>/telegram/service.py", "policy": "<PKG>/telegram/client_policy.py", "factory": True}

PROC_ONE = {"ProcessId": 4120, "ParentProcessId": 3988, "ExecutablePath": "C:\\Python312\\python.exe",
            "CommandLine": "python -m telegram_archive " + "é" * 600}
PORT_ONE = {"LocalAddress": "127.0.0.1", "LocalPort": 8444, "RemoteAddress": "0.0.0.0", "RemotePort": 0, "State": 2, "OwningProcess": 4120}


def topo(name, procs=json.dumps(PROC_ONE), ports=json.dumps(PORT_ONE), os_name="nt", files=ALL_FILES, modules=MODULES, unsure=False):
    return {"name": name, "procs": procs, "ports": ports, "os_name": os_name, "files": files, "modules": modules, "unsure": unsure}


def raises(kind, message):
    return {"raise": [kind, message]}


TOPOLOGY = [
    topo("one process and one owner"),
    topo("off Windows nothing is asked", os_name="posix"),
    topo("lists of rows", procs=json.dumps([PROC_ONE, {"ProcessId": 1, "ParentProcessId": None, "ExecutablePath": None, "CommandLine": None}]),
         ports=json.dumps([PORT_ONE, {**PORT_ONE, "State": None, "LocalAddress": "::1"}])),
    topo("values of every kind", procs=json.dumps([{"a": 1.0, "b": True, "c": False, "d": [1, "x", None], "e": {"k": 1e16, "q": "it's"},
                                                    "f": "", "g": 1e-7, "h": -3, "i": 2.5e300}]),
         ports=json.dumps([{"a": [1, {"b": None}], "c": 1.5}])),
    topo("no output", procs="", ports="  \r\n\t "),
    topo("output in spaces", procs="\n  " + json.dumps(PROC_ONE) + "  \n", ports="\r\n" + json.dumps([PORT_ONE]) + "\r\n"),
    topo("empty lists and objects", procs="[]", ports="{}"),
    topo("a JSON string", procs='""', ports='"owner"'),
    topo("JSON that is not a list", procs="5", ports="true"),
    topo("null and floats", procs="null", ports="1.5"),
    topo("a list of things that are not objects", procs="[1]", ports='[{"a": 1}, "x"]'),
    topo("lists and nulls inside", procs="[[1]]", ports="[null]"),
    topo("a bad object after good ones", procs=json.dumps([PROC_ONE, PROC_ONE, False]), ports=json.dumps([PORT_ONE, 2.5])),
    topo("the commands raise", procs=raises("FileNotFoundError", "[WinError 2] The system cannot find the file specified"),
         ports=raises("TimeoutExpired", "Command '['powershell']' timed out after 2 seconds")),
    topo("one raises", procs=raises("OSError", ""), ports="[]"),
    topo("repeated keys", procs='{"ProcessId": 1, "ProcessId": 2, "CommandLine": "x"}', ports='{"State": 1, "LocalPort": 8444, "State": 5}'),
    topo("text that is not JSON", procs="Get-CimInstance : Access denied", unsure=True),
    topo("NaN that Python reads", ports='{"State": NaN}', unsure=True),
    topo("files missing or folders", files={"config": "x = 1\n", "routes": None, "stream_server": "<dir>", "telegram_service": "",
                                            "telegram_client_policy": "ü" * 3000}),
    topo("modules from elsewhere", modules={"service": "/opt/other/telegram/service.py", "policy": "<PKG>/telegram/client_policy.py", "factory": False}),
    topo("modules without files", modules={"service": None, "policy": "<missing>", "factory": True}),
    topo("the import raises", modules=raises("ModuleNotFoundError", "No module named 'telethon'")),
    topo("the import raises without a message", modules=raises("ImportError", "")),
]

CACHE = [
    {"name": "kept for 15 s", "times": [1000.0, 1000.5, 1014.999, 1015.0, 1015.1, 1029.99, 1030.0]},
    {"name": "the clock going back", "times": [500.0, 400.0, 514.9, 515.0]},
]

FACTS = {"app_version": "4.2.0", "pid": 4120, "launch_id": "L-77", "runtime": "3.12.4 (main, Jun  6 2024) [MSC v.1938 64 bit (AMD64)]",
         "executable": "C:\\Python312\\python.exe", "platform": "Windows-11-10.0.22631-SP0", "machine": "AMD64",
         "processor": "Intel64 Family 6 Model 154 Stepping 3, GenuineIntel", "hostname": "DESK-01", "os_name": "nt", "cwd": "C:\\Archive X"}
TOPO_VALUE = {"app_dir": "C:\\Archive X", "python_processes": [{"ProcessId": "1", "token": "t"}], "player_port": 8444}
BROWSER = {"sessions": 1, "latest": {"session_id": "s", "api_key": "k", "nested": [{"Password": "p", "ok": 1}]}}


def env(name, **change):
    return {"name": name, "facts": {**FACTS, **change.pop("facts", {})}, "topology": change.pop("topology", TOPO_VALUE),
            "browser": change.pop("browser", BROWSER), **change}


ENVIRONMENT = [
    env("the facts of a run"),
    env("no launch id", facts={"launch_id": None}),
    env("an empty launch id", facts={"launch_id": ""}),
    env("off Windows", facts={"os_name": "posix", "platform": "Linux-6.8", "processor": "", "hostname": "box"}),
    env("secret names anywhere", topology={"secret_dir": "x", "PHONE": "1", "list": [{"api_hash": "h"}]}, browser={"Authorization_TOKEN": "x"}),
    env("an empty topology", topology={}, browser={}),
]

STATE = {"captured_at": "2027-01-15T08:12:45+05:30", "user_data_dir": "C:\\Users\\a\\AppData\\Local\\ArchiveX",
         "telegram": {"connected": True},
         "active_jobs": [{"id": 3, "job_type": "metadata", "status": "running", "detail": "{\"token\": \"x\"}"}],
         "pipelines": [{"name": "metadata", "stage": "match"}], "watchdogs": {"metadata": {"stalled": False, "api_key": "k"}},
         "governor": {"cpu": 0.4, "paused": []}, "extra": {"reason": "startup", "password": "p"}}


def snap(name, **change):
    out = {"name": name, "facts": {**FACTS, **change.pop("facts", {})}, "state": {**STATE, **change.pop("state", {})},
           "topology": TOPO_VALUE, "browser": BROWSER, "fails": False}
    out.update(change)
    return out


SNAPSHOT = [
    snap("a full snapshot"),
    snap("nothing to ask", state={"telegram": None, "active_jobs": None, "pipelines": None, "watchdogs": None, "governor": None, "extra": None}),
    snap("telegram without connected", state={"telegram": {}}),
    snap("jobs without watchdogs", state={"watchdogs": "missing"}),
    snap("telegram not connected", state={"telegram": {"connected": 0}}),
    snap("extra overrides the topology", state={"extra": {"browser_diagnostics": "mine", "z": 1, "runtime_topology": "mine", "a": 2}}),
    snap("text beyond ASCII", facts={"hostname": "Bürö-机"}, state={"user_data_dir": "C:\\Users\\Zoë", "extra": {"note": "naïve \u2028 ok"}}),
    snap("the folder cannot be made", fails=True),
]


def fake_modules(spec, pkg):
    if "raise" in spec:
        kind, message = spec["raise"]
        err = type(kind, (Exception,), {})(message)
        return mock.patch("importlib.import_module", side_effect=err)

    def module(file):
        m = types.SimpleNamespace()
        if file != "<missing>":
            m.__file__ = file if file is None else file.replace("<PKG>", pkg)
        return m
    service, policy = module(spec["service"]), module(spec["policy"])
    if spec["factory"]:
        service.make_telegram_client = lambda: None
    found = {"telegram_archive.telegram.service": service, "telegram_archive.telegram.client_policy": policy}
    return mock.patch("importlib.import_module", lambda name: found[name])


def fake_run(case, asked):
    def run(cmd, **kw):
        which = "procs" if "Win32_Process" in cmd[-1] else "ports"
        asked.append(which)
        out = case[which]
        if isinstance(out, dict):
            kind, message = out["raise"]
            raise type(kind, (Exception,), {})(message)
        return types.SimpleNamespace(stdout=out)
    return types.SimpleNamespace(run=run)


def fake_os(facts):
    env_ = {} if facts["launch_id"] is None else {"ARCHIVE_X_LAUNCH_ID": facts["launch_id"]}
    return types.SimpleNamespace(name=facts["os_name"], getcwd=lambda: facts["cwd"], getpid=lambda: facts["pid"],
                                 getenv=lambda k, d=None: env_.get(k, d))


def patched(diagnostics, facts, pkg=None):
    from telegram_archive import config
    p = [mock.patch.object(diagnostics, "os", fake_os(facts)),
         mock.patch.object(diagnostics, "sys", types.SimpleNamespace(version=facts["runtime"], executable=facts["executable"])),
         mock.patch.object(diagnostics, "platform", types.SimpleNamespace(platform=lambda: facts["platform"], machine=lambda: facts["machine"],
                                                                        processor=lambda: facts["processor"])),
         mock.patch.object(diagnostics, "socket", types.SimpleNamespace(gethostname=lambda: facts["hostname"])),
         mock.patch.object(config, "APP_VERSION", facts["app_version"])]
    if pkg is not None:
        p += [mock.patch.object(config, "PACKAGE_DIR", Path(pkg)), mock.patch.object(config, "APP_DIR", Path(pkg).parent),
              mock.patch.object(config, "LOCAL_PLAYER_PORT", 8444)]
    return p


def enter(patches):
    for p in patches:
        p.start()


def leave(patches):
    for p in reversed(patches):
        p.stop()


def run_topology(case):
    from telegram_archive.core import diagnostics
    tmp = tempfile.TemporaryDirectory()
    pkg = str(Path(tmp.name) / "pkg")
    for name, rel in FILES.items():
        target = Path(pkg) / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        body = case["files"].get(name)
        if body == "<dir>":
            target.mkdir()
        elif body is not None:
            target.write_bytes(body.encode("utf-8"))
    asked = []
    patches = patched(diagnostics, {**FACTS, "os_name": case["os_name"]}, pkg) + [
        mock.patch.object(diagnostics, "subprocess", fake_run(case, asked)), fake_modules(case["modules"], pkg),
        mock.patch.dict(diagnostics._TOPOLOGY_CACHE, {"at": -1e9, "value": {}})]
    enter(patches)
    try:
        answer = diagnostics._process_topology()
    finally:
        leave(patches)
        tmp.cleanup()
    answer["source_files"]["diagnostics"]["sha256"] = "<not recorded>"
    text = json.dumps(answer)
    for real, shown in ((pkg, "<PKG>"), (tmp.name, "<APP>"), (str(ROOT), "<ROOT>")):
        text = text.replace(json.dumps(real)[1:-1], shown)
    return {"kind": "topology", **case, "facts": FACTS, "asked": asked, "answer": text}


def run_cache(case):
    from telegram_archive.core import diagnostics
    made, times = [], iter(case["times"])

    def getcwd():
        # each making reads the working folder once, so it stands for which making answered
        made.append(1)
        return f"making {len(made)}"
    patches = [mock.patch.dict(diagnostics._TOPOLOGY_CACHE, {"at": 0.0, "value": {}}),
               mock.patch.object(diagnostics, "time", types.SimpleNamespace(monotonic=lambda: next(times))),
               mock.patch.object(diagnostics, "os", types.SimpleNamespace(name="posix", getcwd=getcwd))]
    enter(patches)
    try:
        answers = [diagnostics._process_topology()["cwd"] for _ in case["times"]]
    finally:
        leave(patches)
    return {"kind": "cache", **case, "answers": answers}


def run_environment(case):
    from telegram_archive.core import diagnostics
    patches = patched(diagnostics, case["facts"]) + [
        mock.patch.object(diagnostics, "_process_topology", lambda: json.loads(json.dumps(case["topology"]))),
        mock.patch.object(diagnostics, "browser_diagnostics_snapshot", lambda: json.loads(json.dumps(case["browser"])))]
    enter(patches)
    try:
        answer = diagnostics.collect_environment()
    finally:
        leave(patches)
    return {"kind": "environment", "name": case["name"], "facts": json.dumps(case["facts"]), "topology": json.dumps(case["topology"]),
            "browser": json.dumps(case["browser"]), "answer": json.dumps(answer)}


class Holder:
    def __init__(self, value):
        self.value = json.loads(json.dumps(value))

    def __call__(self, *a, **k):
        return json.loads(json.dumps(self.value))


def run_snapshot(case):
    from telegram_archive import config
    from telegram_archive.core import diagnostics
    s = case["state"]
    tmp = tempfile.TemporaryDirectory()
    state_dir = Path(tmp.name) / "state" / "deep"
    if case["fails"]:
        state_dir.parent.mkdir(parents=True)
        state_dir.write_text("a file where the folder goes")
    telegram = None if s["telegram"] is None else types.SimpleNamespace(**s["telegram"])
    db = None if s["active_jobs"] is None else types.SimpleNamespace(active_jobs=Holder(s["active_jobs"]))
    jobs = None
    if s["pipelines"] is not None:
        jobs = types.SimpleNamespace(pipeline_snapshot=Holder(s["pipelines"]))
        if s["watchdogs"] != "missing":
            jobs.watchdogs = types.SimpleNamespace(snapshot=Holder(s["watchdogs"]))
    governor = None if s["governor"] is None else types.SimpleNamespace(snapshot=Holder(s["governor"]))
    noted = []
    patches = patched(diagnostics, case["facts"]) + [
        mock.patch.object(config, "RUNTIME_STATE_DIR", state_dir), mock.patch.object(config, "now_iso", lambda: s["captured_at"]),
        mock.patch.object(config, "USER_DATA_DIR", s["user_data_dir"]),
        mock.patch.object(diagnostics, "_process_topology", lambda: json.loads(json.dumps(case["topology"]))),
        mock.patch.object(diagnostics, "browser_diagnostics_snapshot", lambda: json.loads(json.dumps(case["browser"]))),
        mock.patch.object(diagnostics, "_swallowed_note", lambda where, exc=None: noted.append(where))]
    enter(patches)
    try:
        diagnostics.write_runtime_snapshot(db=db, jobs=jobs, telegram=telegram, governor=governor,
                                           extra=None if s["extra"] is None else json.loads(json.dumps(s["extra"])))
    finally:
        leave(patches)
    target = state_dir / "runtime_snapshot.json"
    written = target.read_bytes().decode("utf-8") if target.is_file() else None
    left = sorted(p.name for p in state_dir.iterdir()) if state_dir.is_dir() else None
    tmp.cleanup()
    return {"kind": "snapshot", "name": case["name"], "facts": json.dumps(case["facts"]), "state": json.dumps(s),
            "topology": json.dumps(case["topology"]), "browser": json.dumps(case["browser"]), "written": written, "left": left, "noted": noted}


def build() -> str:
    names = [c["name"] for c in TOPOLOGY + CACHE + ENVIRONMENT + SNAPSHOT]
    assert len(names) == len(set(names)), "case names must be unique"
    cases = ([run_topology(c) for c in TOPOLOGY] + [run_cache(c) for c in CACHE] + [run_environment(c) for c in ENVIRONMENT]
             + [run_snapshot(c) for c in SNAPSHOT])
    return json.dumps({"cases": cases}, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_runtime_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
