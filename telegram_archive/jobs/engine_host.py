"""The Python side of the `PythonEngine` adapter: engines that have not moved to Rust run here, under the Rust job manager.

When the Rust manager runs the jobs, this process keeps its `JobManager` for what the engines lean on (the resource manager and the
governor while playback and Telegram are still Python's, the per-job pipelines, the watchdog registry, the recovery journal and the
background priority gate) but never starts its worker, its lifecycle watch or its start-up recovery: the Rust manager does those. The
Rust manager admits a job, takes its lanes and writes its status as `_run_locked_impl` does, and asks this host for the part only
Python can do: take the job's slots in Python's resource manager and governor, run the engine with a `JobContext`, and drain the
job's pipeline afterwards.

One run is a conversation, in the order `_run_locked_impl` keeps:

    host                                   Rust manager
    slots taken (isolated or not)    ->    writes "Starting", and for an in-process engine its idempotency key and stage
                                     <-    go
    (isolated: worker started)       ->    writes "Running in isolated background worker"
    outcome                          ->    settles the job (completed, skipped, stopped, retried, failed)
                                     <-    settled
    drained (or not)                 ->    writes the drain warning; ends the execution and frees the lanes
    done

The operator's controls (pause all, pause, stop, skip) are the Rust manager's; it pushes each change here, into the `JobManager`'s own
sets, so `JobContext.checkpoint`, `wait_if_paused` and the cancellable waits read them as before. When an engine consumes a skip,
the host tells the manager (`skip_cleared`), whose control state holds the skip too.

The job watchdog is the Rust manager's too. The engines still beat their clocks here (`JobContext`, the pipelines, the isolated
worker's loop), so each beat, failure and registration is also written to a `WatchFeed`, which the Rust supervisor reads once a
second with what else it looks at that lives here (the pipelines, the isolated workers, the supervised children, Telegram). The
host's own registration of a run's clock is not in the feed: the Rust manager registers and lets go of a run's clock itself.

The routes that carry this are `/internal/engine/*` in `web/routes_system.py`: only the front door may call them.
"""
from __future__ import annotations

import asyncio
import os
import time
import traceback
from dataclasses import dataclass, field
from typing import Any

from .. import config
from ..core.observability import operation_context
from ..core.swallowed import note as _swallowed_note
from .context import JobCancelled, JobContext, JobSkipped
from .isolated_worker import ISOLATED_JOB_ENGINES, start_process as start_isolated_process
from .manager import ENGINES, PLAYBACK_WAIT_OPERATION, TRANSFER_FAMILY, job_resource_category

def rust_manager_enabled() -> bool:
    """`ARCHIVE_X_RUST_JOBS=1`: the front door's job manager runs the jobs (it sets this when it starts the backend)."""
    return os.getenv("ARCHIVE_X_RUST_JOBS", "").strip() == "1"


# How long a run waits for the manager's next step before it gives up as if the app were shutting down: a manager that vanished must
# not leave an engine holding Python's slots for ever.
STEP_TIMEOUT = 300.0


def failure(exc: BaseException) -> dict[str, Any]:
    """What the Rust manager needs of an exception to settle the job: `orchestrator.classify_failure` reads its type and text."""
    return {
        "type": type(exc).__name__,
        "message": str(exc),
        "is_timeout": isinstance(exc, (TimeoutError, asyncio.TimeoutError)),
        "is_os_error": isinstance(exc, (ConnectionError, OSError)),
        "is_input_error": isinstance(exc, (ValueError, KeyError, TypeError)),
        "traceback": "".join(traceback.format_exception(type(exc), exc, exc.__traceback__))[-8000:],
    }


# How many watchdog events the feed keeps for the supervisor (it reads them once a second; older ones are let go, and it is told).
FEED_LIMIT = 20000


class WatchFeed:
    """The watchdog events of the engines, numbered, with the moment each happened (Python's monotonic clock)."""

    def __init__(self, limit: int = FEED_LIMIT):
        self.limit = limit
        self.events: list[dict] = []
        self.seq = 0

    def record(self, op: str, name: str, **data) -> None:
        self.seq += 1
        self.events.append({"seq": self.seq, "op": op, "name": str(name), "at": time.monotonic(), **data})
        if len(self.events) > self.limit:
            del self.events[: len(self.events) - self.limit]

    def since(self, after: int) -> dict:
        """The events after `after`, each with its age in seconds; `missed` says some were let go before they were read."""
        now = time.monotonic()
        out = [{k: v for k, v in e.items() if k != "at"} | {"age": max(0.0, now - e["at"])} for e in self.events if e["seq"] > after]
        first = self.events[0]["seq"] if self.events else self.seq + 1
        return {"events": out, "last": self.seq, "missed": after + 1 < first and after < self.seq}


@dataclass
class _Run:
    job_id: str
    events: list[dict] = field(default_factory=list)
    changed: asyncio.Event = field(default_factory=asyncio.Event)
    steps: dict[str, asyncio.Event] = field(default_factory=lambda: {"go": asyncio.Event(), "settled": asyncio.Event()})
    task: asyncio.Task | None = None

    def emit(self, event: str, **data) -> None:
        self.events.append({"seq": len(self.events) + 1, "event": event, **data})
        self.changed.set()


class EngineHost:
    """Runs the engines for the Rust job manager, with `jobs` (a `JobManager` that is not started) for what they lean on."""

    def __init__(self, jobs):
        self.jobs = jobs
        self.runs: dict[str, _Run] = {}
        clear = jobs.clear_skip

        def clear_skip(job_id: str):
            clear(job_id)
            run = self.runs.get(job_id)
            if run is not None:
                run.emit("skip_cleared")
        jobs.clear_skip = clear_skip
        self.feed = WatchFeed()
        self._register_job = self._unregister_job = None
        watchdogs = getattr(jobs, "watchdogs", None)
        if watchdogs is not None:
            self._feed_watchdogs(watchdogs)

    def _feed_watchdogs(self, watchdogs) -> None:
        """Write what the engines tell the watchdog into the feed too."""
        feed = self.feed
        registry = watchdogs.registry
        heartbeat, fail = registry.heartbeat, registry.fail
        register_job, unregister_job = watchdogs.register_job, watchdogs.unregister_job
        self._register_job, self._unregister_job = register_job, unregister_job

        def fed_heartbeat(name, *, progress=False, activity=False, reason="heartbeat", metadata=None):
            heartbeat(name, progress=progress, activity=activity, reason=reason, metadata=metadata)
            feed.record("heartbeat", name, progress=bool(progress), activity=bool(activity), reason=str(reason), metadata=_plain(metadata))

        def fed_fail(name, reason, *, metadata=None):
            fail(name, reason, metadata=metadata)
            feed.record("fail", name, reason=str(reason), metadata=_plain(metadata))

        def fed_register_job(job_id, job_type, *, replace=False):
            register_job(job_id, job_type, replace=replace)
            feed.record("register_job", job_id, job_type=str(job_type or "DEFAULT"), replace=bool(replace))

        def fed_unregister_job(job_id):
            unregister_job(job_id)
            feed.record("unregister_job", job_id)
        registry.heartbeat, registry.fail = fed_heartbeat, fed_fail
        watchdogs.register_job, watchdogs.unregister_job = fed_register_job, fed_unregister_job

    def watch(self, after: int) -> dict:
        """What the Rust supervisor reads here: the feed after `after`, the pipelines, the isolated workers, the supervised children
        of the running jobs, and Telegram."""
        jobs = self.jobs
        out = self.feed.since(after)
        try:
            out["pipelines"] = _plain(jobs.pipeline_snapshot())
        except Exception:
            _swallowed_note("engine_host.EngineHost.watch")
            out["pipelines"] = []
        processes = {}
        for jid, process in list(getattr(jobs, "isolated_processes", {}).items()):
            try:
                processes[jid] = bool(process.is_alive())
            except Exception:
                processes[jid] = False
        out["processes"] = processes
        children = {}
        for jid, record in list(getattr(jobs, "_supervised_children", {}).items()):
            children[jid] = _plain(record)
        out["children"] = children
        out["telegram"] = _telegram_state(getattr(jobs, "telegram", None))
        return out

    # -- the operator's controls, pushed by the manager --------------------------------------------------------------------------
    def control(self, *, paused_all: bool | None = None, job_id: str | None = None, cancel: bool | None = None,
                pause: bool | None = None, skip: bool | None = None, abort: bool | None = None,
                terminate: bool | None = None) -> dict:
        """`abort` cancels the run's task, as the manager's `task.cancel()` does (the run ends as a shutdown, and the lifecycle
        monitor settles a stop); `terminate` ends an isolated engine's child process."""
        jobs = self.jobs
        if paused_all is not None:
            jobs.paused = bool(paused_all)
        if job_id:
            for flag, held in ((cancel, jobs._cancelled), (pause, jobs._paused_jobs), (skip, jobs._skip_current)):
                if flag is True:
                    held.add(job_id)
                elif flag is False:
                    held.discard(job_id)
            if terminate:
                process = jobs.isolated_processes.get(job_id)
                try:
                    if process is not None and process.is_alive():
                        process.terminate()
                except Exception:
                    _swallowed_note("engine_host.EngineHost.control")
            run = self.runs.get(job_id)
            if abort and run is not None and run.task is not None and not run.task.done():
                run.task.cancel()
        return {"paused_all": bool(jobs.paused), "running": sorted(self.runs)}

    # -- a run --------------------------------------------------------------------------------------------------------------------
    def start(self, job_id: str) -> dict:
        """Begin a run; a job already running here is not started twice."""
        run = self.runs.get(job_id)
        if run is not None and run.task is not None and not run.task.done():
            return {"started": False, "reason": "running"}
        run = _Run(job_id)
        self.runs[job_id] = run
        run.task = asyncio.create_task(self._run(run), name=f"engine-host-{job_id}")
        return {"started": True}

    def advance(self, job_id: str, step: str) -> dict:
        run = self.runs.get(job_id)
        if run is None or step not in run.steps:
            return {"ok": False}
        run.steps[step].set()
        return {"ok": True}

    async def events(self, job_id: str, after: int = 0, timeout: float = 20.0) -> dict:
        """The run's events after `after`, waiting up to `timeout` seconds for one; `known` is false for a job this host never ran
        (or forgot after its last event was read)."""
        run = self.runs.get(job_id)
        if run is None:
            return {"known": False, "events": []}
        if len(run.events) <= after:
            run.changed.clear()
            try:
                await asyncio.wait_for(run.changed.wait(), timeout=max(0.0, min(float(timeout), 60.0)))
            except asyncio.TimeoutError:
                pass
        out = [e for e in run.events if e["seq"] > after]
        if out and out[-1]["event"] == "done":
            self.runs.pop(job_id, None)
        return {"known": True, "events": out}

    async def stop(self) -> None:
        """The app is shutting down: every run ends as a shutdown, and the job stays as it is for the next start."""
        tasks = [r.task for r in self.runs.values() if r.task is not None and not r.task.done()]
        for t in tasks:
            t.cancel()
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)

    async def _step(self, run: _Run, step: str) -> None:
        await asyncio.wait_for(run.steps[step].wait(), timeout=STEP_TIMEOUT)

    async def _run(self, run: _Run) -> None:
        from ..core.content_mode import FILTER_ACTIVE
        FILTER_ACTIVE.set(False)   # a job works on everything it was given; the SFW / NSFW mode decides only what a page shows
        jobs, jid = self.jobs, run.job_id
        job = jobs.db.get_job(jid) or {}
        handler = ENGINES.get(str(job.get("job_type") or ""))
        if handler is None:
            run.emit("outcome", kind="no_engine")
            run.emit("done")
            return
        with operation_context(operation_id=f"job-{jid}", job_id=jid, component=f"job.{str(job.get('job_type') or 'DEFAULT').lower()}"):
            await self._run_engine(run, job, handler)

    async def _run_engine(self, run: _Run, job: dict, handler) -> None:
        jobs, jid = self.jobs, run.job_id
        pipeline = jobs.pipelines.create(jid, max_workers=2)
        (self._register_job or jobs.watchdogs.register_job)(jid, str(job.get("job_type") or "DEFAULT"), replace=True)
        ctx = JobContext(jid, job, jobs.db, jobs.telegram, jobs.governor, jobs)
        background_slot, background_category, service_slot, transfer_gate = False, "generic", False, None
        shutdown = False
        try:
            is_isolated = job.get("job_type") in ISOLATED_JOB_ENGINES
            if jobs.resources is not None:
                if job.get("job_type") == "CONTENT_AUTOMATION":
                    wait_op = PLAYBACK_WAIT_OPERATION if jobs.resources.playback_active else "Starting"
                    await jobs._acquire_service_cancellable(
                        jid, operation=("Starting download service" if jobs.resources.playback_active else wait_op), block_playback=False)
                    service_slot = True
                else:
                    if jobs.governor is not None and job.get("job_type") in TRANSFER_FAMILY:
                        transfer_gate = jobs.governor.telegram_transfer_slot()
                        await jobs._acquire_transfer_gate_cancellable(jid, transfer_gate, operation="Waiting for shared Telegram transfer capacity")
                    background_category = job_resource_category(job)
                    playback_wait = jobs.resources.playback_active and jobs.resources.playback_blocks_category(background_category)
                    wait_op = PLAYBACK_WAIT_OPERATION if playback_wait else (
                        "Waiting for reserved metadata worker capacity" if background_category == "metadata"
                        else "Waiting for shared CPU/disk worker capacity")
                    await jobs._acquire_background_cancellable(jid, category=background_category, operation=wait_op)
                    background_slot = True
            elif jobs.governor is not None and job.get("job_type") in TRANSFER_FAMILY:
                # Python writes "Starting" before this gate when there is no resource manager (never in the app); here the gate comes
                # first, so the manager's write follows it
                transfer_gate = jobs.governor.telegram_transfer_slot()
                await jobs._acquire_transfer_gate_cancellable(jid, transfer_gate, operation="Waiting for Telegram transfer capacity")
            run.emit("slots_taken", isolated=is_isolated)
            await self._step(run, "go")
            if is_isolated:
                await self._run_isolated(run, job)
            else:
                stage = jobs.background_priority.job_stage(job)
                if stage:
                    async with jobs.background_priority.slot(stage):
                        await pipeline.run(lambda: handler(ctx))
                else:
                    await pipeline.run(lambda: handler(ctx))
                run.emit("outcome", kind="returned")
        except JobSkipped:
            run.emit("outcome", kind="skipped")
        except JobCancelled:
            run.emit("outcome", kind="cancelled")
        except asyncio.CancelledError:
            shutdown = True
            run.emit("outcome", kind="shutdown")
        except asyncio.TimeoutError as exc:
            if run.steps["go"].is_set():
                run.emit("outcome", kind="raised", failure=failure(exc), pipeline=pipeline.snapshot())
            else:
                # the manager never said go: it is gone, and the job is left as it is for the next start
                shutdown = True
                run.emit("outcome", kind="shutdown")
        except Exception as exc:
            run.emit("outcome", kind="raised", failure=failure(exc), pipeline=pipeline.snapshot())
        finally:
            await self._finish(run, pipeline, shutdown, transfer_gate, background_slot, background_category, service_slot)

    async def _run_isolated(self, run: _Run, job: dict) -> None:
        jobs, jid = self.jobs, run.job_id
        process, result_queue = start_isolated_process(jid, job, jobs.db.path)
        jobs.isolated_processes[jid] = process
        run.emit("isolated_started", pid=getattr(process, "pid", None))
        try:
            while process.is_alive():
                if jobs.watchdogs is not None:
                    jobs.watchdogs.heartbeat(jid, progress=False, activity=True, reason="isolated_worker_alive", metadata={"pid": getattr(process, "pid", None)})
                if jobs.cancel_requested(jid):
                    jobs.watchdogs.heartbeat(jid, progress=False, activity=True, reason="isolated_worker_terminating", metadata={"pid": getattr(process, "pid", None)})
                    process.terminate()
                    break
                await asyncio.sleep(0.1)
            process.join(timeout=1.0)
            try:
                result = result_queue.get_nowait()
            except Exception:
                result = None
            run.emit("outcome", kind="isolated", result=result if isinstance(result, dict) else None,
                     exitcode=getattr(process, "exitcode", None), pid=getattr(process, "pid", None))
        finally:
            jobs.isolated_processes.pop(jid, None)
            try:
                result_queue.close()
                result_queue.join_thread()
            except Exception:
                _swallowed_note("engine_host.EngineHost._run_isolated")

    async def _finish(self, run, pipeline, shutdown, transfer_gate, background_slot, background_category, service_slot) -> None:
        jobs, jid = self.jobs, run.job_id
        try:
            if not shutdown:
                try:
                    await self._step(run, "settled")
                except asyncio.TimeoutError:
                    _swallowed_note("engine_host.EngineHost._finish")
            try:
                drained = await pipeline.wait_idle(timeout=float(getattr(config, "JOB_PIPELINE_CANCEL_DRAIN_SECONDS", 5.0)))
            except Exception:
                _swallowed_note("engine_host.EngineHost._finish")
                drained = True
            run.emit("drained", drained=bool(drained))
        finally:
            if transfer_gate is not None:
                try:
                    await transfer_gate.__aexit__(None, None, None)
                except Exception:
                    _swallowed_note("engine_host.EngineHost._finish")
            if background_slot and jobs.resources is not None:
                await jobs.resources.release_background(background_category)
            if service_slot and jobs.resources is not None:
                await jobs.resources.release_service()
            jobs.pipelines.remove(jid)
            (self._unregister_job or jobs.watchdogs.unregister_job)(jid)
            jobs._cancelled.discard(jid)
            jobs._paused_jobs.discard(jid)
            jobs._skip_current.discard(jid)
            run.emit("done")


def _plain(value: Any) -> Any:
    """`value` as JSON can carry it (what it cannot is written as text)."""
    if value is None or isinstance(value, (bool, int, str)):
        return value
    if isinstance(value, float):
        return value if value == value and value not in (float("inf"), float("-inf")) else None
    if isinstance(value, dict):
        return {str(k): _plain(v) for k, v in value.items()}
    if isinstance(value, (list, tuple, set, frozenset)):
        return [_plain(v) for v in value]
    return str(value)


def _telegram_state(tg) -> dict | None:
    """What the watchdog's tick reads of the Telegram service (`None` without one)."""
    if tg is None:
        return None
    connected = bool(getattr(tg, "connected", False))
    client_connected = False
    if connected:
        client = getattr(tg, "client", None)
        try:
            client_connected = bool(client.is_connected()) if client is not None and hasattr(client, "is_connected") else bool(client)
        except Exception:
            client_connected = False
    return {"connected": connected, "client_connected": client_connected, "status_text": _plain(getattr(tg, "status_text", ""))}
