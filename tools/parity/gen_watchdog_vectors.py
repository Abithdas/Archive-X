"""Record Python's watchdog clocks and job observations, for crates/ax-jobs/src/watchdog.rs.

    python tools/parity/gen_watchdog_vectors.py          # rewrite crates/ax-jobs/tests/watchdog_cases.json
    python tools/parity/gen_watchdog_vectors.py --check  # fail if the file is out of date

The registry scenarios drive the real `WatchdogRegistry` (and `WatchdogManager.register_job`) on a fake monotonic clock and
record, after each step, its answer and every entry. A new entry's four clocks are set to the fake clock, as the Rust side
takes `now`: Python's dataclass reads the real clock at registration. The other cases call the manager's observation helpers
(`_waiting_operation`, `_active_blocking_age`, `_job_detail`, `_parent_job_id`, `_execution_is_live`, `_idle_for_operator`)
with a stub manager, and list the policy of each job type and the grace for some configured values.
"""
import datetime as _dt
import json
import sys
import types
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
from telegram_archive import config  # noqa: E402
from telegram_archive.core import watchdogs as wd  # noqa: E402

OUT = ROOT / "crates" / "ax-jobs" / "tests" / "watchdog_cases.json"
NOW_UTC = "2031-03-08T06:27:00+00:00"
LONG = "x" * 310

CUSTOM = {"heartbeat_warn": 5, "heartbeat_timeout": 100, "progress_warn": 10, "progress_timeout": 1000, "suspect_after": 30,
          "recovery_timeout": 50, "startup_grace": 0}

# Each step ends with the fake clock reading, except unregister.
REGISTRY = {
    "a job's clocks through every state": [
        ["register_job", "d", "", False, 100.0],
        ["evaluate", "d", None, False, 110.0],
        ["evaluate", "d", None, False, 114.995],
        ["evaluate", "d", None, False, 115.0],
        ["heartbeat", "d", False, False, "tick", None, 116.0],
        ["evaluate", "d", None, False, 120.125],
        *[["heartbeat", "d", False, False, "tick", None, t] for t in (130.0, 145.0, 160.0, 175.0, 190.0)],
        ["evaluate", "d", None, False, 195.0],
        ["heartbeat", "d", False, True, "did something", None, 196.0],
        ["evaluate", "d", None, False, 197.0],
        ["progress", "d", "moved", {"step": 1}, 200.0],
        *[["heartbeat", "d", False, False, "tick", None, t] for t in (215.0, 230.0, 245.0, 260.0, 275.0, 290.0, 305.0, 320.0)],
        ["evaluate", "d", None, False, 325.0],
        ["heartbeat", "d", False, False, "tick", None, 330.0],
        ["evaluate", "d", None, False, 331.0],
        *[["heartbeat", "d", False, False, "tick", None, t] for t in (345.0, 360.0, 375.0)],
        ["evaluate", "d", None, False, 381.0],
        ["heartbeat", "d", False, False, "back", None, 382.0],
        ["evaluate", "d", None, False, 383.0],
        ["evaluate", "d", None, False, 427.0],
        ["evaluate", "d", None, False, 427.5],
        ["evaluate", "d", None, True, 427.5],
        ["evaluate", "d", None, True, 383.5],
        ["evaluate", "d", 10.0, False, 427.5],
        ["evaluate", "d", 0.0, False, 427.5],
        ["evaluate", "d", 599.99, False, 427.5],
        ["evaluate", "d", 600.0, False, 427.5],
        ["evaluate", "d", -1.0, False, 427.5],
        ["evaluate", "d", 10.0, True, 427.5],
        ["evaluate", "d", None, False, 99.0],
        ["snapshot", 430.0],
        ["evaluate", "d", None, True, 427.0],
        ["heartbeat", "d", False, True, "busy, not moving", None, 431.0],
        ["evaluate", "d", None, False, 432.0],
    ],
    "failure and recovery": [
        ["register_job", "f", "telegram_transfer ", False, 50.0],
        ["fail", "f", LONG, {"why": "test"}, 60.0],
        ["evaluate", "f", None, False, 61.0],
        ["heartbeat", "f", False, False, "after failure", None, 62.0],
        ["evaluate", "f", None, False, 63.0],
        ["mark_action", "f", "a" * 210, 64.0],
        ["evaluate", "f", None, False, 70.5],
        ["heartbeat", "f", False, False, "not verified", {"recovery_verified": False}, 71.0],
        ["evaluate", "f", None, False, 72.0],
        ["heartbeat", "f", True, False, "verified", {"recovery_verified": 1, "extra": [1, 2]}, 73.0],
        ["evaluate", "f", None, False, 80.0],
        ["mark_action", "f", "again", 81.0],
        ["heartbeat", "f", False, False, "verified text", {"recovery_verified": "yes"}, 82.0],
        ["evaluate", "f", None, False, 83.0],
        ["mark_action", "nobody", "noop", 84.0],
        ["heartbeat", "comp", False, False, "first sight", None, 85.0],
        ["fail", "dep", "down", None, 86.0],
        ["fail", "dep", "still down", {}, 87.0],
        ["evaluate", "dep", None, False, 88.0],
        ["snapshot", 100.0],
        ["unregister", "comp"],
        ["unregister", "never"],
        ["evaluate", "comp", None, False, 101.0],
        ["snapshot", 101.0],
    ],
    "who registers what": [
        ["register_job", "a", "BACKUP_CREATE", False, 10.0],
        ["heartbeat", "a", True, False, "moved", {"k": 1}, 11.0],
        ["register_job", "a", "UPLOAD_LOCAL", False, 12.0],
        ["register_job", "a", "UPLOAD_LOCAL", True, 13.0],
        ["register_job", "b", None, False, 14.0],
        ["register_job", "c", "   ", False, 15.0],
        ["register_job", "e", 5, False, 16.0],
        ["register_job", "g", "metadata_channel_pipeline", False, 17.0],
        ["register", "h", "component", CUSTOM, {"m": 1}, 18.0],
        ["register", "i", "dependency", None, None, 19.0],
        ["register", "b", "job", None, None, 20.0],
        ["evaluate", "h", None, False, 18.0],
        ["evaluate", "h", None, False, 24.0],
        ["evaluate", "h", None, False, 29.0],
        ["evaluate", "h", None, False, 49.0],
        ["heartbeat", "h", False, False, "tick", None, 60.0],
        ["evaluate", "h", None, False, 69.0],
        ["evaluate", "h", None, False, 61.0],
        ["snapshot", 70.0],
    ],
}

WAITING = [
    {}, {"status": "PAUSED"}, {"status": "paused"}, {"status": "PAUSING"}, {"status": "CANCEL_REQUESTED"}, {"status": "RUNNING"},
    {"status": "RUNNING", "current_operation": "Waiting for resources"}, {"current_operation": "Still waiting for the lane"},
    {"current_operation": "waitingroom"}, {"current_operation": "Await"}, {"admission_state": "WAITING"},
    {"admission_state": " Queued "}, {"dependency_state": "polling"}, {"worker_state": "IDLE"}, {"current_state": "metadata_wait"},
    {"current_state": "waiting_dependency"}, {"worker_state": "RUNNING"}, {"admission_state": "READY"},
    {"job_type": "CONTENT_AUTOMATION", "current_operation": "qBittorrent: checking"},
    {"job_type": "content_automation", "current_operation": "Polling qbittorrent"},
    {"job_type": "CONTENT_AUTOMATION", "current_operation": "qbittorrent download"},
    {"job_type": "CONTENT_AUTOMATION", "current_operation": "torrent metadata"},
    {"job_type": "UPLOAD_LOCAL", "current_operation": "qbittorrent stalled"},
    {"status": 0, "current_operation": None, "admission_state": False}, {"status": ["PAUSED"]}, {"worker_state": 1},
]

PIPELINES = [
    {"job_id": "other", "active_blocking": 3, "active_blocking_age": 9},
    {"job_id": "j", "active_blocking": 1, "active_blocking_age": 2.5, "last_operation": "decode"},
    {"job_id": "j", "active_blocking": 5, "active_blocking_age": 99},
]
OBSERVATIONS = [
    None, {}, {"active_blocking": 0, "active_blocking_age": 4}, {"active_blocking": 1}, {"active_blocking": 2, "active_blocking_age": -3},
    {"active_blocking": "2", "active_blocking_age": "1.5"}, {"active_blocking": " 1_0 ", "active_blocking_age": "1_000.25"},
    {"active_blocking": "1.5", "active_blocking_age": 1}, {"active_blocking": 1.9, "active_blocking_age": 1}, {"active_blocking": 0.6, "active_blocking_age": 1},
    {"active_blocking": "-", "active_blocking_age": 1}, {"active_blocking": 1, "active_blocking_age": "-Infinity"}, {"active_blocking": True, "active_blocking_age": True},
    {"active_blocking": [1], "active_blocking_age": 1}, {"active_blocking": 1, "active_blocking_age": "nan"}, {"active_blocking": 1, "active_blocking_age": "-inf"},
    {"active_blocking": 1, "active_blocking_age": "abc"}, {"active_blocking": 1, "active_blocking_age": {"a": 1}}, {"active_blocking": -1, "active_blocking_age": 3},
    {"active_blocking": "", "active_blocking_age": ""}, {"active_blocking": "1__0", "active_blocking_age": 1}, {"active_blocking": 1, "active_blocking_age": "1e2"},
    {"active_blocking": 1, "active_blocking_age": "_1"}, {"active_blocking": "+3", "active_blocking_age": " .5 "},
]

DETAILS = [
    {}, {"detail": None}, {"detail": ""}, {"detail": "{}"}, {"detail": '{"a": 1}'}, {"detail": "[1, 2]"}, {"detail": "not json"},
    {"detail": '"text"'}, {"detail": {"b": 2}}, {"detail": 5}, {"detail": 0},
]

PARENTS = [
    [{"detail": '{"parent_job_id": " p1 "}'}, None],
    [{"detail": '{"parent_transfer_job_id": "t1"}'}, None],
    [{"detail": '{"parent_job_id": "", "parent_transfer_job_id": "t2"}'}, None],
    [{"detail": '{"parent_job_id": 7}'}, None],
    [{"id": "c1"}, {"parent_job_id": " sup "}],
    [{"job_id": "c2"}, {"parent_job_id": "sup2"}],
    [{"id": "", "job_id": "c3"}, {"parent_job_id": "sup3"}],
    [{"id": "c4"}, None],
    [{"id": "c5"}, "raise"],
    [{"id": "c6"}, ["not", "a", "dict"]],
    [{"id": "c7"}, {"parent_job_id": None}],
    [{}, {"parent_job_id": "ignored"}],
    [{"id": "  "}, {"parent_job_id": "ignored"}],
    [{"id": "c8", "detail": '{"parent_job_id": "p8"}'}, {"parent_job_id": "other"}],
]

LIVE = {"status": "RUNNING", "execution_id": "e1"}
EXECUTIONS = [
    [LIVE, True, False, {"execution_id": "e1"}],
    [{**LIVE, "status": "pausing"}, True, False, {"execution_id": "e1"}],
    [{**LIVE, "status": "QUEUED"}, True, False, {"execution_id": "e1"}],
    [LIVE, False, False, {"execution_id": "e1"}],
    [LIVE, False, True, {"execution_id": "e1"}],
    [LIVE, "raise", True, {"execution_id": "e1"}],
    [LIVE, True, "raise", {"execution_id": "e1"}],
    [LIVE, True, False, {"execution_id": "e2"}],
    [LIVE, True, False, None],
    [LIVE, True, False, "not a dict"],
    [{"status": "RUNNING"}, True, False, {"execution_id": ""}],
    [{**LIVE, "execution_id": " e1 "}, True, False, {"execution_id": "e1"}],
    [{**LIVE, "lease_expires_at": "2031-03-08T06:28:00+00:00"}, True, False, {"execution_id": "e1"}],
    [{**LIVE, "lease_expires_at": "2031-03-08T06:27:00Z"}, True, False, {"execution_id": "e1"}],
    [{**LIVE, "lease_expires_at": "2031-03-08T06:26:59"}, True, False, {"execution_id": "e1"}],
    [{**LIVE, "lease_expires_at": "2031-03-08T08:26:00+02:00"}, True, False, {"execution_id": "e1"}],
    [{**LIVE, "lease_expires_at": "garbage"}, True, False, {"execution_id": "e1"}],
    [LIVE, True, False, {"execution_id": "e1", "lease_expires_at": "2031-03-08T06:00:00+00:00"}],
    [{**LIVE, "lease_expires_at": "2031-03-08T07:00:00+00:00"}, True, False, {"execution_id": "e1", "lease_expires_at": "2031-03-08T06:00:00+00:00"}],
    [{**LIVE, "lease_expires_at": ""}, True, False, {"execution_id": "e1", "lease_expires_at": "2031-03-08T06:00:00+00:00"}],
]

IDLE = [
    ["j", {"status": "PAUSED"}, None, None],
    ["j", {"status": "INTERRUPTED"}, False, None],
    ["j", {"status": "RECOVERING"}, True, None],
    ["j", {"status": "RECOVERING"}, None, None],
    ["j", {"status": "PAUSED"}, "raise", None],
    ["j", {"status": "paused"}, None, None],
    ["j", {"status": "RUNNING"}, None, None],
    ["j", {"status": "PAUSED"}, None, {"job_id": "j", "running": True}],
    ["j", {"status": "PAUSED"}, None, {"job_id": "j", "running": False}],
    ["j", {"status": "PAUSED"}, None, {"job_id": "k", "running": True}],
    ["j", {"status": "PAUSED"}, None, {}],
]

JOB_TYPES = ["DEFAULT", "BACKUP_CREATE", "TELEGRAM_TRANSFER", "MEDIA_MANAGER", "UPLOAD_LOCAL", "CONTENT_AUTOMATION", "METADATA_ASSETS",
             "METADATA_SYNC", "SUGGESTION_SCAN", "ENTITY_IMAGE_SYNC", "THUMBNAIL_INDEXER", "METADATA_CHANNEL_PIPELINE", "ASSET_PREFETCH",
             "PREVIEW_PREFETCH", "COLLECTION", "backup_create"]


def policy_dict(p):
    return {k: float(getattr(p, k)) for k in CUSTOM}


def entry_dict(e):
    out = {k: getattr(e, k) for k in ("name", "kind", "started_at", "last_heartbeat", "last_progress", "last_activity", "heartbeat_count",
                                      "progress_count", "consecutive_failures", "state", "last_reason", "last_action", "last_action_at",
                                      "recovery_generation", "metadata")}
    out["policy"] = policy_dict(e.policy)
    return out


def registry_scenario(steps):
    clock = [0.0]
    real_time = wd.time
    wd.time = types.SimpleNamespace(monotonic=lambda: clock[0], time=real_time.time)
    try:
        mgr = wd.WatchdogManager(None)
        reg = mgr.registry
        plain_register = reg.register

        def register(name, **kw):
            entry = plain_register(name, **kw)
            entry.started_at = entry.last_heartbeat = entry.last_progress = entry.last_activity = clock[0]
            return entry
        reg.register = register
        out = []
        for step in steps:
            op, args = step[0], step[1:]
            if op != "unregister":
                clock[0] = args[-1]
            answer = None
            if op == "register_job":
                mgr.register_job(args[0], args[1], replace=args[2])
            elif op == "register":
                policy = wd.WatchdogPolicy(**args[2]) if args[2] else None
                reg.register(args[0], kind=args[1], policy=policy, metadata=args[3])
            elif op == "heartbeat":
                reg.heartbeat(args[0], progress=args[1], activity=args[2], reason=args[3], metadata=args[4])
            elif op == "progress":
                reg.progress(args[0], reason=args[1], metadata=args[2])
            elif op == "fail":
                reg.fail(args[0], args[1], metadata=args[2])
            elif op == "mark_action":
                reg.mark_action(args[0], args[1])
            elif op == "unregister":
                reg.unregister(args[0])
            elif op == "evaluate":
                answer = reg.evaluate(args[0], now=args[3], active_blocking_age=args[1], waiting=args[2])
            elif op == "snapshot":
                answer = reg.snapshot()
            else:
                raise ValueError(op)
            record = {"step": step, "answer": answer, "entries": [entry_dict(e) for e in reg._items.values()]}
            out.append(json.loads(json.dumps(record)))  # a copy: later steps change the entries
        return out
    finally:
        wd.time = real_time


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


class FakeDT(_dt.datetime):
    @classmethod
    def now(cls, tz=None):
        return _dt.datetime.fromisoformat(NOW_UTC).astimezone(tz)


def observations():
    out = {}
    mgr = wd.WatchdogManager(types.SimpleNamespace())
    out["waiting_operation"] = [{"job": j, "answer": mgr._waiting_operation(j)} for j in WAITING]

    mgr.manager.pipeline_snapshot = lambda: PIPELINES
    out["pipelines"] = PIPELINES
    out["pipeline_job_ids"] = [{"job_id": j, "answer": mgr._active_blocking_age(j)} for j in ("j", "other", "none")]
    cases = []
    for obs in OBSERVATIONS:
        mgr.manager.pipeline_snapshot = lambda obs=obs: [] if obs is None else [{**obs, "job_id": "x"}]
        cases.append({"observation": obs, "answer": mgr._active_blocking_age("x")})
    out["active_blocking_age"] = cases

    def broken():
        raise RuntimeError("no pipelines")
    mgr.manager.pipeline_snapshot = broken
    out["pipeline_snapshot_raises"] = mgr._active_blocking_age("x")

    out["job_detail"] = [{"job": j, "answer": wd.WatchdogManager._job_detail(j)} for j in DETAILS]

    cases = []
    for job, record in PARENTS:
        def lookup(_jid, record=record):
            if record == "raise":
                raise RuntimeError("lookup failed")
            return record
        mgr.manager.supervised_child = lookup
        cases.append({"job": job, "supervised": record, "answer": mgr._parent_job_id(job)})
    out["parent_job_id"] = cases

    real_dt = wd.datetime
    wd.datetime = FakeDT
    try:
        cases = []
        for job, task, process, execution in EXECUTIONS:
            mgr.manager.running = {"j": Alive(task)}
            mgr.manager.isolated_processes = {"j": Alive(process)} if process else {}
            mgr.manager._execution_context = {"j": execution}
            cases.append({"job": job, "task": task, "process": process, "execution": execution, "answer": mgr._execution_is_live("j", job)})
        out["execution_is_live"] = {"now": NOW_UTC, "cases": cases}
    finally:
        wd.datetime = real_dt

    cases = []
    for jid, job, process, runner in IDLE:
        mgr.manager.isolated_processes = {} if process is None else {jid: Alive(process)}
        mgr._runner_snapshot = lambda runner=runner: runner
        cases.append({"job_id": jid, "job": job, "process": process, "runner": runner, "answer": mgr._idle_for_operator(jid, job)})
    out["idle_for_operator"] = cases

    out["policies"] = {t: policy_dict(wd.DEFAULT_POLICIES.get(t, wd.DEFAULT_POLICIES["DEFAULT"])) for t in JOB_TYPES}
    grace = []
    real = config.WATCHDOG_UNRECOVERED_GRACE_SECONDS
    try:
        for value in (60.0, 0.0, 0.5, 1.0, 120.0, -5.0):
            config.WATCHDOG_UNRECOVERED_GRACE_SECONDS = value
            grace.append([value, wd._unrecovered_grace_seconds({})])
    finally:
        config.WATCHDOG_UNRECOVERED_GRACE_SECONDS = real
    out["grace"] = grace
    return out


def build():
    return {"registry": {name: registry_scenario(steps) for name, steps in REGISTRY.items()}, **observations()}


def main():
    text = json.dumps(build(), ensure_ascii=False, indent=1) + "\n"
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT.relative_to(ROOT)} is out of date: run python tools/parity/gen_watchdog_vectors.py")
        print("watchdog vectors are up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT.relative_to(ROOT), f"({len(text) // 1024} KiB)")


if __name__ == "__main__":
    main()
