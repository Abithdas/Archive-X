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
    plain = create_app(db=db)
    assert not hasattr(plain.state, "before_exit"), "without the switch the exit has nothing to ask first"
    c = TestClient(plain, base_url="http://archive.test", client=("127.0.0.1", 5000))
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


def test_the_claim_hands_the_jobs_over_and_what_this_process_asks_reaches_the_manager():
    db, jobs, host = _host()
    jobs.engine_host = host
    jid = db.create_job(KIND, "", "", False)
    jobs.submit(jid)
    assert jobs._pending_before_start == [jid], "before the claim a submit waits, as before the manager's start"
    assert jobs._rust_manager() is None

    async def answer_next(after, value=None, *, ok=True, error=""):
        got = await host.requests.since(after, timeout=5)
        assert got["requests"], "a request within 5 s"
        r = got["requests"][-1]
        host.requests.answer(r["id"], ok=ok, value=value, error=error)
        return r

    async def go():
        claim = host.claim()
        assert claim["claimed"] is True and claim["launch_id"] == jobs.recovery.launch_id and claim["db_path"] == str(db.path)
        assert len(claim["temp_roots"]) == 2
        assert jobs._pending_before_start == [], "the queued rows are the manager's to read"
        assert host.claim()["claimed"] is True, "a second claim (a front door started again) is answered the same"
        assert jobs._rust_manager() is host and host.active()
        assert (await host.requests.since(0, timeout=0))["requests"] == []

        jobs.submit(jid)
        got = await host.requests.since(0, timeout=1)
        assert got["requests"] == [{"id": 1, "op": "submit", "job_id": jid, "wait": False}] and got["last"] == 1
        assert (await host.requests.since(1, timeout=0))["requests"] == [], "what was read is let go"

        # a caller on a worker thread waits for the answer; a refusal is Python's ValueError
        loop = asyncio.get_running_loop()
        waiting = loop.run_in_executor(None, jobs.pause_job, jid)
        r = await answer_next(1, "PAUSED")
        assert r["op"] == "pause_job" and r["wait"] is True and r["job_id"] == jid
        assert await waiting == "PAUSED"
        waiting = loop.run_in_executor(None, jobs.resume_job, jid)
        await answer_next(r["id"], ok=False, error="Job cannot be resumed from QUEUED")
        try:
            await waiting
            raise AssertionError("refused")
        except ValueError as exc:
            assert str(exc) == "Job cannot be resumed from QUEUED"
        try:
            await loop.run_in_executor(None, jobs.cancel, "nobody")
            raise AssertionError("refused")
        except ValueError as exc:
            assert str(exc) == "Job not found", "a missing job is refused here, at once"

        # on the event loop nobody can wait: the request is sent and the status now is the answer
        db.update_job(jid, status="RUNNING")
        mark = host.requests.seq
        assert jobs.cancel(jid) == "RUNNING"
        sent = (await host.requests.since(mark, timeout=1))["requests"]
        assert [(x["op"], x["wait"]) for x in sent] == [("cancel", False)]
        # a route on the loop that needs the state reached waits for it
        stopping = asyncio.create_task(jobs.cancel_and_wait(jid))
        r = await answer_next(sent[-1]["id"], "CANCEL_REQUESTED")
        assert r["op"] == "cancel" and await stopping == "CANCEL_REQUESTED"
        recovering = asyncio.create_task(jobs.recover_job(jid))
        r = await answer_next(r["id"], {"ok": True, "action": "recovered", "status": "QUEUED"})
        assert await recovering == {"ok": True, "action": "recovered", "status": "QUEUED"}

        jobs.skip_current(jid)
        jobs.pause()
        jobs.resume()
        sent = (await host.requests.since(r["id"], timeout=1))["requests"]
        assert [(x["op"], x.get("paused")) for x in sent] == [("skip_current", None), ("set_paused", True), ("set_paused", False)]
        assert jid not in jobs._skip_current, "the manager pushes the skip back into the set"
        assert host.requests.answer(999, ok=True) is False, "an answer nobody waits for"
    _run(go())


def _logged(db, text):
    db.flush_event_buffer()
    with db.lock:
        return db.conn.execute("SELECT 1 FROM events WHERE message LIKE ?", (f"%{text}%",)).fetchone() is not None


def test_a_backend_that_is_never_claimed_runs_the_jobs_itself():
    db, jobs, host = _host()
    jobs.engine_host = host

    async def go():
        assert await host.claim_or_fall_back(timeout=0.05) is False
        assert jobs.engine_host is None and jobs.queue is not None, "its own manager started"
        assert host.claim()["claimed"] is False, "a claim that comes too late is refused"
        assert not host.active() and host.release("late") is False
        await jobs.stop()
    _run(go())
    assert _logged(db, "did not take the jobs")


def test_jobs_the_front_door_could_not_start_go_back_to_the_backend():
    db, jobs, host = _host()
    jobs.engine_host = host

    async def go():
        host.claim()
        waiting = asyncio.create_task(host.claim_or_fall_back(timeout=5))
        assert await waiting is True
        assert host.release("database locked") is True
        assert jobs.engine_host is None and jobs.queue is not None
        assert host.release("again") is False
        await jobs.stop()
    _run(go())
    assert _logged(db, "gave the jobs back (database locked)")


def test_requests_that_were_never_read_are_let_go():
    from telegram_archive.jobs.engine_host import Requests
    r = Requests(limit=2)
    waited = r.post("cancel", wait=True, job_id="a")
    r.post("submit", job_id="b")
    r.post("submit", job_id="c")
    assert [x["job_id"] for x in r.items] == ["b", "c"]
    try:
        waited.result(timeout=0)
        raise AssertionError("let go")
    except RuntimeError as exc:
        assert "did not read" in str(exc)


def test_an_error_the_manager_logged_keeps_its_type():
    from telegram_archive.jobs.engine_host import ManagerError
    e = ManagerError.of("ValueError: no such job")
    assert type(e).__name__ == "ValueError" and str(e) == "no such job"
    e = ManagerError.of("not a type: x")
    assert type(e).__name__ == "RuntimeError" and str(e) == "not a type: x"


def test_the_media_manager_runner_as_the_manager_reads_and_moves_it(monkeypatch):
    from telegram_archive.jobs.engine_host import EngineHost
    from telegram_archive.media_manager import runner as runner_module

    class Fake:
        def __init__(self):
            self.job_id, self.last_job_id, self.running, self.error, self.completed, self.seq = "j1", "j0", True, None, None, 3
            self.done = []

        def snapshot(self, since=0):
            return {"job_id": self.job_id, "running": self.running, "last_heartbeat_age": 1.5, "seq": self.seq, "lines": []}

        def pause(self):
            self.done.append("pause")

        def resume(self):
            self.done.append("resume")

        def stop(self):
            self.done.append("stop")
    fake = Fake()
    monkeypatch.setattr(runner_module, "RUNNER", fake)
    assert EngineHost.runner_state() == {"last_job_id": "j0", "running": True, "error": None, "finished": True,
                                         "snapshot": {"job_id": "j1", "running": True, "last_heartbeat_age": 1.5, "seq": 3}}
    fake.error, fake.seq = RuntimeError("boom"), 0
    assert EngineHost.runner_state()["error"] == "boom" and EngineHost.runner_state()["finished"] is False
    assert EngineHost.runner_action("pause", "j1") and EngineHost.runner_action("resume", "j0") and EngineHost.runner_action("stop", "j1")
    assert not EngineHost.runner_action("pause", "other"), "only for the runner's current or last job"
    assert not EngineHost.runner_action("jump", "j1")
    assert EngineHost.runner_action("stop", None), "the manager is stopping: stop it if it runs"
    fake.running = False
    assert not EngineHost.runner_action("stop", None)
    assert fake.done == ["pause", "resume", "stop", "stop"]


def test_the_claim_requests_runner_and_log_routes(monkeypatch, tmp_path):
    from fastapi.testclient import TestClient
    from telegram_archive import config
    from telegram_archive.app import create_app
    from telegram_archive.core.database import Database
    monkeypatch.setattr(config, "SECRETS_PATH", tmp_path / "secrets.json")
    monkeypatch.setattr(config, "METADATA_KEYS_PATH", tmp_path / "provider_keys.json")
    monkeypatch.setenv("ARCHIVE_X_PROXY_KEY", "k" * 32)
    monkeypatch.setenv("ARCHIVE_X_RUST_JOBS", "1")
    key = {"x-archive-x-internal": "k" * 32}
    db = Database()
    app = create_app(db=db)
    c = TestClient(app, base_url="http://archive.test", client=("127.0.0.1", 5000))
    for method, path in (("post", "/internal/engine/claim"), ("get", "/internal/engine/requests"), ("post", "/internal/engine/answer"),
                         ("get", "/internal/engine/runner"), ("post", "/internal/engine/runner"), ("post", "/internal/engine/log"),
                         ("post", "/internal/engine/release"), ("get", "/internal/engine/pipelines"), ("post", "/internal/engine/upload-folder")):
        assert getattr(c, method)(path).status_code == 404, f"{path}: the front door's only"
    claim = c.post("/internal/engine/claim", headers=key).json()
    assert claim["claimed"] is True and claim["db_path"] == str(db.path)
    assert app.state.before_exit == app.state.jobs.engine_host.stop_manager, "the exit has the manager stop first"
    assert c.get("/internal/engine/requests?after=x", headers=key).status_code == 400
    assert c.get("/internal/engine/requests?timeout=nan", headers=key).status_code == 400
    assert c.get("/internal/engine/requests?timeout=0", headers=key).json() == {"requests": [], "last": 0}
    assert c.post("/internal/engine/answer", headers=key, json={"id": "1", "ok": True}).status_code == 400
    assert c.post("/internal/engine/answer", headers=key, json={"id": True, "ok": True}).status_code == 400
    assert c.post("/internal/engine/answer", headers=key, json={"id": 1, "ok": False, "error": 5}).status_code == 400
    assert c.post("/internal/engine/answer", headers=key, json={"id": 1, "ok": True}).json() == {"ok": True, "known": False}
    assert set(c.get("/internal/engine/runner", headers=key).json()) == {"last_job_id", "running", "error", "finished", "snapshot"}
    assert c.post("/internal/engine/runner", headers=key, json={"action": "jump"}).status_code == 400
    assert c.post("/internal/engine/runner", headers=key, json={"action": "stop", "job_id": 5}).status_code == 400
    assert c.post("/internal/engine/runner", headers=key, json={"action": "pause", "job_id": "nobody"}).json() == {"ok": True, "done": False}
    assert c.post("/internal/engine/log", headers=key, json={"message": ""}).status_code == 400
    assert c.post("/internal/engine/log", headers=key, json={"message": "m", "level": "LOUD"}).status_code == 400
    assert c.post("/internal/engine/log", headers=key, json={"message": "m", "details": [1]}).status_code == 400
    assert c.post("/internal/engine/log", headers=key, json={"message": "m", "job_id": 7}).status_code == 400
    body = {"message": "Probe failed hard", "level": "ERROR", "event": "job.probe", "job_id": "jx", "operation": "Probe",
            "details": {"n": 1}, "error": "OSError: disk gone"}
    assert c.post("/internal/engine/log", headers=key, json=body).json() == {"ok": True}
    line = next(e for e in db.recent_events(50) if e.get("message") == "Probe failed hard")
    assert line["level"] == "ERROR"
    # a job that ended well is logged as SUCCESS, as Python's manager logs it
    done = {"message": "Backup & Restore · Backup completed", "level": "SUCCESS", "event": "job.completed", "job_id": "jx", "details": {}}
    assert c.post("/internal/engine/log", headers=key, json=done).json() == {"ok": True}
    assert next(e for e in db.recent_events(50) if e.get("message") == done["message"])["level"] == "SUCCESS"
    # what the job routes answered by the front door still ask of the backend
    assert c.get("/internal/engine/pipelines", headers=key).json() == {"pipelines": app.state.jobs.pipeline_snapshot()}
    assert c.post("/internal/engine/upload-folder", headers=key, json={"folder": 5}).status_code == 400
    assert c.post("/internal/engine/upload-folder", headers=key, json={"folder": str(tmp_path / "in")}).json() == {"ok": True}
    from telegram_archive.core import workspace_guard
    monkeypatch.setattr(workspace_guard, "content_automation_root", lambda _db: tmp_path)
    refused = c.post("/internal/engine/upload-folder", headers=key, json={"folder": str(tmp_path / "in")}).json()
    assert refused["ok"] is False and "Content Automation" in refused["reason"]
    from telegram_archive.core import shutdown_flag
    try:
        with TestClient(app, base_url="http://archive.test", client=("127.0.0.1", 5000)) as live:
            released = live.post("/internal/engine/release", headers=key, json={"reason": "test"}).json()
            assert released == {"ok": True, "released": True}
            assert live.post("/internal/engine/claim", headers=key).status_code == 404, "the jobs are this process's now"
    finally:
        shutdown_flag.STOPPING.clear()   # the app's exit raised it; the tests after this one start with it down


def test_the_status_parts_are_what_the_routes_read(monkeypatch, tmp_path):
    """What the front door asks of this process for `/api/status`, `/api/bootstrap` and `/api/diagnostics/summary` while its
    manager runs the jobs: each part as the route itself reads it."""
    from telegram_archive import config
    from telegram_archive.core.database import Database
    from test_screen_home import _client
    monkeypatch.setattr(config, "SECRETS_PATH", tmp_path / "secrets.json")
    monkeypatch.setattr(config, "METADATA_KEYS_PATH", tmp_path / "provider_keys.json")
    monkeypatch.setenv("ARCHIVE_X_PROXY_KEY", "k" * 32)
    monkeypatch.setenv("ARCHIVE_X_RUST_JOBS", "1")
    key = {"x-archive-x-internal": "k" * 32}
    db = Database(tmp_path / "parts.db")
    c = _client(db)
    assert c.get("/internal/engine/status-parts").status_code == 404, "the front door's only"
    assert c.get("/internal/engine/status-parts?for=everything", headers=key).status_code == 400
    parts = c.get("/internal/engine/status-parts?for=status", headers=key).json()
    status = c.get("/api/status").json()
    assert parts["content_mode"] == "sfw"
    for part, field in (("dashboard_stats", "stats"), ("data_versions", "data_versions"), ("resource_registry", "resource_registry"),
                        ("app_version", "version"), ("telegram_status", "telegram_status"), ("telegram_connected", "telegram_connected"),
                        ("governor", "governor"), ("execution_lanes", "execution_lanes"), ("resource_leases", "resource_leases")):
        assert parts[part] == status[field], part
    assert parts["telethon_available"] == status["telegram"]["available"]
    assert {k: v for k, v in parts["content_automation"].items() if k != "items"} == {k: v for k, v in status["content_automation"].items() if k != "items"}
    assert set(parts["orchestration"]) <= set(status["job_orchestration"]) and parts["playback_row"] is None
    pipeline = status["background_pipeline"]
    assert parts["enricher"] is None or parts["enricher"] == [pipeline["catalogue_pending"], pipeline["snapshot_pending"], pipeline["metadata_pending"]]
    for gone in ("watchdogs", "paused", "jobs", "settings", "observability"):
        assert gone not in parts, f"{gone} is the front door's own, or another route's"

    boot = c.get("/internal/engine/status-parts?for=bootstrap", headers=key).json()
    b = c.get("/api/bootstrap").json()
    assert boot["library_channels"] == b["channels"] and boot["preflight"] == b["preflight"] and boot["automation_config"] == b["automation"]
    assert boot["send_settings"] == b["settings"]["send"] and boot["is_default_login"] == b["settings"]["weblogin"]["default_login"]
    assert boot["settings"]["web_username"] == b["settings"]["weblogin"]["username"] and len(boot["settings"]) == 16
    assert boot["telegram_has_client"] is False and isinstance(boot["telegram_config"], dict)

    summary = c.get("/internal/engine/status-parts?for=summary", headers=key).json()
    s = c.get("/api/diagnostics/summary").json()
    assert summary["diagnostic_health"] == s["diagnostic_health"]
    assert set(summary["observability"]) | {"ignored_errors", "metadata_assets", "telegram_transfer", "content_automation", "diagnostic_health",
                                             "watchdogs", "active_jobs", "telegram"} == set(s)
    assert "channel_scans" not in summary, "the summary reads only what it needs"


def test_the_front_doors_watchdog_view_is_shown_while_it_runs_the_jobs(monkeypatch):
    """While the front door runs the jobs this process's watchdog does not evaluate them; what reads it here gets the front door's
    view, for as long as that view is fresh, and only once the jobs were handed over."""
    from telegram_archive.jobs import engine_host as eh
    db, jobs, host = _host()
    own = jobs.watchdogs.snapshot()
    view = {"overall": "HEALTHY", "jobs": [{"name": "j1", "kind": "job", "state": "HEALTHY", "reason": "progress"}]}
    host.take_watchdog_view(view)
    assert jobs.watchdogs.snapshot().keys() == own.keys() and jobs.watchdogs.snapshot()["jobs"] == own["jobs"], "not claimed: its own"
    host.claimed = True
    got = jobs.watchdogs.snapshot()
    assert got == view
    got["jobs"].clear()
    assert jobs.watchdogs.snapshot()["jobs"] == [{"name": "j1", "kind": "job", "state": "HEALTHY", "reason": "progress"}], "a copy: a reader cannot change the view"
    monkeypatch.setattr(eh, "WATCHDOG_VIEW_FRESH", 0.0)
    assert jobs.watchdogs.snapshot()["jobs"] == own["jobs"], "a stale view is not shown"
    monkeypatch.setattr(eh, "WATCHDOG_VIEW_FRESH", 10.0)
    host.fallen_back = True
    assert jobs.watchdogs.snapshot()["jobs"] == own["jobs"], "jobs given back: this process's own watchdog again"


def test_an_engine_the_front_door_started_counts_as_running():
    """The leaked-slot watch frees worker slots only when no engine runs: an engine run for the front door's manager is one."""
    from telegram_archive.jobs.engine_host import engines_running
    db, jobs, host = _host()
    jobs.engine_host = host
    assert not engines_running(jobs)

    async def go():
        gate = asyncio.Event()

        async def engine(ctx):
            await gate.wait()
        _with_engine(engine)
        jid = _job(db)
        host.claimed = True
        host.start(jid)
        await asyncio.sleep(0.05)
        running = engines_running(jobs)
        host.runs[jid].task.cancel()
        try:
            await host.runs[jid].task
        except BaseException:
            pass
        return running
    assert _run(go()) is True
    assert not engines_running(jobs), "the run ended"


def test_the_watchdog_view_route(monkeypatch, tmp_path):
    from fastapi.testclient import TestClient
    from telegram_archive import config
    from telegram_archive.app import create_app
    from telegram_archive.core.database import Database
    monkeypatch.setattr(config, "SECRETS_PATH", tmp_path / "secrets.json")
    monkeypatch.setattr(config, "METADATA_KEYS_PATH", tmp_path / "provider_keys.json")
    monkeypatch.setenv("ARCHIVE_X_PROXY_KEY", "k" * 32)
    monkeypatch.setenv("ARCHIVE_X_RUST_JOBS", "1")
    key = {"x-archive-x-internal": "k" * 32}
    db = Database(tmp_path / "wd.db")
    app = create_app(db=db)
    c = TestClient(app, base_url="http://archive.test", client=("127.0.0.1", 5000))
    view = {"overall": "DEGRADED", "jobs": [{"name": "j1", "kind": "job", "state": "DEGRADED", "reason": "slow"}]}
    assert c.post("/internal/engine/watchdogs", json={"snapshot": view}).status_code == 404, "the front door's only"
    for bad in ({"snapshot": []}, {"snapshot": {"jobs": {}}}, [], {"view": view}):
        assert c.post("/internal/engine/watchdogs", headers=key, json=bad).status_code == 400, bad
    assert c.post("/internal/engine/claim", headers=key).json()["claimed"] is True
    assert c.post("/internal/engine/watchdogs", headers=key, json={"snapshot": view}).json() == {"ok": True}
    assert app.state.jobs.watchdogs.snapshot() == view


def test_the_app_has_the_front_doors_manager_stop_before_it_exits():
    """The exit asks the front door's manager to stop while this process still serves its calls (`main.py` runs `before_exit` before the
    server stops): a manager that answers stopped, one that never reads the request is waited for only so long, and a backend that
    runs the jobs itself asks nothing."""
    db, jobs, host = _host()

    async def go():
        host.requests.bind(asyncio.get_running_loop())
        assert await host.stop_manager(timeout=0.2) is False, "not claimed: nothing to stop"
        assert (await host.requests.since(0, timeout=0))["requests"] == []
        host.claimed = True

        async def manager():
            got = await host.requests.since(0, timeout=5)
            r = got["requests"][-1]
            assert r["op"] == "stop" and r["wait"] is True
            host.requests.answer(r["id"], ok=True)
            return r["id"]
        reader = asyncio.ensure_future(manager())
        assert await host.stop_manager(timeout=5) is True
        last = await reader

        assert await host.stop_manager(timeout=0.2) is False, "nobody read it"
        line = next(e for e in db.recent_events(20) if "did not stop before the exit" in str(e.get("message")))
        assert line["level"] == "WARN"
        assert (await host.requests.since(last, timeout=0))["requests"][-1]["op"] == "stop"
        host.fallen_back = True
        assert await host.stop_manager(timeout=0.2) is False, "given back: this process stops its own"
    _run(go())


def test_the_exit_runs_before_exit_first_and_only_once(monkeypatch):
    """`main.py`'s exit: what the app must do while it still serves comes before the server's own exit, bounded, and a second ask
    (Exit app, the launcher and the parent watch can all ask) starts nothing more."""
    import threading
    from types import SimpleNamespace
    from telegram_archive import main

    async def go(before, wait=0.5):
        loop = asyncio.get_running_loop()
        server = SimpleNamespace(should_exit=False)
        seen = []

        async def before_exit():
            seen.append(("before", server.should_exit))
            await before()
        app = SimpleNamespace(state=SimpleNamespace(before_exit=before_exit))
        stop = main.exit_controller(app, server, loop)
        stop()
        threading.Thread(target=stop).start()   # from another thread too
        stop()
        for _ in range(int(wait / 0.01) + 50):
            if server.should_exit:
                break
            await asyncio.sleep(0.01)
        return seen, server.should_exit

    async def quick():
        return None
    seen, exited = _run(go(quick))
    assert seen == [("before", False)] and exited, "before_exit once, while the server still serves, then the exit"

    async def stuck():
        await asyncio.sleep(60)
    monkeypatch.setattr(main, "EXIT_BEFORE_WAIT", 0.1)
    seen, exited = _run(go(stuck))
    assert seen == [("before", False)] and exited, "a before_exit that does not end in time does not hold the exit"

    async def broken():
        raise RuntimeError("no front door")
    seen, exited = _run(go(broken))
    assert exited, "nor one that raised"
