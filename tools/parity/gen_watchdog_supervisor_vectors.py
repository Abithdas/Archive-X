"""Record Python's watchdog supervisor, for crates/ax-jobs/src/watchdog_supervisor.rs.

    python tools/parity/gen_watchdog_supervisor_vectors.py          # rewrite crates/ax-jobs/tests/watchdog_supervisor_cases.json
    python tools/parity/gen_watchdog_supervisor_vectors.py --check  # fail if the file is out of date

Each scenario builds the real `WatchdogManager` over a stub job manager described by a "world" (the active rows, live tasks
and isolated processes, executions, supervised children, activity ids, worker pipelines, the transfer runner, Telegram, what a
stop or a cancel does, the event loop's stalls), on a fake clock. Steps change the world or the clock, or run: one turn of
`_run` (`run_once`), one turn of the independent monitor's thread loop (`monitor_once`, then the callbacks it handed the event
loop, in order), `beat_loop`, `heartbeat`, `register_job` and `snapshot`. After each step: the answer, the calls made to the
stub (logs, row updates, stops, cancels) and the supervisor's whole state.
"""
import asyncio
import datetime as _dt
import json
import sys
import types
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
from telegram_archive.core import watchdogs as wd  # noqa: E402

OUT = ROOT / "crates" / "ax-jobs" / "tests" / "watchdog_supervisor_cases.json"
UTC = "2031-03-08T06:27:00+00:00"
LATER = "2031-03-08T06:30:00+00:00"
EVENT_LOOP = {"state": "HEALTHY", "last_tick_age": 0.1, "stall_count": 0, "stall_after": 8.0}


def J(jid, job_type, status, **kw):
    return {"id": jid, "job_type": job_type, "status": status, **kw}


def world(**kw):
    base = {"active": [], "tasks": {}, "processes": {}, "executions": {}, "supervised": {}, "activity": {}, "pipelines": [],
            "runner": None, "telegram": None, "jobs": {}, "stop": {}, "cancel": {}, "stalled": False, "stall_end": None,
            "now_utc": UTC, "event_loop": EVENT_LOOP}
    base.update(kw)
    return base


TG_OK = {"connected": True, "client": "connected", "status_text": "Connected"}

SCENARIOS = {
    "a stuck job is stopped once its grace is over": {
        "start": [100.0, 5000.0],
        "world": world(active=[J("j1", "SCAN", "RUNNING", current_operation="Scanning")]),
        "steps": [
            ["run_once"], ["clock", 110.0, 5010.0], ["run_once"], ["clock", 116.0, 5016.0], ["run_once"],
            ["clock", 130.0, 5030.0], ["run_once"], ["clock", 146.0, 5046.0], ["run_once"], ["snapshot"],
            ["clock", 175.9, 5075.9], ["run_once"], ["clock", 176.0, 5076.0], ["run_once"], ["clock", 177.0, 5077.0], ["run_once"],
            ["world", {"active": []}], ["clock", 178.0, 5090.0], ["run_once"], ["snapshot"],
        ],
    },
    "what starts the grace again": {
        "start": [0.0, 1000.0],
        "world": world(active=[J("a", "SCAN", "RUNNING"), J("w", "SCAN", "RUNNING", current_operation="Waiting for resources"),
                               J("g", "SCAN", "RUNNING"), J("s", "SCAN", "RUNNING"), J("x", "SCAN", "RUNNING"), J("qd", "SCAN", "QUEUED"),
                               J("lw", "SCAN", "RUNNING")],
                       jobs={"qd": J("qd", "SCAN", "RUNNING"), "lw": J("lw", "SCAN", "RUNNING", current_operation="Waiting for execution lane")},
                       stop={"x": "raise"}),
        "steps": [
            ["run_once"], ["clock", 20.0, 1020.0], ["run_once"],
            ["heartbeat", "a", False, False, "back"], ["clock", 21.0, 1021.0], ["run_once"],
            ["clock", 40.0, 1040.0], ["run_once"],
            ["world", {"jobs": {"g": J("g", "SCAN", "COMPLETED"), "qd": J("qd", "SCAN", "RUNNING"),
                                "lw": J("lw", "SCAN", "RUNNING", current_operation="Waiting for execution lane")}}], ["clock", 81.0, 1081.0], ["run_once"],
            ["world", {"stalled": True}], ["run_once"], ["world", {"stalled": False, "stall_end": 85.0}], ["clock", 90.0, 1090.0], ["run_once"],
            ["clock", 100.0, 1100.0], ["run_once"], ["clock", 141.0, 1141.0], ["run_once"],
            ["world", {"stall_end": None}], ["clock", 160.0, 1160.0], ["run_once"], ["clock", 200.0, 1200.0], ["run_once"],
            ["snapshot"],
        ],
    },
    "blocking calls, paused jobs and isolated workers": {
        "start": [0.0, 2000.0],
        "world": world(active=[J("b", "SCAN", "RUNNING"), J("far", "SCAN", "RUNNING"), J("p", "SCAN", "PAUSED"),
                               J("pi", "SCAN", "INTERRUPTED"), J("iso", "BACKUP_CREATE", "RUNNING"), J("q", "SCAN", "PAUSED"),
                               J("dup", "SCAN", "RUNNING"), J("isoq", "SCAN", "QUEUED"), J("dup", "SCAN", "PAUSED")],
                       pipelines=[{"job_id": "b", "active_blocking": 1, "active_blocking_age": 12.345, "last_operation": "decode " + "y" * 130},
                                  {"job_id": "far", "active_blocking": 1, "active_blocking_age": 700, "last_operation": "hash"}],
                       processes={"iso": True, "q": True, "isoq": False}),
        "steps": [
            ["run_once"], ["clock", 50.0, 2050.0], ["run_once"], ["snapshot"],
            ["world", {"processes": {"iso": False, "q": "raise", "isoq": False}}], ["clock", 51.0, 2051.0], ["run_once"],
            ["world", {"pipelines": [{"job_id": "b", "active_blocking": 1, "active_blocking_age": "oops"}]}], ["clock", 120.0, 2120.0], ["run_once"],
            ["clock", 200.0, 2200.0], ["run_once"], ["snapshot"],
        ],
    },
    "the transfer runner and Telegram": {
        "start": [0.0, 3000.0],
        "world": world(active=[J("t", "TELEGRAM_TRANSFER", "RUNNING"), J("u", "UPLOAD_LOCAL", "QUEUED")],
                       runner={"job_id": "t", "running": True, "last_heartbeat_age": 3.5, "seq": 7}),
        "steps": [
            ["run_once"], ["world", {"telegram": TG_OK}], ["clock", 30.0, 3030.0], ["run_once"],
            ["world", {"telegram": {**TG_OK, "client": "disconnected"}}], ["run_once"],
            ["world", {"telegram": {**TG_OK, "client": "raise"}}], ["run_once"],
            ["world", {"telegram": {**TG_OK, "client": "plain"}}], ["run_once"],
            ["world", {"telegram": {**TG_OK, "client": "none"}}], ["run_once"],
            ["world", {"telegram": {"connected": False, "client": "connected", "status_text": "Logged out"}}], ["run_once"],
            ["world", {"runner": {"job_id": "t", "running": True, "last_heartbeat_age": 1000.0}}], ["clock", 400.0, 3400.0], ["run_once"],
            ["clock", 420.0, 3420.0], ["run_once"],
            ["clock", 1000.0, 4000.0], ["run_once"], ["clock", 1400.0, 4400.0], ["run_once"],
            ["world", {"cancel": {"t": "raise"}}], ["clock", 1950.0, 4950.0], ["run_once"],
            ["world", {"runner": {"job_id": "t", "running": True, "last_heartbeat_age": "late"}}], ["run_once"], ["snapshot"],
            ["world", {"active": [J("u", "UPLOAD_LOCAL", "COMPLETED")], "telegram": None, "runner": None}], ["run_once"],
            ["world", {"active": [J("v", "TELEGRAM_TRANSFER", "PAUSED")]}], ["run_once"], ["snapshot"],
        ],
    },
    "a transfer runner that stops beating": {
        "start": [0.0, 8000.0],
        "world": world(active=[J("t", "TELEGRAM_TRANSFER", "RUNNING")], runner={"job_id": "t", "running": True, "last_heartbeat_age": 3.5}),
        "steps": [
            ["run_once"], ["clock", 980.0, 8980.0], ["heartbeat", "t", True, False, "moved"], ["clock", 990.0, 8990.0], ["run_once"],
            ["world", {"runner": {"job_id": "t", "running": True, "last_heartbeat_age": 100.0}}], ["clock", 1050.0, 9050.0], ["run_once"],
            ["world", {"runner": {"job_id": "t", "running": True, "last_heartbeat_age": 1000.0}}], ["clock", 1060.0, 9060.0], ["run_once"],
            ["clock", 1065.0, 9065.0], ["heartbeat", "t", True, False, "moved"], ["clock", 1066.0, 9066.0], ["monitor_once"],
            ["clock", 1080.0, 9080.0], ["run_once"], ["clock", 1115.0, 9115.0], ["run_once"],
            ["clock", 1120.0, 9120.0], ["heartbeat", "t", True, False, "moved again"], ["clock", 1130.0, 9130.0], ["monitor_once"],
            ["clock", 1140.0, 9140.0], ["monitor_once"], ["snapshot"],
        ],
    },
    "a transfer runner that cannot be cancelled": {
        "start": [0.0, 9000.0],
        "world": world(active=[J("t", "TELEGRAM_TRANSFER", "RUNNING")], runner={"job_id": "t", "running": True, "last_heartbeat_age": 1000.0},
                       cancel={"t": "raise"}),
        "steps": [["run_once"], ["clock", 950.0, 9950.0], ["run_once"], ["snapshot"]],
    },
    "a parent kept alive by its child": {
        "start": [0.0, 6000.0],
        "world": world(
            active=[J("par", "CONTENT_AUTOMATION", "RUNNING", execution_id="ep"),
                    J("kid", "METADATA_CHANNEL_PIPELINE", "RUNNING", execution_id="ek", detail='{"parent_job_id": "par"}',
                      current_operation="Metadata", progress=10.0, completed=1, total=5),
                    J("sup", "METADATA_SYNC", "RUNNING", execution_id="es"),
                    J("dead", "SCAN", "RUNNING", execution_id="ed", detail='{"parent_transfer_job_id": "par"}'),
                    J("orph", "SCAN", "RUNNING", execution_id="eo", detail='{"parent_job_id": "gone"}'),
                    J("p2", "SCAN", "RUNNING", execution_id="e2"),
                    J("k2", "SCAN", "RUNNING", execution_id="ek2", detail='{"parent_job_id": "p2"}'),
                    J("self", "SCAN", "RUNNING", execution_id="esf", detail='{"parent_job_id": "self"}'),
                    J("p3", "SCAN", "RUNNING", execution_id="e3"),
                    J("k3", "SCAN", "RUNNING", execution_id="ek3", detail='{"parent_job_id": "p3"}', current_operation="Probing " + "z" * 200)],
            tasks={"par": True, "kid": True, "sup": True, "dead": False, "orph": True, "p2": False, "k2": True, "self": True, "p3": True, "k3": True},
            executions={"par": {"execution_id": "ep"}, "kid": {"execution_id": "ek"}, "sup": {"execution_id": "es"},
                        "dead": {"execution_id": "ed"}, "orph": {"execution_id": "eo"}, "p2": {"execution_id": "e2"}, "k2": {"execution_id": "ek2"},
                        "self": {"execution_id": "esf"}, "p3": {"execution_id": "e3"}, "k3": {"execution_id": "ek3"}},
            pipelines=[{"job_id": "k3", "active_blocking": 1, "active_blocking_age": 5000.0}],
            supervised={"sup": {"parent_job_id": "par"}}, activity={"kid": 5, "sup": "raise"}),
        "steps": [
            ["run_once"], ["clock", 10.0, 6010.0], ["run_once"],
            ["world", {"activity": {"kid": 6, "sup": None}}], ["clock", 20.0, 6020.0], ["run_once"],
            ["world", {"active": [J("par", "CONTENT_AUTOMATION", "RUNNING", execution_id="ep"),
                                  J("kid", "METADATA_CHANNEL_PIPELINE", "RUNNING", execution_id="ek", detail='{"parent_job_id": "par"}',
                                    current_operation="Metadata", progress=10, completed=True, total=5.0),
                                  J("sup", "METADATA_SYNC", "RUNNING", execution_id="es")]}],
            ["clock", 30.0, 6030.0], ["run_once"],
            ["world", {"pipelines": [{"job_id": "kid", "active_blocking": 2, "active_blocking_age": 4.0}]}], ["clock", 40.0, 6040.0], ["run_once"],
            ["world", {"activity": {"kid": 9}}], ["monitor_once"],
            ["world", {"executions": {"par": {"execution_id": "ep"}, "kid": {"execution_id": "ek", "lease_expires_at": "2031-03-08T06:00:00+00:00"}}}],
            ["clock", 50.0, 6050.0], ["run_once"], ["snapshot"],
        ],
    },
    "the independent monitor": {
        "start": [0.0, 7000.0],
        "world": world(active=[J("m1", "SCAN", "RUNNING"), J("m2", "SCAN", "RUNNING"), J("m3", "SCAN", "RUNNING"), J("bl", "SCAN", "RUNNING"),
                               J("pz", "SCAN", "PAUSED"), J("cr", "SCAN", "CANCEL_REQUESTED")],
                       pipelines=[{"job_id": "bl", "active_blocking": 1, "active_blocking_age": 3.0, "last_operation": "probe"},
                                  {"job_id": "cr", "active_blocking": 1, "active_blocking_age": 3.0}],
                       stop={"m2": False, "m3": "raise", "m1": True}),
        "steps": [
            ["run_once"], ["beat_loop"], ["clock", 0.5, 7000.5], ["monitor_once"],
            ["clock", 20.0, 7020.0], ["beat_loop"], ["monitor_once"],
            ["clock", 81.0, 7081.0], ["beat_loop"], ["monitor_once"], ["monitor_once"],
            ["clock", 82.0, 7082.0], ["beat_loop"], ["monitor_once"],
            ["clock", 84.0, 7084.0], ["beat_loop"], ["monitor_once"],
            ["stopping", True], ["clock", 95.0, 7095.0], ["beat_loop"], ["monitor_once"], ["stopping", False],
            ["clock", 100.0, 7100.0], ["monitor_once"],
            ["register_job", "m1", "BACKUP_CREATE", True], ["register_job", "m2", "BACKUP_CREATE", False],
            ["heartbeat", "m2", True, False, "moved"], ["snapshot"],
        ],
    },
}


class Alive:
    def __init__(self, alive):
        self.alive = alive

    def done(self):
        if self.alive == "raise":
            raise RuntimeError("task state unknown")
        return not self.alive

    def is_alive(self):
        if self.alive == "raise":
            raise RuntimeError("process state unknown")
        return self.alive


class Client:
    def __init__(self, kind):
        self.kind = kind

    def is_connected(self):
        if self.kind == "raise":
            raise RuntimeError("client gone")
        return self.kind == "connected"


class Plain:
    pass


def stub_manager(w, calls):
    """A job manager whose every answer reads the current world."""
    def active_jobs():
        return [dict(j) for j in w["active"]]

    def get_job(jid):
        if jid in w["jobs"]:
            return w["jobs"][jid]
        return next((dict(j) for j in w["active"] if j["id"] == jid), None)

    def latest_job_activity_id(jid):
        value = w["activity"].get(jid)
        if value == "raise":
            raise RuntimeError("activity unreadable")
        return value

    def log(message, level="INFO", **kw):
        calls.append({"log": json.loads(json.dumps({"message": message, "level": level, "event": kw.get("event"),
                                                     "job_id": kw.get("job_id"), "details": kw.get("details")}))})

    def update_job(jid, **fields):
        calls.append({"update_job": jid, "fields": fields})

    def supervised_child(jid):
        record = w["supervised"].get(jid)
        if record == "raise":
            raise RuntimeError("lookup failed")
        return record

    def stop(jid, *, reason):
        calls.append({"stop": jid, "reason": reason})
        answer = w["stop"].get(jid, True)
        if answer == "raise":
            raise RuntimeError("stop failed")
        return answer

    def cancel(jid):
        calls.append({"cancel": jid})
        if w["cancel"].get(jid) == "raise":
            raise RuntimeError("cancel failed")

    m = types.SimpleNamespace(
        db=types.SimpleNamespace(active_jobs=active_jobs, get_job=get_job, latest_job_activity_id=latest_job_activity_id, log=log,
                                 update_job=update_job),
        supervised_child=supervised_child, watchdog_stop_unrecovered=stop, cancel=cancel,
        pipeline_snapshot=lambda: [dict(p) for p in w["pipelines"]],
    )
    return m


def refresh(m, w):
    """Rebuild the parts of the stub that are objects."""
    m.running = {k: Alive(v) for k, v in w["tasks"].items()}
    m.isolated_processes = {k: Alive(v) for k, v in w["processes"].items()}
    m._execution_context = dict(w["executions"])
    tg = w["telegram"]
    if tg is None:
        m.telegram = None
    else:
        client = {"connected": Client("connected"), "disconnected": Client("disconnected"), "raise": Client("raise"),
                  "plain": Plain(), "none": None}[tg["client"]]
        m.telegram = types.SimpleNamespace(connected=tg["connected"], client=client, status_text=tg["status_text"])


def state(mgr):
    entries = []
    for e in mgr.registry._items.values():
        entries.append({k: getattr(e, k) for k in ("name", "kind", "started_at", "last_heartbeat", "last_progress", "last_activity",
                                                   "heartbeat_count", "progress_count", "consecutive_failures", "state", "last_reason",
                                                   "last_action", "last_action_at", "recovery_generation", "metadata")}
                       | {"policy": {k: float(getattr(e.policy, k)) for k in ("heartbeat_warn", "heartbeat_timeout", "progress_warn",
                                                                             "progress_timeout", "suspect_after", "recovery_timeout",
                                                                             "startup_grace")}})
    return {
        "entries": entries,
        "last_recovery": dict(mgr._last_recovery), "last_alert": dict(mgr._last_alert), "unhealthy_since": dict(mgr._unhealthy_since),
        "independent_unhealthy_since": dict(mgr._independent_unhealthy_since),
        "independent_stop_requested": sorted(mgr._independent_stop_requested),
        "active_jobs_cache": list(mgr._active_jobs_cache),
        "parent_child_observations": {k: list(v) for k, v in mgr._parent_child_observations.items()},
        "restart_pending": mgr._restart_pending, "last_task_recovery_mono": mgr._last_task_recovery_monotonic,
        "last_loop_heartbeat_mono": mgr._last_loop_heartbeat_monotonic, "last_loop_heartbeat_wall": mgr._last_loop_heartbeat_wall,
        "last_supervisor_heartbeat_mono": mgr._last_supervisor_heartbeat_monotonic,
        "last_supervisor_heartbeat_wall": mgr._last_supervisor_heartbeat_wall,
        "last_supervisor_success_mono": mgr._last_supervisor_success_monotonic,
        "last_supervisor_success_wall": mgr._last_supervisor_success_wall,
        "supervisor_error_count": mgr._supervisor_error_count, "last_supervisor_error": mgr._last_supervisor_error,
    }


def scenario(sc):
    w = json.loads(json.dumps(sc["world"]))
    clock = list(sc["start"])
    calls = []
    real_time, real_dt, real_sleep = wd.time, wd.datetime, asyncio.sleep
    wd.time = types.SimpleNamespace(monotonic=lambda: clock[0], time=lambda: clock[1])

    class FakeDT(_dt.datetime):
        @classmethod
        def now(cls, tz=None):
            return _dt.datetime.fromisoformat(w["now_utc"]).astimezone(tz)
    wd.datetime = FakeDT
    try:
        m = stub_manager(w, calls)
        refresh(m, w)
        mgr = wd.WatchdogManager(m)
        plain_register = mgr.registry.register

        def register(name, **kw):
            # Python's dataclass reads the real clock; the Rust side takes `now`
            entry = plain_register(name, **kw)
            entry.started_at = entry.last_heartbeat = entry.last_progress = entry.last_activity = clock[0]
            return entry
        mgr.registry.register = register
        mgr.loop_guard = types.SimpleNamespace(snapshot=lambda: w["event_loop"], beat=lambda: None,
                                               stalled_since=lambda t: w["stalled"] or (w["stall_end"] is not None and w["stall_end"] >= t))
        mgr._runner_snapshot = lambda: json.loads(json.dumps(w["runner"]))
        scheduled = []
        mgr._loop = types.SimpleNamespace(is_closed=lambda: False, call_soon_threadsafe=lambda fn, *a: scheduled.append((fn, a)))
        stopping = False
        steps = []
        for step in sc["steps"]:
            op, args = step[0], step[1:]
            calls.clear()
            answer = None
            if op == "world":
                w.update(json.loads(json.dumps(args[0])))
                refresh(m, w)
            elif op == "clock":
                clock[:] = args
            elif op == "stopping":
                stopping = args[0]
                mgr._stopping = stopping
            elif op == "run_once":
                async def stop_after(_s):
                    mgr._stopping = True
                asyncio.sleep = stop_after
                try:
                    mgr._stopping = False
                    asyncio.run(mgr._run())
                finally:
                    asyncio.sleep = real_sleep
                    mgr._stopping = stopping
            elif op == "monitor_once":
                turns = iter([False, True])
                mgr._monitor_stop = types.SimpleNamespace(wait=lambda _t: next(turns))
                mgr._independent_monitor_loop()
                answer = {"stops": [list(a) for fn, a in scheduled if fn == mgr._independent_stop_job_on_loop],
                          "recover_task": any(fn == mgr._begin_watchdog_task_recovery for fn, _ in scheduled)}
                for fn, a in list(scheduled):
                    if fn == mgr._begin_watchdog_task_recovery:
                        async def recover():
                            fn()
                            pending = [t for t in asyncio.all_tasks() if t is not asyncio.current_task()]
                            await asyncio.gather(*pending, return_exceptions=True)
                            if mgr._task is not None:
                                mgr._task.cancel()
                                await asyncio.gather(mgr._task, return_exceptions=True)
                        async def new_loop():  # the restarted loop is recorded by the next run_once, not here
                            return None
                        mgr._run = new_loop
                        try:
                            asyncio.run(recover())
                        finally:
                            del mgr._run
                        mgr._task = None
                    else:
                        fn(*a)
                scheduled.clear()
            elif op == "beat_loop":
                mgr.beat_loop()
            elif op == "heartbeat":
                mgr.heartbeat(args[0], progress=args[1], activity=args[2], reason=args[3])
            elif op == "register_job":
                mgr.register_job(args[0], args[1], replace=args[2])
            elif op == "snapshot":
                answer = mgr.snapshot()
            else:
                raise ValueError(op)
            steps.append(json.loads(json.dumps({"step": step, "answer": answer, "calls": calls, "state": state(mgr)})))
        return {"start": sc["start"], "world": sc["world"], "steps": steps}
    finally:
        wd.time, wd.datetime, asyncio.sleep = real_time, real_dt, real_sleep


def build():
    return {name: scenario(sc) for name, sc in SCENARIOS.items()}


def main():
    text = json.dumps(build(), ensure_ascii=False, indent=1) + "\n"
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT.relative_to(ROOT)} is out of date: run python tools/parity/gen_watchdog_supervisor_vectors.py")
        print("watchdog supervisor vectors are up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT.relative_to(ROOT), f"({len(text) // 1024} KiB)")


if __name__ == "__main__":
    main()
