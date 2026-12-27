//! The `PythonEngine` adapter: the Rust manager runs a job whose engine is still Python's by talking to the backend's engine host
//! (`telegram_archive/jobs/engine_host.py`, over `/internal/engine/*`).
//!
//! A run is a conversation, in the order `_run_locked_impl` keeps. The host takes the job's slots in Python's resource manager and
//! governor (they stay Python's while playback and Telegram do) and says so; the manager writes the start ([`crate::execution::slots_taken`],
//! and [`crate::execution::in_process_begin`] for an in-process engine) and says go; the host runs the engine and tells what came of it;
//! the manager settles the job ([`crate::execution::settle`]) and says settled; the host drains the job's pipeline, tells whether it
//! drained, lets its slots go and ends. The manager's writes are [`RunSteps`]; the transport is an [`EngineLink`].
//!
//! The operator's controls are the manager's: each change is pushed to the host with [`control_body`], and a skip an engine
//! consumed comes back as [`RunSteps::skip_cleared`].
//!
//! A host that forgets the run, or cannot be reached [`DriveConfig::attempts`] times running, leaves the run [`Ended::Lost`]: the
//! backend went away, and like a shutdown the job is left as it is for the next start's recovery.

use crate::orchestrator::FailureInfo;
use serde_json::{json, Map, Value};
use std::future::Future;
use std::time::Duration;

pub type Row = Map<String, Value>;

/// A step the manager tells the host it took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The start is written: run the engine.
    Go,
    /// The outcome is written: drain and let the slots go.
    Settled,
}

impl Step {
    pub fn as_str(self) -> &'static str {
        match self {
            Step::Go => "go",
            Step::Settled => "settled",
        }
    }
}

/// How the manager reaches the backend's engine host. Each call is one request; an `Err` is a request that did not get an answer.
pub trait EngineLink {
    /// `POST /internal/engine/run?job_id=`: `{"started": bool, "reason"?}`.
    fn run(&self, job_id: &str) -> impl Future<Output = Result<Value, String>> + Send;
    /// `POST /internal/engine/advance?job_id=&step=`: `{"ok": bool}`.
    fn advance(&self, job_id: &str, step: Step) -> impl Future<Output = Result<Value, String>> + Send;
    /// `GET /internal/engine/events?job_id=&after=&timeout=`: `{"known": bool, "events": [...]}`.
    fn events(&self, job_id: &str, after: u64, timeout: f64) -> impl Future<Output = Result<Value, String>> + Send;
    /// `POST /internal/engine/control` with [`control_body`].
    fn control(&self, body: &Value) -> impl Future<Output = Result<Value, String>> + Send;
    /// `GET /internal/engine/watch?after=`: the engines' watchdog events after `after` and the live state the supervisor reads
    /// (`EngineHost.watch`).
    fn watch(&self, after: u64) -> impl Future<Output = Result<Value, String>> + Send;
}

/// The body of a control change: pause all, or one job's stop, pause and skip (a flag left `None` is left as it is).
pub fn control_body(paused_all: Option<bool>, job_id: Option<&str>, cancel: Option<bool>, pause: Option<bool>, skip: Option<bool>) -> Value {
    let mut m = Map::new();
    for (k, v) in [("paused_all", paused_all), ("cancel", cancel), ("pause", pause), ("skip", skip)] {
        if let Some(b) = v {
            m.insert(k.into(), json!(b));
        }
    }
    if let Some(j) = job_id {
        m.insert("job_id".into(), json!(j));
    }
    Value::Object(m)
}

/// The body that ends a job's run on the host: `abort` cancels its task (the run ends as a shutdown), `terminate` ends its isolated
/// worker.
pub fn end_body(job_id: &str, abort: bool, terminate: bool) -> Value {
    json!({"job_id": job_id, "abort": abort, "terminate": terminate})
}

/// What an engine raised, as the host tells it.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub type_name: String,
    pub message: String,
    pub is_timeout: bool,
    pub is_os_error: bool,
    pub is_input_error: bool,
    /// Python's traceback, for the log line.
    pub traceback: String,
}

impl Failure {
    pub fn info(&self) -> FailureInfo<'_> {
        FailureInfo { type_name: &self.type_name, message: &self.message, is_timeout: self.is_timeout, is_os_error: self.is_os_error, is_input_error: self.is_input_error }
    }
}

/// What came of the engine, as the host tells it.
#[derive(Debug, Clone, PartialEq)]
pub enum HostOutcome {
    Returned,
    Skipped,
    Cancelled,
    /// The backend is shutting down (or the manager never said go): the job stays as it is.
    Shutdown,
    /// The engine raised; `pipeline` is the job's pipeline snapshot.
    Raised {
        failure: Failure,
        pipeline: Value,
    },
    /// The backend has no engine for the job's kind. The manager checks the engine list before it asks, so this is the two lists
    /// disagreeing; [`HostOutcome::no_engine_failure`] is the failure the operator then sees. The host does not wait for settled.
    NoEngine,
    /// An isolated engine's child process ended.
    Isolated {
        result: Option<Row>,
        exitcode: Option<i64>,
        pid: Option<i64>,
    },
}

impl HostOutcome {
    /// Whether the host waits for [`Step::Settled`] after it.
    pub fn waits_for_settled(&self) -> bool {
        !matches!(self, HostOutcome::Shutdown | HostOutcome::NoEngine)
    }

    /// The failure a [`HostOutcome::NoEngine`] is settled as.
    pub fn no_engine_failure() -> Failure {
        Failure {
            type_name: "RuntimeError".into(),
            message: "the backend has no engine for this kind of job".into(),
            is_timeout: false,
            is_os_error: false,
            is_input_error: false,
            traceback: String::new(),
        }
    }
}

/// One event of a run.
#[derive(Debug, Clone, PartialEq)]
pub enum HostEvent {
    SlotsTaken { isolated: bool },
    IsolatedStarted { pid: Option<i64> },
    SkipCleared,
    Outcome(HostOutcome),
    Drained(bool),
    Done,
}

fn flag(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn text(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

/// One event as the host writes it; an event this manager does not know is an error, as is an outcome of an unknown kind.
pub fn parse_event(v: &Value) -> Result<HostEvent, String> {
    Ok(match v.get("event").and_then(Value::as_str) {
        Some("slots_taken") => HostEvent::SlotsTaken { isolated: flag(v, "isolated") },
        Some("isolated_started") => HostEvent::IsolatedStarted { pid: v.get("pid").and_then(Value::as_i64) },
        Some("skip_cleared") => HostEvent::SkipCleared,
        Some("drained") => HostEvent::Drained(flag(v, "drained")),
        Some("done") => HostEvent::Done,
        Some("outcome") => HostEvent::Outcome(match v.get("kind").and_then(Value::as_str) {
            Some("returned") => HostOutcome::Returned,
            Some("skipped") => HostOutcome::Skipped,
            Some("cancelled") => HostOutcome::Cancelled,
            Some("shutdown") => HostOutcome::Shutdown,
            Some("raised") => {
                let f = v.get("failure").cloned().unwrap_or(Value::Null);
                HostOutcome::Raised {
                    failure: Failure {
                        type_name: text(&f, "type"),
                        message: text(&f, "message"),
                        is_timeout: flag(&f, "is_timeout"),
                        is_os_error: flag(&f, "is_os_error"),
                        is_input_error: flag(&f, "is_input_error"),
                        traceback: text(&f, "traceback"),
                    },
                    pipeline: v.get("pipeline").cloned().unwrap_or_else(|| json!({})),
                }
            }
            Some("no_engine") => HostOutcome::NoEngine,
            Some("isolated") => HostOutcome::Isolated {
                result: v.get("result").and_then(Value::as_object).cloned(),
                exitcode: v.get("exitcode").and_then(Value::as_i64),
                pid: v.get("pid").and_then(Value::as_i64),
            },
            other => return Err(format!("an outcome of an unknown kind: {other:?}")),
        }),
        other => return Err(format!("an event this manager does not know: {other:?}")),
    })
}

/// What the manager does at each step of a run: the writes of `_run_locked_impl` (see [`crate::execution`]).
pub trait RunSteps {
    /// The slots are taken: write the start (and, in process, the idempotency key and stage). An `Err` stops the run: the host is
    /// not told to go, and gives up as at a shutdown.
    fn slots_taken(&mut self, isolated: bool) -> Result<(), String>;
    fn isolated_started(&mut self, pid: Option<i64>);
    /// An engine consumed the skip: clear it in the control state.
    fn skip_cleared(&mut self);
    /// Settle the job.
    fn outcome(&mut self, outcome: &HostOutcome);
    /// The pipeline drained (or not): the cleanup's writes, the end of the execution and the release of its lanes.
    fn drained(&mut self, drained: bool);
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Ended {
    /// The host ran it to its end.
    Done,
    /// The host would not start it: it is running there already.
    AlreadyRunning,
    /// The host forgot the run or could not be reached: the backend went away. `outcome_seen` says whether the job was settled.
    Lost { reason: String, outcome_seen: bool },
}

/// The pace of a run's conversation.
#[derive(Debug, Clone)]
pub struct DriveConfig {
    /// How long each ask for events waits at the host.
    pub poll_seconds: f64,
    /// Failed requests in a row before the run is lost.
    pub attempts: u32,
    /// The wait after a failed request, doubled each time up to 8 times this.
    pub retry_delay: Duration,
}

impl Default for DriveConfig {
    fn default() -> Self {
        DriveConfig { poll_seconds: 20.0, attempts: 5, retry_delay: Duration::from_millis(250) }
    }
}

async fn retried<T, F, Fut>(cfg: &DriveConfig, mut call: F) -> Result<T, String>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    let mut delay = cfg.retry_delay;
    let mut last = String::new();
    for attempt in 0..cfg.attempts.max(1) {
        if attempt > 0 {
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(cfg.retry_delay * 8);
        }
        match call().await {
            Ok(v) => return Ok(v),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Run one job on the host, from asking it to start to its end.
pub async fn drive<L: EngineLink + Sync>(link: &L, job_id: &str, steps: &mut (dyn RunSteps + Send), cfg: &DriveConfig) -> Ended {
    let lost = |reason: String, outcome_seen: bool| Ended::Lost { reason, outcome_seen };
    // asked once: a start whose answer was lost would read as "already running" when asked again
    match link.run(job_id).await {
        Err(e) => return lost(format!("the engine host did not answer: {e}"), false),
        Ok(v) if !flag(&v, "started") => return Ended::AlreadyRunning,
        Ok(_) => {}
    }
    let mut after = 0u64;
    let mut outcome_seen = false;
    loop {
        let answer = match retried(cfg, || link.events(job_id, after, cfg.poll_seconds)).await {
            Ok(v) => v,
            Err(e) => return lost(format!("the engine host did not answer: {e}"), outcome_seen),
        };
        if !flag(&answer, "known") {
            return lost("the engine host no longer knows the run".into(), outcome_seen);
        }
        for raw in answer.get("events").and_then(Value::as_array).into_iter().flatten() {
            let seq = raw.get("seq").and_then(Value::as_u64).unwrap_or(0);
            if seq <= after {
                continue; // already handled
            }
            if seq != after + 1 {
                return lost(format!("the engine host skipped from event {after} to {seq}"), outcome_seen);
            }
            after = seq;
            let event = match parse_event(raw) {
                Ok(e) => e,
                Err(e) => return lost(e, outcome_seen),
            };
            match event {
                HostEvent::SlotsTaken { isolated } => {
                    if let Err(e) = steps.slots_taken(isolated) {
                        return lost(format!("the start could not be written: {e}"), outcome_seen);
                    }
                    if let Err(e) = retried(cfg, || link.advance(job_id, Step::Go)).await {
                        return lost(format!("the engine host did not answer: {e}"), outcome_seen);
                    }
                }
                HostEvent::IsolatedStarted { pid } => steps.isolated_started(pid),
                HostEvent::SkipCleared => steps.skip_cleared(),
                HostEvent::Outcome(outcome) => {
                    steps.outcome(&outcome);
                    outcome_seen = true;
                    if outcome.waits_for_settled() {
                        if let Err(e) = retried(cfg, || link.advance(job_id, Step::Settled)).await {
                            return lost(format!("the engine host did not answer: {e}"), outcome_seen);
                        }
                    }
                }
                HostEvent::Drained(drained) => steps.drained(drained),
                HostEvent::Done => return Ended::Done,
            }
        }
    }
}
