//! The running job manager: the loops of `jobs/manager.py`'s `JobManager` over the steps ported in this crate.
//!
//! * the worker (`_worker`): the next job off the [`Queue`], [`execution::admit`], and a run for each job admitted;
//! * a run (`_run_job` and `_run_locked_impl`): [`execution::begin`], [`execution::gate`] and the wait while paused, [`execution::start`],
//!   then the engine through [`python_engine::drive`] (whose steps are [`execution::slots_taken`], [`execution::in_process_begin`],
//!   [`execution::settle`] and [`execution::after_run`]), and [`execution::end`];
//! * the lifecycle monitor (`_watch_job_lifecycle`), every half-second: [`lifecycle::Monitor::tick`];
//! * the operator's controls ([`controls`]), each pushed to the engine host;
//! * [`Effect`]s, done as Python's manager does them;
//! * the start ([`recovery::startup`], [`queueing::start_queue`]) and the stop (operator stops kept, runs ended, the clean-shutdown
//!   marker written last).
//!
//! What stays outside: the engines (they run on the backend's engine host, [`EngineLink`]); the log, the transfer runner and its state,
//! which are the backend's while it owns the structured event stream and the Media Manager ([`Sink`]). Admission does not consult a
//! resource policy here: the job's slots are taken by the engine host from the backend's resource manager and governor, which own
//! playback and Telegram until those move, so a job waiting for them shows the host's waiting text instead of the orchestrator's.
//! * the job watchdog ([`watch`]): its evaluation loop, loop heartbeat and independent monitor, fed by the backend's watchdog events;
//! * the backup schedule ([`backup`]).

mod backup;
pub mod watch;

use crate::controls::{self, ControlState, Effect};
use crate::execution::{self, Admitted, Begin, Gate, Outcome, PauseWait};
use crate::lifecycle::{Live, Monitor, Runner};
use crate::manager_policy;
use crate::orchestrator::{ManagerView, Orchestrator};
use crate::python_engine::{self, control_body, end_body, DriveConfig, Ended, EngineLink, HostOutcome, RunSteps};
use crate::queueing::{self, Queue};
use crate::recovery::{self, LogLine, Startup, TempRoots};
use ax_db::leases::Now;
use ax_db::rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

type Row = Map<String, Value>;

/// What the manager hands to the backend, which keeps the event log, the structured event stream and the Media Manager runner.
pub trait Sink: Send + Sync + 'static {
    /// `db.log` / `db.log_exception`.
    fn log(&self, line: LogLine);
    /// [`Effect::PauseTransferRunner`], [`Effect::ResumeTransferRunner`] or [`Effect::StopTransferRunner`].
    fn transfer_runner(&self, effect: &Effect);
    /// The Media Manager runner's state, for the lifecycle monitor.
    fn runner(&self) -> Runner;
    /// The manager is stopping: stop the Media Manager runner if it runs (`if media_manager.running: media_manager.stop()`).
    fn stop_transfer_runner(&self);
    /// The Media Manager runner's snapshot as the watchdog reads it (`job_id`, `running`, `last_heartbeat_age`, `seq`), if any.
    fn transfer_runner_snapshot(&self) -> Option<Value>;
}

/// The local date and minute (`datetime.now()`), as the backup schedule reads them.
#[derive(Clone)]
pub struct LocalClock(pub Arc<dyn Fn() -> (String, String) + Send + Sync>);

impl std::fmt::Debug for LocalClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LocalClock")
    }
}

impl Default for LocalClock {
    fn default() -> Self {
        LocalClock(Arc::new(ax_config::local_date_and_minute_now))
    }
}

/// The pace of the manager.
#[derive(Debug, Clone)]
pub struct ManagerConfig {
    pub drive: DriveConfig,
    /// Between passes of the lifecycle monitor (`asyncio.sleep(0.5)`).
    pub lifecycle_every: Duration,
    /// Each look while a job waits paused before its engine (`wait_if_paused`'s half-second).
    pub pause_step: Duration,
    /// How long the stop waits for the runs to end before it writes the clean-shutdown marker.
    pub stop_wait: Duration,
    /// `config.WATCHDOG_*`.
    pub watchdog: crate::watchdog_supervisor::Settings,
    /// Between looks of the independent monitor (`WATCHDOG_MONITOR_SECONDS`).
    pub monitor_every: Duration,
    /// Between looks of the backup schedule (20 seconds).
    pub backup_every: Duration,
    /// How long without a loop heartbeat the runtime counts as stalled (`EventLoopGuard`'s 8 seconds).
    pub stall_after: f64,
    pub local_clock: LocalClock,
}

impl Default for ManagerConfig {
    fn default() -> Self {
        ManagerConfig {
            drive: DriveConfig::default(),
            lifecycle_every: Duration::from_millis(500),
            pause_step: Duration::from_millis(500),
            stop_wait: Duration::from_secs(4),
            watchdog: crate::watchdog_supervisor::Settings::default(),
            monitor_every: Duration::from_millis(500),
            backup_every: Duration::from_secs(20),
            stall_after: 8.0,
            local_clock: LocalClock::default(),
        }
    }
}

struct State {
    conn: Connection,
    orch: Orchestrator,
    st: ControlState,
    queue: Queue,
    /// `self.running` and `_execution_context`: each job with a run, and its execution once it holds one.
    runs: BTreeMap<String, Option<String>>,
    paused: bool,
    stopping: bool,
    drain: bool,
    monitor: Monitor,
    launch_id: String,
    worker_id: String,
}

/// What the orchestrator and the queue read of the manager, copied out of the state they are handed with.
struct View {
    cancelled: BTreeSet<String>,
    paused_jobs: BTreeSet<String>,
    running: BTreeSet<String>,
    paused: bool,
    drain: bool,
    worker_id: String,
}

impl ManagerView for View {
    fn is_running(&self, job_id: &str) -> bool {
        self.running.contains(job_id)
    }
    fn is_cancelled(&self, job_id: &str) -> bool {
        self.cancelled.contains(job_id)
    }
    fn is_job_paused(&self, job_id: &str) -> bool {
        self.paused_jobs.contains(job_id)
    }
    fn paused(&self) -> bool {
        self.paused
    }
    fn lane_drain(&self) -> bool {
        self.drain
    }
    fn lane_keys(&self, job: &Row) -> Vec<String> {
        manager_policy::execution_lane_keys(job).unwrap_or_default()
    }
    fn lane_capacities(&self, lanes: &[String]) -> BTreeMap<String, i64> {
        lanes.iter().map(|l| (l.clone(), manager_policy::execution_lane_capacity(l, self.drain, None))).collect()
    }
    fn resource_category(&self, job: &Row) -> String {
        manager_policy::job_resource_category(job).unwrap_or("generic").to_string()
    }
    fn worker_id(&self) -> String {
        self.worker_id.clone()
    }
}

impl State {
    fn view(&self) -> View {
        View {
            cancelled: self.st.cancelled.clone(),
            paused_jobs: self.st.paused_jobs.clone(),
            running: self.runs.keys().cloned().collect(),
            paused: self.paused,
            drain: self.drain,
            worker_id: self.worker_id.clone(),
        }
    }
}

struct Tasks<'a>(&'a BTreeMap<String, Option<String>>);

impl Live for Tasks<'_> {
    fn live(&self, job_id: &str) -> bool {
        self.0.contains_key(job_id)
    }
    fn has_task(&self, job_id: &str) -> bool {
        self.0.contains_key(job_id)
    }
    fn executions(&self) -> Vec<(String, String)> {
        self.0.iter().filter_map(|(j, e)| e.clone().map(|e| (j.clone(), e))).collect()
    }
}

struct Inner<L> {
    state: Mutex<State>,
    link: L,
    sink: Arc<dyn Sink>,
    wake: Notify,
    cfg: ManagerConfig,
    loops: Mutex<Vec<JoinHandle<()>>>,
    watch: Mutex<watch::Watch>,
    /// The watchdog's evaluation loop, which its independent monitor may restart.
    watch_task: Mutex<Option<JoinHandle<()>>>,
    monitor_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// `stop` began (read by the monitor's thread).
    stopping_flag: AtomicBool,
}

/// The job manager. Clone it freely: every clone is the same manager.
pub struct JobManager<L> {
    inner: Arc<Inner<L>>,
}

impl<L> Clone for JobManager<L> {
    fn clone(&self) -> Self {
        JobManager { inner: self.inner.clone() }
    }
}

/// What Python takes from `hash(job_id) % 20` for a retry's spread (Python's hash of text changes with each process; this one does
/// not).
fn jitter(job_id: &str) -> u32 {
    job_id.bytes().fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(u32::from(b))) % 20
}

fn monotonic() -> f64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

fn warn(message: String, event: &'static str, job_id: Option<&str>) -> LogLine {
    LogLine { message, level: "WARN", event, job_id: job_id.map(str::to_string), ..Default::default() }
}

impl<L: EngineLink + Send + Sync + 'static> JobManager<L> {
    /// A manager over `conn` (the archive database, with the job tables), not started. `launch_id` is this run's, as the backend's.
    pub fn new(conn: Connection, link: L, sink: Arc<dyn Sink>, launch_id: &str, cfg: ManagerConfig) -> Self {
        let worker_id = format!("worker-{}", &uuid_hex()[..10]);
        let state = State {
            conn,
            orch: Orchestrator::new(Box::new(Now::current), Box::new(monotonic)),
            st: ControlState::default(),
            queue: Queue::default(),
            runs: BTreeMap::new(),
            paused: false,
            stopping: false,
            drain: false,
            monitor: Monitor::default(),
            launch_id: launch_id.into(),
            worker_id,
        };
        let watch = Mutex::new(watch::Watch::new(cfg.watchdog));
        JobManager {
            inner: Arc::new(Inner {
                state: Mutex::new(state),
                link,
                sink,
                wake: Notify::new(),
                cfg,
                loops: Mutex::new(Vec::new()),
                watch,
                watch_task: Mutex::new(None),
                monitor_thread: Mutex::new(None),
                stopping_flag: AtomicBool::new(false),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn log(&self, line: LogLine) {
        self.inner.sink.log(line);
    }

    /// `JobManager.start`: start-up recovery in one transaction, the queue, the worker, the lifecycle monitor, the backup schedule
    /// and the watchdog.
    pub fn start(&self, temp: &TempRoots) -> Result<Startup, String> {
        let startup = {
            let mut s = self.lock();
            let tx = s.conn.unchecked_transaction().map_err(|e| e.to_string())?;
            let now = Now::current();
            let out = recovery::startup(&tx, now, &s.launch_id.clone(), temp).map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())?;
            let State { conn, orch, st, queue, .. } = &mut *s;
            let view =
                View { cancelled: st.cancelled.clone(), paused_jobs: st.paused_jobs.clone(), running: BTreeSet::new(), paused: false, drain: false, worker_id: String::new() };
            queueing::start_queue(conn, orch, &view, st, queue, now).map_err(|e| e.to_string())?;
            out
        };
        for line in startup.logs.iter().cloned() {
            self.log(line);
        }
        let worker = tokio::spawn(self.clone().worker());
        let lifecycle = tokio::spawn(self.clone().lifecycle());
        let backups = tokio::spawn(self.clone().backup_schedule());
        self.inner.loops.lock().unwrap_or_else(|e| e.into_inner()).extend([worker, lifecycle, backups]);
        self.start_watchdog();
        self.inner.wake.notify_one();
        Ok(startup)
    }

    async fn worker(self) {
        loop {
            let next = self.lock().queue.take_next();
            let Some(job_id) = next else {
                self.inner.wake.notified().await;
                continue;
            };
            let admitted = {
                let mut s = self.lock();
                s.queue.taken(&job_id);
                let view = s.view();
                let stopping = s.stopping;
                let State { conn, orch, .. } = &mut *s;
                execution::admit(conn, orch, &view, None, None, &job_id, stopping, Now::current())
            };
            match admitted {
                Ok(Admitted::Dropped) => {}
                Ok(Admitted::Requeue(delay)) => self.requeue_after(job_id, delay),
                Ok(Admitted::Start) => {
                    let fresh = {
                        let mut s = self.lock();
                        if s.runs.contains_key(&job_id) {
                            false
                        } else {
                            s.runs.insert(job_id.clone(), None);
                            true
                        }
                    };
                    if fresh {
                        tokio::spawn(self.clone().run(job_id));
                    }
                }
                Err(e) => self.log(warn(format!("Job admission failed: {e}"), "job.admission_failed", Some(&job_id))),
            }
        }
    }

    async fn lifecycle(self) {
        loop {
            tokio::time::sleep(self.inner.cfg.lifecycle_every).await;
            let runner = self.inner.sink.runner();
            let effects = {
                let mut s = self.lock();
                let stopping = s.stopping;
                let State { conn, orch, st, runs, monitor, .. } = &mut *s;
                monitor.tick(conn, orch, st, &Tasks(runs), &runner, stopping, monotonic())
            };
            self.apply(effects).await;
        }
    }

    fn requeue_after(&self, job_id: String, delay: f64) {
        let me = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs_f64(delay.max(0.0))).await;
            let result = {
                let mut s = me.lock();
                let view = s.view();
                let stopping = s.stopping;
                let State { conn, orch, st, queue, .. } = &mut *s;
                queueing::requeue_due(conn, orch, &view, st, queue, &job_id, stopping, Now::current())
            };
            match result {
                Ok(()) => me.inner.wake.notify_one(),
                Err(e) => me.log(warn(format!("Job requeue failed: {e}"), "job.requeue_failed", Some(&job_id))),
            }
        });
    }

    fn enqueue(&self, job_id: &str, reset_admission: bool) {
        let result = {
            let mut s = self.lock();
            let view = s.view();
            let State { conn, orch, st, queue, .. } = &mut *s;
            queueing::enqueue(conn, orch, &view, st, queue, job_id, reset_admission, Now::current())
        };
        match result {
            Ok(()) => self.inner.wake.notify_one(),
            Err(e) => self.log(warn(format!("Job enqueue failed: {e}"), "job.enqueue_failed", Some(job_id))),
        }
    }

    /// Do what the steps asked for, in order.
    async fn apply(&self, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::Log(line) => self.log(line),
                Effect::PauseTransferRunner(_) | Effect::ResumeTransferRunner(_) | Effect::StopTransferRunner(_) => self.inner.sink.transfer_runner(&effect),
                Effect::Enqueue(job_id) => self.enqueue(&job_id, true),
                Effect::EnqueueKeepingAdmission(job_id) => self.enqueue(&job_id, false),
                Effect::RequeueAfter { job_id, delay } => self.requeue_after(job_id, delay),
                Effect::DropTask(job_id) => {
                    self.lock().runs.remove(&job_id);
                }
                Effect::TerminateWorker(job_id) => {
                    let _ = self.inner.link.control(&end_body(&job_id, false, true)).await;
                }
                Effect::CancelTask { job_id, wait } => {
                    let _ = self.inner.link.control(&end_body(&job_id, true, false)).await;
                    if wait {
                        let deadline = Instant::now() + self.inner.cfg.stop_wait;
                        while self.lock().runs.contains_key(&job_id) && Instant::now() < deadline {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
            }
        }
    }

    /// Tell the host the job's controls as the manager holds them now.
    async fn push(&self, job_id: Option<&str>) {
        let body = {
            let s = self.lock();
            match job_id {
                Some(j) => control_body(Some(s.paused), Some(j), Some(s.st.cancel_requested(s.stopping, j)), Some(s.st.paused_jobs.contains(j)), Some(s.st.skip_requested(j))),
                None => control_body(Some(s.paused), None, None, None, None),
            }
        };
        if let Err(e) = self.inner.link.control(&body).await {
            self.log(warn(format!("The engine host did not take a control change: {e}"), "job.control_push_failed", job_id));
        }
    }

    async fn run(self, job_id: String) {
        let begun = {
            let mut s = self.lock();
            let view = s.view();
            let stopping = s.stopping;
            let State { conn, orch, st, .. } = &mut *s;
            execution::begin(conn, orch, st, &view, &job_id, stopping, Now::current())
        };
        let (begin, effects) = match begun {
            Ok(b) => b,
            Err(e) => {
                self.log(warn(format!("Job could not start: {e}"), "job.start_failed", Some(&job_id)));
                self.lock().runs.remove(&job_id);
                return;
            }
        };
        self.apply(effects).await;
        let Begin::Run { execution, job, .. } = begin else {
            self.lock().runs.remove(&job_id);
            return;
        };
        if let Some(slot) = self.lock().runs.get_mut(&job_id) {
            *slot = Some(execution.execution_id.clone());
        }
        if let Err(e) = self.engine(&job_id, &job).await {
            self.log(warn(format!("Job run failed: {e}"), "job.run_failed", Some(&job_id)));
        }
        {
            let mut s = self.lock();
            let State { conn, orch, .. } = &mut *s;
            execution::end(conn, orch, &job_id, &execution);
            s.runs.remove(&job_id);
        }
        self.inner.wake.notify_one();
    }

    /// From the gate to the end of the engine.
    async fn engine(&self, job_id: &str, job: &Row) -> Result<(), String> {
        let gate = {
            let mut s = self.lock();
            let paused = s.paused;
            let State { conn, st, .. } = &mut *s;
            execution::gate(conn, st, job_id, paused).map_err(|e| e.to_string())?
        };
        let go = match gate {
            Gate::Leave => false,
            Gate::Go => true,
            Gate::Pause => {
                let mut wait = PauseWait::default();
                loop {
                    let more = {
                        let s = self.lock();
                        wait.step(&s.conn, &s.st, job_id, s.paused, s.stopping).map_err(|e| e.to_string())?
                    };
                    if !more {
                        break;
                    }
                    tokio::time::sleep(self.inner.cfg.pause_step).await;
                }
                let mut s = self.lock();
                let stopping = s.stopping;
                wait.finish(&s.conn, &s.st, job_id, stopping).map_err(|e| e.to_string())?;
                let State { conn, st, .. } = &mut *s;
                execution::after_pause(conn, st, job_id, stopping).map_err(|e| e.to_string())? == Gate::Go
            }
        };
        if !go {
            return Ok(());
        }
        let effects = {
            let s = self.lock();
            execution::start(&s.conn, &s.launch_id, job_id, job).map_err(|e| e.to_string())?
        };
        self.apply(effects).await;
        self.watch_run(job_id, job);
        self.push(Some(job_id)).await;
        let mut steps = Steps { manager: self.clone(), job_id: job_id.into(), job: job.clone(), key: String::new(), effects: Vec::new() };
        let ended = python_engine::drive(&self.inner.link, job_id, &mut steps, &self.inner.cfg.drive).await;
        self.unwatch_run(job_id);
        let effects = std::mem::take(&mut steps.effects);
        self.apply(effects).await;
        match ended {
            Ended::Done => {}
            Ended::AlreadyRunning => self.log(warn("The engine host is already running this job".into(), "job.engine_host_busy", Some(job_id))),
            Ended::Lost { reason, outcome_seen } => {
                // like a shutdown: the job is left as it is (its lease runs out, or the next start recovers it)
                let settled = if outcome_seen { "after its outcome was written" } else { "before its outcome" };
                self.log(warn(format!("The engine host lost the run {settled}: {reason}"), "job.engine_host_lost", Some(job_id)));
            }
        }
        Ok(())
    }

    /// `submit`.
    pub fn submit(&self, job_id: &str) -> Result<(), String> {
        {
            let mut s = self.lock();
            let view = s.view();
            let State { conn, orch, st, queue, .. } = &mut *s;
            queueing::submit(conn, orch, &view, st, queue, job_id, Now::current()).map_err(|e| e.to_string())?;
        }
        self.inner.wake.notify_one();
        Ok(())
    }

    /// `pause` / `resume`: every job.
    pub async fn set_paused(&self, paused: bool) {
        self.lock().paused = paused;
        self.push(None).await;
    }

    async fn control<T>(&self, job_id: &str, f: impl FnOnce(&Connection, &mut ControlState, bool, &str) -> Result<(T, Vec<Effect>), controls::ControlError>) -> Result<T, String> {
        let (answer, effects) = {
            let mut s = self.lock();
            let live = s.runs.contains_key(job_id);
            let launch = s.launch_id.clone();
            let State { conn, st, .. } = &mut *s;
            f(conn, st, live, &launch).map_err(|e| e.to_string())?
        };
        self.push(Some(job_id)).await;
        self.apply(effects).await;
        Ok(answer)
    }

    pub async fn pause_job(&self, job_id: &str) -> Result<String, String> {
        self.control(job_id, |c, st, _, _| controls::pause_job(c, st, job_id)).await
    }

    pub async fn resume_job(&self, job_id: &str) -> Result<String, String> {
        self.control(job_id, |c, st, live, _| controls::resume_job(c, st, job_id, live)).await
    }

    pub async fn recover_job(&self, job_id: &str) -> Result<Value, String> {
        self.control(job_id, |c, st, live, launch| controls::recover_job(c, st, job_id, live, launch)).await
    }

    pub async fn cancel(&self, job_id: &str) -> Result<String, String> {
        self.control(job_id, |c, st, live, _| controls::cancel(c, st, job_id, live, monotonic())).await
    }

    pub async fn watchdog_stop_unrecovered(&self, job_id: &str, reason: &str) -> Result<bool, String> {
        self.control(job_id, |c, st, live, _| controls::watchdog_stop_unrecovered(c, st, job_id, reason, live, monotonic())).await
    }

    pub async fn skip_current(&self, job_id: &str) {
        self.lock().st.skip_current(job_id);
        self.push(Some(job_id)).await;
    }

    /// Whether a job has a run (`job_id in self.running`).
    pub fn is_running(&self, job_id: &str) -> bool {
        self.lock().runs.contains_key(job_id)
    }

    /// The jobs with a run, how many wait, and whether the manager is paused, stopping or draining its lanes.
    pub fn snapshot(&self) -> Value {
        let s = self.lock();
        json!({"paused": s.paused, "stopping": s.stopping, "drain": s.drain, "running": s.runs.keys().collect::<Vec<_>>(), "queued": s.queue.entries().len()})
    }

    /// Whether `stop` was called (it may still be running).
    pub fn stopped(&self) -> bool {
        self.inner.stopping_flag.load(Ordering::SeqCst)
    }

    /// `JobManager.stop`: the lanes drain, an operator's Stop is kept, every run is ended on the host and given a moment to finish,
    /// and the clean-shutdown marker is written last.
    pub async fn stop(&self) {
        self.inner.stopping_flag.store(true, Ordering::SeqCst);
        self.stop_watchdog();
        let running: Vec<String> = {
            let mut s = self.lock();
            s.stopping = true;
            s.drain = true;
            s.runs.keys().cloned().collect()
        };
        self.inner.sink.stop_transfer_runner();
        let kept = {
            let s = self.lock();
            recovery::persist_operator_stops(&s.conn, &s.launch_id)
        };
        if let Err(e) = kept {
            self.log(warn(format!("Failed to persist operator cancellations during shutdown: {e}"), "job.operator_cancel_persist_failed", None));
        }
        for handle in self.inner.loops.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
            handle.abort();
        }
        for job_id in &running {
            let _ = self.inner.link.control(&end_body(job_id, true, true)).await;
        }
        let deadline = Instant::now() + self.inner.cfg.stop_wait;
        while !self.lock().runs.is_empty() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let marker = {
            let s = self.lock();
            recovery::mark_clean_shutdown(&s.conn, Now::current(), &s.launch_id)
        };
        match marker {
            Ok(line) => self.log(line),
            Err(e) => self.log(warn(format!("Clean shutdown marker failed: {e}"), "recovery.clean_shutdown_failed", None)),
        }
    }
}

fn uuid_hex() -> String {
    use sha2::{Digest, Sha256};
    let seed = format!("{:?}{}{:?}", Instant::now(), std::process::id(), std::thread::current().id());
    Sha256::digest(seed.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// A run's steps, as the manager writes them.
struct Steps<L> {
    manager: JobManager<L>,
    job_id: String,
    job: Row,
    key: String,
    /// The effects of the steps, done once the conversation ends (a step is not awaited inside the drive).
    effects: Vec<Effect>,
}

impl<L: EngineLink + Send + Sync + 'static> RunSteps for Steps<L> {
    fn slots_taken(&mut self, isolated: bool) -> Result<(), String> {
        let s = self.manager.lock();
        execution::slots_taken(&s.conn, &self.job_id, isolated).map_err(|e| e.to_string())?;
        if !isolated {
            let (key, _stage) = execution::in_process_begin(&s.conn, &s.launch_id, &self.job_id, &self.job).map_err(|e| e.to_string())?;
            self.key = key;
        }
        Ok(())
    }

    fn isolated_started(&mut self, _pid: Option<i64>) {
        let s = self.manager.lock();
        if let Err(e) = execution::isolated_started(&s.conn, &self.job_id) {
            self.effects
                .push(Effect::Log(warn(format!("Could not record the isolated worker's start: {e}"), "job.isolated_start_unrecorded", Some(&self.job_id))));
        }
    }

    fn skip_cleared(&mut self) {
        self.manager.lock().st.clear_skip(&self.job_id);
    }

    fn outcome(&mut self, outcome: &HostOutcome) {
        let no_engine = HostOutcome::no_engine_failure();
        let empty = json!({});
        let (step, pipeline) = match outcome {
            HostOutcome::Returned => (Outcome::Returned { idempotency_key: &self.key }, &empty),
            HostOutcome::Skipped => (Outcome::Skipped, &empty),
            HostOutcome::Cancelled => (Outcome::Cancelled, &empty),
            HostOutcome::Shutdown => (Outcome::Shutdown, &empty),
            HostOutcome::NoEngine => (Outcome::Raised { failure: no_engine.info() }, &empty),
            HostOutcome::Raised { failure, pipeline } => (Outcome::Raised { failure: failure.info() }, pipeline),
            HostOutcome::Isolated { result, exitcode, pid } => (Outcome::Isolated { result: result.as_ref(), exitcode: *exitcode, pid: *pid }, &empty),
        };
        let mut s = self.manager.lock();
        let stopping = s.stopping;
        let launch = s.launch_id.clone();
        let State { conn, orch, st, .. } = &mut *s;
        let settled = execution::settle(conn, orch, st, &launch, &self.job_id, &self.job, step, pipeline, stopping, jitter(&self.job_id));
        drop(s);
        match settled {
            Ok(effects) => self.effects.extend(effects),
            Err(e) => self.effects.push(Effect::Log(warn(format!("The job's outcome could not be written: {e}"), "job.outcome_unwritten", Some(&self.job_id)))),
        }
    }

    fn drained(&mut self, drained: bool) {
        let mut s = self.manager.lock();
        let State { conn, st, .. } = &mut *s;
        match execution::after_run(conn, st, &self.job_id, &self.job, drained) {
            Ok(effects) => self.effects.extend(effects),
            Err(e) => self.effects.push(Effect::Log(warn(format!("The run's cleanup could not be written: {e}"), "job.cleanup_unwritten", Some(&self.job_id)))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_view_is_the_managers_state() {
        let mut st = ControlState::default();
        st.cancelled.insert("c".into());
        st.paused_jobs.insert("p".into());
        let v = View { cancelled: st.cancelled.clone(), paused_jobs: st.paused_jobs.clone(), running: ["r".to_string()].into(), paused: true, drain: true, worker_id: "w".into() };
        assert!(v.is_running("r") && !v.is_running("c"));
        assert!(v.is_cancelled("c") && !v.is_cancelled("r"));
        assert!(v.is_job_paused("p") && !v.is_job_paused("c"));
        assert!(v.paused() && v.lane_drain());
        assert_eq!(v.lane_capacities(&["METADATA".into()])["METADATA"], 0, "a draining manager takes nothing new");
        assert_eq!(v.worker_id(), "w");
        assert_eq!(jitter("job-1"), jitter("job-1"));
        assert!((0..20).contains(&jitter("anything")));
    }
}
