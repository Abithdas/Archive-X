"""The Python side of the PythonEngine adapter (`telegram_archive/jobs/engine_host.py`): a run's conversation with the Rust manager, in
the order `_run_locked_impl` keeps, and the operator's controls pushed into the manager's own sets."""
import asyncio
import os
import sys
import tempfile
from pathlib import Path

root = str(Path(__file__).resolve().parents[2])
os.environ.update(ARCHIVE_X_DATA_DIR=tempfile.mkdtemp(prefix="axhost_"), ARCHIVE_X_AUTO_OPEN_BROWSER="0")
sys.path.insert(0, root)

KIND = "ENGINE_HOST_PROBE"


def _host():
    from telegram_archive.core.database import Database
    from telegram_archive.jobs.engine_host import EngineHost
    from telegram_archive.jobs.manager import JobManager
    db = Database()
    jobs = JobManager(db, None, None, resources=None)
    return db, jobs, EngineHost(jobs)


def _job(db):
    jid = db.create_job(KIND, "", "", False)
    db.update_job(jid, status="RUNNING")
    return jid


async def _next(host, jid, after):
    got = await host.events(jid, after, timeout=5)
    assert got["known"], got
    assert got["events"], "an event within 5 s"
    return got["events"]


async def _until(host, jid, name, seen):
    """The run's event `name` (each comes once a run), reading on until it comes; `seen` gathers what was read."""
    while True:
        found = [e for e in seen if e["event"] == name]
        if found:
            return found[-1]
        events = await _next(host, jid, seen[-1]["seq"] if seen else 0)
        seen.extend(events)


def _with_engine(engine):
    from telegram_archive.jobs import engine_host
    engine_host.ENGINES[KIND] = engine


def _run(coro):
    return asyncio.run(coro)


def test_a_run_waits_for_go_and_for_settled_in_the_managers_order():
    db, jobs, host = _host()
    ran = []

    async def engine(ctx):
        await ctx.checkpoint()
        ran.append(ctx.job_id)
    _with_engine(engine)

    async def go():
        jid = _job(db)
        assert host.start(jid) == {"started": True}
        assert host.start(jid) == {"started": False, "reason": "running"}
        seen = []
        taken = await _until(host, jid, "slots_taken", seen)
        assert taken["isolated"] is False and taken["seq"] == 1
        await asyncio.sleep(0.2)
        assert ran == [], "the engine waits for go"
        assert host.advance(jid, "go") == {"ok": True}
        outcome = await _until(host, jid, "outcome", seen)
        assert outcome["kind"] == "returned" and ran == [jid]
        await asyncio.sleep(0.2)
        assert not [e for e in seen if e["event"] == "drained"], "the drain waits for settled"
        host.advance(jid, "settled")
        drained = await _until(host, jid, "drained", seen)
        assert drained["drained"] is True
        await _until(host, jid, "done", seen)
        assert [e["seq"] for e in seen] == list(range(1, len(seen) + 1))
        assert (await host.events(jid, 0, timeout=0))["known"] is False, "a run is forgotten once its end was read"
        assert host.advance(jid, "go") == {"ok": False}
        assert host.advance("nobody", "go") == {"ok": False}
    _run(go())


def test_what_an_engine_raised_is_told_as_the_manager_classifies_it():
    db, jobs, host = _host()
    errors = iter([ValueError("bad input"), TimeoutError("slow"), ConnectionResetError("reset"), RuntimeError("other")])

    async def engine(ctx):
        raise next(errors)
    _with_engine(engine)

    async def go():
        got = []
        for _ in range(4):
            jid = _job(db)
            host.start(jid)
            seen = []
            await _until(host, jid, "slots_taken", seen)
            host.advance(jid, "go")
            outcome = await _until(host, jid, "outcome", seen)
            host.advance(jid, "settled")
            await _until(host, jid, "done", seen)
            f = outcome["failure"]
            assert outcome["kind"] == "raised" and "Traceback" in f["traceback"] and isinstance(outcome["pipeline"], dict)
            got.append((f["type"], f["message"], f["is_timeout"], f["is_os_error"], f["is_input_error"]))
        assert got == [("ValueError", "bad input", False, False, True), ("TimeoutError", "slow", True, True, False),
                       ("ConnectionResetError", "reset", False, True, False), ("RuntimeError", "other", False, False, False)]
    _run(go())


def test_the_operators_controls_reach_the_engine():
    db, jobs, host = _host()
    steps = []

    async def engine(ctx):
        while True:
            steps.append("checkpoint")
            await ctx.checkpoint()
            await asyncio.sleep(0.05)
    _with_engine(engine)

    async def go():
        # stop
        jid = _job(db)
        host.start(jid)
        seen = []
        await _until(host, jid, "slots_taken", seen)
        host.advance(jid, "go")
        await asyncio.sleep(0.2)
        host.control(job_id=jid, cancel=True)
        assert (await _until(host, jid, "outcome", seen))["kind"] == "cancelled"
        host.advance(jid, "settled")
        await _until(host, jid, "done", seen)
        assert jid not in jobs._cancelled, "the run's end lets go of its controls"

        # skip: the engine consumes it, and the manager is told
        jid = _job(db)
        host.start(jid)
        seen = []
        await _until(host, jid, "slots_taken", seen)
        host.advance(jid, "go")
        await asyncio.sleep(0.2)
        host.control(job_id=jid, skip=True)
        assert (await _until(host, jid, "outcome", seen))["kind"] == "skipped"
        assert [e["event"] for e in seen][-2:] == ["skip_cleared", "outcome"]
        assert jid not in jobs._skip_current
        host.advance(jid, "settled")
        await _until(host, jid, "done", seen)

        # pause all, then resume: the job waits, marked PAUSED, and goes on RUNNING
        jid = _job(db)
        assert host.control(paused_all=True)["paused_all"] is True
        host.start(jid)
        seen = []
        await _until(host, jid, "slots_taken", seen)
        host.advance(jid, "go")
        await asyncio.sleep(0.8)
        assert db.get_job(jid)["status"] == "PAUSED"
        before = len(steps)
        await asyncio.sleep(0.6)
        assert len(steps) == before, "no checkpoint passes while paused"
        host.control(paused_all=False)
        await asyncio.sleep(1.0)
        assert len(steps) > before and db.get_job(jid)["status"] == "RUNNING"
        host.control(job_id=jid, pause=True)
        await asyncio.sleep(0.8)
        assert db.get_job(jid)["status"] == "PAUSED"
        host.control(job_id=jid, cancel=True)
        assert (await _until(host, jid, "outcome", seen))["kind"] == "cancelled", "a stop wins over a pause"
        host.advance(jid, "settled")
        await _until(host, jid, "done", seen)
        assert host.control(job_id=jid, cancel=False, pause=False, skip=False) == {"paused_all": False, "running": []}
    _run(go())


def test_a_job_without_an_engine_and_a_shutdown():
    db, jobs, host = _host()
    from telegram_archive.jobs import engine_host
    engine_host.ENGINES.pop(KIND, None)

    async def go():
        jid = _job(db)
        host.start(jid)
        seen = []
        assert (await _until(host, jid, "outcome", seen))["kind"] == "no_engine"
        await _until(host, jid, "done", seen)

        async def engine(ctx):
            await asyncio.sleep(30)
        _with_engine(engine)
        jid = _job(db)
        host.start(jid)
        seen = []
        await _until(host, jid, "slots_taken", seen)
        host.advance(jid, "go")
        await asyncio.sleep(0.1)
        await host.stop()
        events = (await host.events(jid, seen[-1]["seq"], timeout=0))["events"]
        assert [e["event"] for e in events] == ["outcome", "drained", "done"] and events[0]["kind"] == "shutdown", events
        # a shutdown does not wait for settled: the job stays as it is for the next start
    _run(go())


def test_abort_ends_a_run_as_a_shutdown_and_terminate_ends_an_isolated_child():
    db, jobs, host = _host()

    async def engine(ctx):
        await asyncio.sleep(30)
    _with_engine(engine)

    class Child:
        alive, ended = True, 0

        def is_alive(self):
            return self.alive

        def terminate(self):
            self.ended += 1
            self.alive = False

    async def go():
        jid = _job(db)
        host.start(jid)
        seen = []
        await _until(host, jid, "slots_taken", seen)
        host.advance(jid, "go")
        await asyncio.sleep(0.05)
        child = Child()
        jobs.isolated_processes[jid] = child
        host.control(job_id=jid, terminate=True)
        host.control(job_id=jid, terminate=True)
        assert child.ended == 1, "a child already gone is not ended again"
        host.control(job_id=jid, abort=True)
        assert (await _until(host, jid, "outcome", seen))["kind"] == "shutdown"
        await _until(host, jid, "done", seen)
        assert not [e for e in seen if e["event"] == "outcome" and e["kind"] != "shutdown"]
        host.control(job_id="gone", abort=True, terminate=True)  # nothing running: nothing to do
    _run(go())


def test_a_manager_that_never_says_go_leaves_the_job_for_the_next_start(monkeypatch):
    db, jobs, host = _host()
    from telegram_archive.jobs import engine_host
    monkeypatch.setattr(engine_host, "STEP_TIMEOUT", 0.3)

    async def engine(ctx):
        raise AssertionError("never runs")
    _with_engine(engine)

    async def go():
        jid = _job(db)
        host.start(jid)
        seen = []
        assert (await _until(host, jid, "outcome", seen))["kind"] == "shutdown"
        await _until(host, jid, "done", seen)
    _run(go())


def test_the_watchdog_feed_carries_what_the_engines_beat():
    from telegram_archive.jobs import engine_host
    db, jobs, host = _host()

    async def engine(ctx):
        ctx.watchdog.heartbeat(ctx.job_id, progress=True, reason="item done", metadata={"item": 1, "odd": {1, 2}})
        ctx.watchdog.registry.fail("dependency:example", "gone", metadata={"why": float("nan")})
        ctx.watchdog.register_job("child-1", "METADATA_SYNC")
        ctx.watchdog.unregister_job("child-1")
    _with_engine(engine)

    async def go():
        jid = _job(db)
        host.start(jid)
        seen = []
        await _until(host, jid, "slots_taken", seen)
        host.advance(jid, "go")
        await _until(host, jid, "outcome", seen)
        host.advance(jid, "settled")
        await _until(host, jid, "done", seen)
        got = host.watch(0)
        ops = [(e["op"], e["name"]) for e in got["events"]]
        # the host's own registration of the run's clock is not there: the Rust manager keeps that clock itself
        fresh = [e for e in got["events"] if e["op"] == "register_job" and e["name"] == jid and e["replace"]]
        assert not fresh and ("unregister_job", jid) not in ops, ops   # (`JobContext`'s own keeps the clock it finds)
        beat = next(e for e in got["events"] if e["op"] == "heartbeat" and e["name"] == jid)
        assert beat["progress"] is True and beat["reason"] == "item done" and beat["metadata"]["item"] == 1
        assert sorted(beat["metadata"]["odd"]) == [1, 2] and beat["age"] >= 0
        fail = next(e for e in got["events"] if e["op"] == "fail")
        assert fail["metadata"] == {"why": None}, "what JSON cannot carry is left out"
        assert ("register_job", "child-1") in ops and ("unregister_job", "child-1") in ops
        assert got["last"] == got["events"][-1]["seq"] and got["missed"] is False
        assert host.watch(got["last"])["events"] == []
        assert got["telegram"] is None and got["processes"] == {} and isinstance(got["pipelines"], list)
        assert jobs.watchdogs.registry.get(jid) is None, "the run's clock was let go as before"
    _run(go())

    feed = engine_host.WatchFeed(limit=3)
    for n in range(5):
        feed.record("heartbeat", f"j{n}")
    assert [e["seq"] for e in feed.since(0)["events"]] == [3, 4, 5] and feed.since(0)["missed"] is True
    assert feed.since(2)["missed"] is False and feed.since(5) == {"events": [], "last": 5, "missed": False}


def test_the_telegram_state_the_tick_reads():
    from telegram_archive.jobs.engine_host import _telegram_state

    class Client:
        def __init__(self, up):
            self.up = up

        def is_connected(self):
            if self.up is None:
                raise RuntimeError("broken")
            return self.up

    class Tg:
        def __init__(self, connected, client):
            self.connected, self.client, self.status_text = connected, client, "Connected"
    assert _telegram_state(None) is None
    assert _telegram_state(Tg(True, Client(True))) == {"connected": True, "client_connected": True, "status_text": "Connected"}
    assert _telegram_state(Tg(True, Client(None)))["client_connected"] is False
    assert _telegram_state(Tg(False, Client(True)))["client_connected"] is False


def test_the_routes_are_the_front_doors_only(monkeypatch, tmp_path):
    from fastapi.testclient import TestClient
    from telegram_archive import config
    from telegram_archive.app import create_app
    from telegram_archive.core.database import Database
    monkeypatch.setattr(config, "SECRETS_PATH", tmp_path / "secrets.json")
    monkeypatch.setattr(config, "METADATA_KEYS_PATH", tmp_path / "provider_keys.json")
    monkeypatch.setenv("ARCHIVE_X_PROXY_KEY", "k" * 32)
    key = {"x-archive-x-internal": "k" * 32}
    db = Database()

    monkeypatch.delenv("ARCHIVE_X_RUST_JOBS", raising=False)
    c = TestClient(create_app(db=db), base_url="http://archive.test", client=("127.0.0.1", 5000))
    assert c.post("/internal/engine/run?job_id=x", headers=key).status_code == 404, "only while the Rust manager runs the jobs"

    monkeypatch.setenv("ARCHIVE_X_RUST_JOBS", "1")
    app = create_app(db=db)
    c = TestClient(app, base_url="http://archive.test", client=("127.0.0.1", 5000))
    assert c.post("/internal/engine/run?job_id=x").status_code == 404, "the shared secret"
    assert c.post("/internal/engine/run?job_id=x", headers={"x-archive-x-internal": "wrong"}).status_code == 404
    far = TestClient(app, base_url="http://archive.test", client=("10.0.0.5", 5000))
    assert far.post("/internal/engine/run?job_id=x", headers=key).status_code == 404, "from this PC"
    assert c.post("/internal/engine/run", headers=key).status_code == 400
    assert c.get("/internal/engine/events?job_id=x&after=no", headers=key).status_code == 400
    assert c.get("/internal/engine/events?job_id=x&timeout=nan", headers=key).status_code == 400
    assert c.get("/internal/engine/events?job_id=x&timeout=0", headers=key).json() == {"known": False, "events": []}
    assert c.post("/internal/engine/advance?job_id=x&step=go", headers=key).json() == {"ok": False}
    assert c.post("/internal/engine/control", headers=key, json=[1]).status_code == 400
    assert c.post("/internal/engine/control", headers=key, json={"paused_all": "yes"}).status_code == 400
    assert c.post("/internal/engine/control", headers=key, json={"job_id": 5}).status_code == 400
    assert c.post("/internal/engine/control", headers=key, json={"paused_all": True}).json() == {"paused_all": True, "running": []}
    assert c.post("/internal/engine/control", headers=key, json={"job_id": "j", "cancel": True}).json()["paused_all"] is True
    assert c.post("/internal/engine/control", headers=key, json={"job_id": "j", "abort": "yes"}).status_code == 400
    assert c.get("/internal/engine/watch?after=x", headers=key).status_code == 400
    assert c.get("/internal/engine/watch", headers=key).json()["events"] is not None
    assert c.get("/internal/engine/watch").status_code == 404
