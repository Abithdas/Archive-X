//! How the manager runs a job (`jobs/manager.py` `_worker`, `_run_job`, `_run_locked_impl`, `wait_if_paused`, `_completion_outcome`),
//! as the steps between its waits.
//!
//! Python runs a job as one coroutine that waits several times: for the pause to lift, for the resource slots and the transfer gate,
//! for the engine. The steps here are the parts between those waits, in Python's order; the Rust manager does the waiting:
//!
//! 1. [`admit`]: the worker takes the job off the queue: start it, put it back after a pause, or drop it;
//! 2. [`begin`]: the checks before a run (finished, paused, manual-only, stopped, removed kind) and the execution and its lanes;
//! 3. [`gate`], then while it says to wait [`PauseWait`], then [`after_pause`]: a stop or a pause that came in meanwhile;
//! 4. [`start`]: the job is `RUNNING`; after the slots, [`slots_taken`]; then [`isolated_started`] or [`in_process_begin`];
//! 5. the engine runs; [`settle`] writes what came of it ([`Outcome`]);
//! 6. [`after_run`] and [`end`]: what Python's two `finally` blocks do.
//!
//! `tests/execution.rs` replays what Python's manager did (`tools/parity/gen_execution_vectors.py`).

use ax_core::governor_policy::Governor;
use ax_core::resource_policy::ResourcePolicy;
use ax_db::jobs::{self, JobError, JournalEntry};
use ax_db::leases::{self, Admission, Execution, LaneRequest, Now};
use ax_db::rusqlite::{Connection, OptionalExtension};
use ax_db::{job_reads, rusqlite};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::controls::{ControlState, Effect};
use crate::manager_policy::{self, job_is_manual, py_str, truthy, PyError};
use crate::orchestrator::{parse_iso, FailureInfo, ManagerView, OrchError, Orchestrator};
use crate::recovery::{self, checkpoint_for, job_name, LogLine, RecoveryError, JOB_NAMES, MANUAL_ONLY_JOBS};

/// `config.EXECUTION_LANE_LEASE_SECONDS`.
pub const EXECUTION_LANE_LEASE_SECONDS: i64 = 45;
/// `isolated_worker.ISOLATED_JOB_ENGINES`: the kinds that run in a child process.
pub const ISOLATED_JOB_TYPES: [&str; 1] = ["ENTITY_IMAGE_SYNC"];
/// `background_priority.AUTOMATIC_JOB_STAGE`.
const AUTOMATIC_JOB_STAGE: [(&str, &str); 3] = [("PREVIEW_PREFETCH", "snapshot"), ("ASSET_PREFETCH", "artwork"), ("BACKUP_CREATE", "maintenance")];

const TERMINAL: [&str; 4] = ["COMPLETED", "COMPLETED_WITH_ERRORS", "CANCELLED", "FAILED"];
const TRANSIENT: [&str; 6] = ["lane_busy", "lane_capacity", "lane_draining", "delayed", "resource", "dependency"];

#[derive(Debug)]
pub enum ExecError {
    Job(JobError),
    Orchestrator(OrchError),
    Python(PyError),
}

impl std::fmt::Display for ExecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExecError::Job(e) => write!(f, "{e}"),
            ExecError::Orchestrator(e) => write!(f, "{e}"),
            ExecError::Python(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ExecError {}

impl From<JobError> for ExecError {
    fn from(e: JobError) -> Self {
        ExecError::Job(e)
    }
}
impl From<OrchError> for ExecError {
    fn from(e: OrchError) -> Self {
        ExecError::Orchestrator(e)
    }
}
impl From<PyError> for ExecError {
    fn from(e: PyError) -> Self {
        ExecError::Python(e)
    }
}
impl From<rusqlite::Error> for ExecError {
    fn from(e: rusqlite::Error) -> Self {
        ExecError::Job(e.into())
    }
}
impl From<RecoveryError> for ExecError {
    fn from(e: RecoveryError) -> Self {
        match e {
            RecoveryError::Job(e) => ExecError::Job(e),
            RecoveryError::Python(e) => ExecError::Python(e),
        }
    }
}

type R<T> = Result<T, ExecError>;

type Row = Map<String, Value>;

fn text<'a>(job: &'a Row, key: &str) -> &'a str {
    job.get(key).and_then(Value::as_str).unwrap_or("")
}

fn status(job: &Row) -> String {
    text(job, "status").to_uppercase()
}

fn get(c: &Connection, job_id: &str) -> R<Option<Row>> {
    Ok(job_reads::get_job(c, job_id)?)
}

fn get_or_empty(c: &Connection, job_id: &str) -> R<Row> {
    Ok(get(c, job_id)?.unwrap_or_default())
}

fn update(c: &Connection, job_id: &str, pairs: &[(&str, Value)]) -> R<()> {
    let fields: Row = pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
    Ok(jobs::update_job(c, job_id, &fields)?)
}

fn first_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn log(message: String, level: &'static str, event: &'static str, job_id: &str) -> LogLine {
    LogLine { message, level, event, job_id: Some(job_id.into()), ..Default::default() }
}

/// `RecoveryCoordinator._ensure_tables`: the idempotency records are not in the schema; the coordinator adds them when the manager starts.
pub fn ensure_tables(c: &Connection) -> R<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS idempotency_records (
            key TEXT PRIMARY KEY,
            job_id TEXT,
            operation TEXT NOT NULL,
            status TEXT NOT NULL,
            result TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_idempotency_job ON idempotency_records(job_id, updated_at);",
    )?;
    Ok(())
}

/// `JOB_NAMES.get(job_type, job_type)`.
pub fn display_name(job_type: &str) -> &str {
    job_name(job_type)
}

/// What the worker does with a job it took off the queue.
#[derive(Debug, Clone, PartialEq)]
pub enum Admitted {
    /// Not started and not put back: it is no longer queued, or it waits for something that is not a moment away (Resume, a
    /// dependency the operator settles, the app stopping).
    Dropped,
    /// Put back on the queue after this many seconds (`_requeue_after`).
    Requeue(f64),
    /// Start it, unless the manager already has a task for it.
    Start,
}

/// One turn of `_worker`. `now`: the wall clock Python reads for a delayed job's wait.
#[allow(clippy::too_many_arguments)]
pub fn admit(
    c: &Connection,
    orch: &Orchestrator,
    mgr: &dyn ManagerView,
    resources: Option<&mut ResourcePolicy>,
    governor: Option<&mut Governor>,
    job_id: &str,
    stopping: bool,
    now: Now,
) -> R<Admitted> {
    match get(c, job_id)? {
        Some(job) if text(&job, "status") == "QUEUED" => {}
        _ => return Ok(Admitted::Dropped),
    }
    let (admitted, reason) = orch.prepare(c, mgr, resources, governor, job_id)?;
    if admitted {
        return Ok(Admitted::Start);
    }
    if !TRANSIENT.contains(&reason.as_str()) || stopping {
        return Ok(Admitted::Dropped);
    }
    let waiting = get_or_empty(c, job_id)?;
    let mut delay = if ["resource", "lane_capacity", "lane_busy"].contains(&reason.as_str()) { 0.5 } else { 1.0 };
    if reason == "delayed" || text(&waiting, "admission_state").to_uppercase() == "DELAYED" {
        if let Some(next) = waiting.get("next_run_at").filter(|v| truthy(v)) {
            delay = match parse_iso(&py_str(next)) {
                Some(target) => {
                    let seconds = (target - (now.secs as i128 * 1_000_000 + now.micros as i128)) as f64 / 1_000_000.0;
                    seconds.clamp(0.1, 5.0)
                }
                None => 1.0,
            };
        }
    }
    Ok(Admitted::Requeue(delay))
}

/// What came of the checks before a run.
#[derive(Debug, Clone, PartialEq)]
pub enum Begin {
    /// Nothing runs (the job is finished, paused, blocked, stopped, of a removed kind, or waits for a lane).
    Done,
    /// It runs under this execution; `job` is the row the run starts from.
    Run { execution: Execution, lane_keys: Vec<String>, job: Row },
}

/// `_run_job` up to the engine: the checks, then the execution and one slot in each of its lanes.
pub fn begin(c: &Connection, orch: &mut Orchestrator, st: &mut ControlState, mgr: &dyn ManagerView, job_id: &str, stopping: bool, now: Now) -> R<(Begin, Vec<Effect>)> {
    let mut effects = Vec::new();
    let Some(job) = get(c, job_id)? else { return Ok((Begin::Done, effects)) };
    let initial = status(&job);
    if TERMINAL.contains(&text(&job, "status")) {
        return Ok((Begin::Done, effects));
    }
    // a pause can win the race between admission and the task's start: the job stays paused
    if st.paused_jobs.contains(job_id) && ["QUEUED", "PAUSING", "PAUSED"].contains(&initial.as_str()) {
        if initial != "PAUSED" {
            update(c, job_id, &[("status", json!("PAUSED")), ("current_operation", json!("Paused before start"))])?;
        }
        return Ok((Begin::Done, effects));
    }
    let job_type = text(&job, "job_type");
    if MANUAL_ONLY_JOBS.contains(&job_type) && !job_is_manual(&job)? {
        update(c, job_id, &[("status", json!("CANCELLED")), ("current_operation", json!("Automatic entity data sync blocked — manual start required"))])?;
        effects.push(Effect::Log(log(format!("{} blocked: manual start required", job_name(job_type)), "INFO", "job.blocked", job_id)));
        return Ok((Begin::Done, effects));
    }
    if st.cancelled.contains(job_id) {
        update(c, job_id, &[("status", json!("CANCELLED")), ("detail", json!("Cancelled before start"))])?;
        st.cancelled.remove(job_id);
        st.paused_jobs.remove(job_id);
        st.skip_current.remove(job_id);
        return Ok((Begin::Done, effects));
    }
    if !JOB_NAMES.iter().any(|(t, _)| *t == job_type) {
        update(c, job_id, &[("status", json!("CANCELLED")), ("detail", json!("Module was removed"))])?;
        return Ok((Begin::Done, effects));
    }
    manager_policy::execution_keys(&job)?; // `_execution_keys(job)`: Python computes the job's lock keys here, and raises where it does
    let current = get_or_empty(c, job_id)?;
    if st.cancel_requested(stopping, job_id) || text(&current, "status") == "CANCELLED" {
        update(c, job_id, &[("status", json!("CANCELLED")), ("current_operation", json!("Cancelled"))])?;
        st.cancelled.remove(job_id);
        st.paused_jobs.remove(job_id);
        st.skip_current.remove(job_id);
        return Ok((Begin::Done, effects));
    }
    let execution = orch.start_execution(c, mgr, job_id)?;
    let lane_keys = mgr.lane_keys(&job);
    let request =
        LaneRequest { job_id, execution_id: &execution.execution_id, lane_ids: &lane_keys, lease_id: Some(&execution.lease_id), lease_seconds: EXECUTION_LANE_LEASE_SECONDS };
    if !leases::acquire_execution_lane_slots(c, now, &request, &mgr.lane_capacities(&lane_keys))? {
        orch.finish_execution(c, job_id, &execution.execution_id, "FAILED", "RESOURCE")?;
        let wait = Admission { reason: "EXECUTION_LANE_CAPACITY".into(), operation: Some("Waiting for execution lane capacity".into()), ..Default::default() };
        leases::set_job_admission(c, now, job_id, "WAITING", &wait)?;
        if !stopping {
            effects.push(Effect::RequeueAfter { job_id: job_id.into(), delay: 0.5 });
        }
        return Ok((Begin::Done, effects));
    }
    let job = get(c, job_id)?.unwrap_or(job);
    Ok((Begin::Run { execution, lane_keys, job }, effects))
}

/// Whether the run goes on to the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// The run ends here (stopped, or the app is shutting down while it was paused).
    Leave,
    /// Wait while it is paused ([`PauseWait`]), then ask [`after_pause`].
    Pause,
    Go,
}

fn stop_before_start(c: &Connection, st: &mut ControlState, job_id: &str, current: &str, operation: &str) -> R<Gate> {
    if !TERMINAL.contains(&current) {
        update(c, job_id, &[("status", json!("CANCELLED")), ("current_operation", json!(operation))])?;
    }
    st.forget(job_id);
    Ok(Gate::Leave)
}

/// The start of `_run_locked_impl`: a stop or a pause that came while the job took its lanes. `paused_all`: the manager is paused.
pub fn gate(c: &Connection, st: &mut ControlState, job_id: &str, paused_all: bool) -> R<Gate> {
    let current = status(&get_or_empty(c, job_id)?);
    if st.cancelled.contains(job_id) || current == "CANCEL_REQUESTED" {
        return stop_before_start(c, st, job_id, &current, "Stopped before operation start");
    }
    if paused_all || st.paused_jobs.contains(job_id) {
        if ["QUEUED", "RUNNING", "PAUSING"].contains(&current.as_str()) {
            update(c, job_id, &[("status", json!("PAUSED")), ("current_operation", json!("Paused before operation start"))])?;
        }
        return Ok(Gate::Pause);
    }
    Ok(Gate::Go)
}

/// `wait_if_paused`, a half-second at a time.
#[derive(Debug, Default)]
pub struct PauseWait {
    marked: bool,
}

impl PauseWait {
    /// Whether to wait another half-second. Marks the job `PAUSED` the first time (unless a stop came first).
    pub fn step(&mut self, c: &Connection, st: &ControlState, job_id: &str, paused_all: bool, stopping: bool) -> R<bool> {
        if !(paused_all || st.paused_jobs.contains(job_id)) || st.cancel_requested(stopping, job_id) {
            return Ok(false);
        }
        if !self.marked {
            let current = status(&get_or_empty(c, job_id)?);
            if current == "CANCEL_REQUESTED" {
                return Ok(false);
            }
            if current != "PAUSED" && current != "PAUSING" {
                update(c, job_id, &[("status", json!("PAUSED")), ("current_operation", json!("Paused"))])?;
            }
            self.marked = true;
        }
        Ok(true)
    }

    /// The end of the wait: a job it marked goes back to `RUNNING`, unless it is to stop.
    pub fn finish(&self, c: &Connection, st: &ControlState, job_id: &str, stopping: bool) -> R<()> {
        if self.marked && !st.cancel_requested(stopping, job_id) {
            let current = status(&get_or_empty(c, job_id)?);
            if current == "PAUSED" || current == "PAUSING" {
                update(c, job_id, &[("status", json!("RUNNING")), ("current_operation", json!("Resuming"))])?;
            }
        }
        Ok(())
    }
}

/// After the pause: stopped while paused, or the app stopping (the paused state is kept for start-up recovery), or go on.
pub fn after_pause(c: &Connection, st: &mut ControlState, job_id: &str, stopping: bool) -> R<Gate> {
    let current = status(&get_or_empty(c, job_id)?);
    if st.cancelled.contains(job_id) || current == "CANCEL_REQUESTED" {
        return stop_before_start(c, st, job_id, &current, "Stopped while paused");
    }
    Ok(if stopping { Gate::Leave } else { Gate::Go })
}

/// The job is `RUNNING`: the row, the journal's `JOB_STARTED` and the `started` line. `job` is the row the run started from.
pub fn start(c: &Connection, launch_id: &str, job_id: &str, job: &Row) -> R<Vec<Effect>> {
    update(
        c,
        job_id,
        &[
            ("status", json!("RUNNING")),
            ("current_operation", json!("Starting")),
            ("admission_state", json!("READY")),
            ("admission_reason", json!("")),
            ("next_run_at", Value::Null),
            ("worker_state", json!("EXECUTING")),
        ],
    )?;
    let checkpoint = checkpoint_for(c, job)?;
    recovery::record(
        c,
        launch_id,
        job_id,
        "JOB_STARTED",
        JournalEntry { status: Some("RUNNING".into()), checkpoint: (!checkpoint.is_null()).then_some(checkpoint), operation: Some("Starting".into()), ..Default::default() },
    )?;
    let destructive = job.get("destructive").is_some_and(truthy);
    let mut line = log(format!("{} started", job_name(text(job, "job_type"))), "INFO", "job.started", job_id);
    line.details = Some(json!({
        "job_type": job.get("job_type").cloned().unwrap_or(Value::Null),
        "source": job.get("source_channel").cloned().unwrap_or(Value::Null),
        "destination": job.get("destination_channel").cloned().unwrap_or(Value::Null),
        "destructive": destructive,
    }));
    Ok(vec![Effect::Log(line)])
}

/// With a resource manager, once its slots are taken: the operation before the engine starts.
pub fn slots_taken(c: &Connection, job_id: &str, isolated: bool) -> R<()> {
    update(c, job_id, &[("current_operation", json!(if isolated { "Starting isolated background worker" } else { "Starting" }))])
}

/// The child process of an isolated kind has started.
pub fn isolated_started(c: &Connection, job_id: &str) -> R<()> {
    update(c, job_id, &[("current_operation", json!("Running in isolated background worker"))])
}

/// `BackgroundPriorityGate.job_stage`: the background-priority stage an automatic job waits in, never an operator's.
pub fn job_stage(job: &Row) -> Option<&'static str> {
    let job_type = text(job, "job_type").trim().to_uppercase();
    let stage = || AUTOMATIC_JOB_STAGE.iter().find(|(t, _)| *t == job_type).map(|(_, s)| *s);
    if job_type == "PREVIEW_PREFETCH" || job_type == "ASSET_PREFETCH" {
        return stage();
    }
    let detail = match job.get("detail") {
        Some(Value::String(s)) if !s.is_empty() => serde_json::from_str::<Value>(s).ok()?,
        Some(Value::String(_)) | None | Some(Value::Null) => json!({}),
        Some(v) if !truthy(v) => json!({}),
        Some(v) => v.clone(),
    };
    if !detail.get("automatic_background").is_some_and(truthy) {
        return None;
    }
    stage()
}

/// `RecoveryCoordinator.idempotency_key`.
pub fn idempotency_key(job_id: &str, operation: &str, item: &str) -> String {
    let digest = Sha256::digest(format!("{job_id}:{operation}:{item}").as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect::<String>()[..48].to_string()
}

/// Before an in-process engine: its idempotency record (`begin_idempotent`) and, for automatic work, the background-priority wait.
/// `job` is the row the run started from. Returns the idempotency key, for [`Outcome::Returned`], and the stage to wait in.
pub fn in_process_begin(c: &Connection, launch_id: &str, job_id: &str, job: &Row) -> R<(String, Option<&'static str>)> {
    let item = job.get("current_item").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
    let job_type = job.get("job_type").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| "JOB".into());
    let key = idempotency_key(job_id, &job_type, &item);
    let operation = ["current_operation", "job_type"].iter().find_map(|k| job.get(*k).filter(|v| truthy(v)).map(py_str)).unwrap_or_else(|| "JOB".into());
    let done: Option<String> = c.query_row("SELECT status FROM idempotency_records WHERE key=?", [&key], |r| r.get(0)).optional()?;
    if !done.is_some_and(|s| s.to_uppercase() == "COMPLETED" || s.to_uppercase() == "COMPLETED_WITH_ERRORS") {
        let now = jobs::now_iso();
        c.execute(
            "INSERT INTO idempotency_records(key,job_id,operation,status,result,created_at,updated_at) VALUES(?,?,?,?,?,?,?) \
             ON CONFLICT(key) DO UPDATE SET job_id=excluded.job_id,operation=excluded.operation,status=excluded.status,updated_at=excluded.updated_at",
            rusqlite::params![key, job_id, operation, "STARTED", "", now, now],
        )?;
        let current = get(c, job_id)?.and_then(|j| j.get("status").and_then(Value::as_str).map(str::to_string));
        recovery::record(
            c,
            launch_id,
            job_id,
            "IDEMPOTENCY_STARTED",
            JournalEntry { status: current, operation: Some(operation), detail: Some(key.clone()), ..Default::default() },
        )?;
    }
    let stage = job_stage(job);
    if let Some(stage) = stage {
        update(c, job_id, &[("current_operation", json!(format!("Waiting for background priority · {stage}")))])?;
    }
    Ok((key, stage))
}

/// What came of the engine.
#[derive(Debug)]
pub enum Outcome<'a> {
    /// An in-process engine returned (its idempotency key from [`in_process_begin`]).
    Returned { idempotency_key: &'a str },
    /// `JobSkipped`: the job goes on with its next item.
    Skipped,
    /// `JobCancelled`.
    Cancelled,
    /// The task was cancelled because the app is shutting down: the job stays as it is and resumes at the next start.
    Shutdown,
    /// The engine raised.
    Raised { failure: FailureInfo<'a> },
    /// An isolated engine's child process ended: what it put on its result queue, if anything, and how it exited.
    Isolated { result: Option<&'a Row>, exitcode: Option<i64>, pid: Option<i64> },
}

/// A Python exception raised while the outcome was written, which Python's `except Exception` then handles as the engine's failure.
struct Raised {
    type_name: &'static str,
    message: String,
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Array(_) => "list",
        Value::String(_) => "str",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::Object(_) => "dict",
        Value::Null => "NoneType",
    }
}

fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        _ => None,
    }
}

/// `job_results.read(db, job_id) or {}`; a result that is not a dict raises `AttributeError` on its first `.get`.
fn job_result(c: &Connection, job_id: &str) -> R<Result<Row, Raised>> {
    let raw: Option<String> = c.query_row("SELECT value FROM settings WHERE key=?", [format!("job_state:result:{job_id}")], |r| r.get(0)).optional()?;
    // `db.setting` decodes the stored JSON (text it cannot decode stays text); `read` decodes a string once more
    let value = match raw {
        None => return Ok(Ok(Row::new())),
        Some(raw) => serde_json::from_str::<Value>(&raw).unwrap_or(Value::String(raw)),
    };
    if !truthy(&value) {
        return Ok(Ok(Row::new()));
    }
    let value = match value {
        Value::String(s) => match serde_json::from_str::<Value>(&s) {
            Ok(v) => v,
            Err(_) => return Ok(Ok(Row::new())),
        },
        Value::Object(m) => Value::Object(m),
        _ => return Ok(Ok(Row::new())), // `dict(<list or number>)` raises and `read` returns None
    };
    Ok(match value {
        Value::Object(m) => Ok(m),
        v if !truthy(&v) => Ok(Row::new()),
        v => Err(Raised { type_name: "AttributeError", message: format!("'{}' object has no attribute 'get'", type_name(&v)) }),
    })
}

/// Python's `round(x, 1)` of a float: the nearest tenth of the exact value.
fn round_tenth(x: f64) -> f64 {
    format!("{x:.1}").parse().unwrap_or(x)
}

/// The final status, outcome, percentage and summary.
type Completion = (&'static str, Value, f64, String);

/// `_completion_outcome`: the final status, outcome, percentage and summary, from what the job verified (never a forced 100%).
fn completion_outcome(c: &Connection, job_id: &str) -> R<Result<Completion, Raised>> {
    let job = get(c, job_id)?;
    let (mut final_status, mut outcome) = manager_policy::pipeline_completion_status(job.as_ref())?;
    let job = job.unwrap_or_default();
    let (mut progress, mut summary) = (100.0, String::new());
    if text(&job, "job_type") == "METADATA_CHANNEL_PIPELINE" {
        // any error on the way is swallowed
        let detail = match job.get("detail") {
            Some(Value::String(s)) if !s.is_empty() => serde_json::from_str::<Value>(s).ok(),
            Some(Value::String(_)) | Some(Value::Null) | None => Some(json!({})),
            Some(v) if !truthy(v) => Some(json!({})),
            Some(_) => None, // json.loads of a number raises
        };
        if let Some(Value::Object(d)) = detail {
            let p = match d.get("progress") {
                Some(Value::Object(p)) => p.get("overall_progress").and_then(number),
                _ => None, // a falsy value is `{}`, a truthy one that is not a dict raises
            };
            if let Some(p) = p {
                progress = p;
            }
        }
    } else {
        let result = match job_result(c, job_id)? {
            Ok(r) => r,
            Err(raised) => return Ok(Err(raised)),
        };
        if result.get("status").and_then(Value::as_str) == Some("COMPLETED_WITH_ERRORS") {
            final_status = "COMPLETED_WITH_ERRORS";
        }
        if let Some(p) = result.get("progress").and_then(number) {
            progress = p;
        }
        summary = result.get("summary").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
        if !summary.is_empty() {
            if let Value::Object(o) = &mut outcome {
                o.insert("summary".into(), json!(summary));
            }
        }
    }
    Ok(Ok((final_status, outcome, round_tenth(progress.clamp(0.0, 100.0)), summary)))
}

fn stopped(c: &Connection, job_id: &str, name: &str, effects: &mut Vec<Effect>) -> R<()> {
    update(c, job_id, &[("status", json!("CANCELLED")), ("current_operation", json!("Stopped"))])?;
    effects.push(Effect::Log(log(format!("{name} stopped"), "INFO", "job.cancelled", job_id)));
    Ok(())
}

/// The completed write, its journal entry (`journal`: an in-process engine) and its line.
fn completed(c: &Connection, launch_id: &str, job_id: &str, name: &str, journal: bool, effects: &mut Vec<Effect>) -> R<Result<(), Raised>> {
    let (final_status, outcome, progress, summary) = match completion_outcome(c, job_id)? {
        Ok(v) => v,
        Err(raised) => return Ok(Err(raised)),
    };
    let with_errors = final_status == "COMPLETED_WITH_ERRORS";
    let mut operation = String::from(if with_errors { "Completed with errors" } else { "Completed" });
    if !summary.is_empty() {
        operation = format!("{operation} · {summary}");
    }
    update(c, job_id, &[("status", json!(final_status)), ("progress", json!(progress)), ("current_operation", json!(operation))])?;
    if journal {
        let checkpoint = checkpoint_for(c, &get_or_empty(c, job_id)?)?;
        recovery::record(
            c,
            launch_id,
            job_id,
            if with_errors { "JOB_COMPLETED_WITH_ERRORS" } else { "JOB_COMPLETED" },
            JournalEntry {
                status: Some(final_status.into()),
                checkpoint: (!checkpoint.is_null()).then_some(checkpoint),
                operation: Some(operation.clone()),
                detail: Some(ax_core::pyjson::dumps_compact(&outcome, false)),
                ..Default::default()
            },
        )?;
    }
    let mut line = log(
        format!("{name} {}", operation.to_lowercase()),
        if with_errors { "WARN" } else { "SUCCESS" },
        if with_errors { "job.completed_with_errors" } else { "job.completed" },
        job_id,
    );
    line.details = Some(outcome);
    effects.push(Effect::Log(line));
    Ok(Ok(()))
}

#[allow(clippy::too_many_arguments)]
fn failed(
    c: &Connection,
    orch: &Orchestrator,
    launch_id: &str,
    job_id: &str,
    job: &Row,
    name: &str,
    failure: &FailureInfo,
    pipeline: &Value,
    jitter: u32,
    effects: &mut Vec<Effect>,
) -> R<()> {
    let job_type = job.get("job_type").cloned().unwrap_or(Value::Null);
    let (retry, class, delay) = orch.schedule_failure(c, job_id, failure, jitter)?;
    let operation_now = |c: &Connection| -> R<Option<String>> { Ok(get_or_empty(c, job_id)?.get("current_operation").and_then(Value::as_str).map(str::to_string)) };
    let error = format!("{}: {}", failure.type_name, failure.message);
    if retry {
        let delay = delay.unwrap_or(0.0);
        let checkpoint = checkpoint_for(c, &get_or_empty(c, job_id)?)?;
        recovery::record(
            c,
            launch_id,
            job_id,
            "JOB_RETRY_SCHEDULED",
            JournalEntry {
                status: Some("QUEUED".into()),
                checkpoint: (!checkpoint.is_null()).then_some(checkpoint),
                operation: operation_now(c)?,
                detail: Some(format!("{class}; retry in {delay:.1}s")),
                ..Default::default()
            },
        )?;
        let retry_count = get_or_empty(c, job_id)?.get("retry_count").cloned().unwrap_or(Value::Null);
        let mut line = log(format!("{name} retry scheduled after {class}: {}", failure.message), "WARN", "job.retry_scheduled", job_id);
        line.operation = operation_now(c)?;
        line.details = Some(json!({"job_type": job_type, "retry_count": retry_count, "failure_class": class, "delay": delay}));
        line.error = Some(error);
        effects.push(Effect::Log(line));
        effects.push(Effect::EnqueueKeepingAdmission(job_id.into()));
    } else {
        let message = first_chars(failure.message, 1000);
        update(c, job_id, &[("status", json!("FAILED")), ("error", json!(message)), ("failure_class", json!(class)), ("worker_state", json!("EXITED"))])?;
        let checkpoint = checkpoint_for(c, &get_or_empty(c, job_id)?)?;
        recovery::record(
            c,
            launch_id,
            job_id,
            "JOB_FAILED",
            JournalEntry {
                status: Some("FAILED".into()),
                checkpoint: (!checkpoint.is_null()).then_some(checkpoint),
                operation: operation_now(c)?,
                detail: Some(message),
                ..Default::default()
            },
        )?;
        let mut line = log(format!("{name} failed: {}", failure.message), "ERROR", "job.failed", job_id);
        line.operation = operation_now(c)?;
        line.details = Some(json!({"job_type": job_type, "pipeline": pipeline, "failure_class": class}));
        line.error = Some(error);
        effects.push(Effect::Log(line));
    }
    Ok(())
}

/// What the engine's end does to the job, as `_run_locked_impl` writes it. `job` is the row the run started from; `pipeline` is the
/// job's pipeline snapshot, for the line of a failure; `jitter` is what Python takes from `hash(job_id) % 20` for a retry's delay.
#[allow(clippy::too_many_arguments)]
pub fn settle(
    c: &Connection,
    orch: &Orchestrator,
    st: &ControlState,
    launch_id: &str,
    job_id: &str,
    job: &Row,
    outcome: Outcome,
    pipeline: &Value,
    stopping: bool,
    jitter: u32,
) -> R<Vec<Effect>> {
    let name = job_name(text(job, "job_type")).to_string();
    let mut effects = Vec::new();
    let raised = match outcome {
        Outcome::Shutdown => return Ok(effects),
        Outcome::Skipped => {
            update(c, job_id, &[("status", json!("RUNNING")), ("current_operation", json!("Skipped current item"))])?;
            effects.push(Effect::Log(log(format!("{name} skipped current queue item"), "INFO", "job.skipped_current", job_id)));
            return Ok(effects);
        }
        Outcome::Cancelled => {
            stopped(c, job_id, &name, &mut effects)?;
            return Ok(effects);
        }
        Outcome::Raised { failure } => {
            failed(c, orch, launch_id, job_id, job, &name, &failure, pipeline, jitter, &mut effects)?;
            return Ok(effects);
        }
        Outcome::Returned { idempotency_key } => {
            c.execute(
                "UPDATE idempotency_records SET status='COMPLETED',result=?,updated_at=? WHERE key=?",
                rusqlite::params![ax_core::pyjson::dumps_compact(&json!({"job_id": job_id, "status": "completed"}), false), jobs::now_iso(), idempotency_key],
            )?;
            if st.cancel_requested(stopping, job_id) {
                stopped(c, job_id, &name, &mut effects)?;
                None
            } else {
                completed(c, launch_id, job_id, &name, true, &mut effects)?.err()
            }
        }
        Outcome::Isolated { result, exitcode, pid } => {
            let flag = |k: &str| result.and_then(|r| r.get(k)).is_some_and(truthy);
            if st.cancel_requested(stopping, job_id) || (!flag("ok") && !flag("skipped") && flag("cancelled")) {
                stopped(c, job_id, &name, &mut effects)?;
                None
            } else if flag("ok") {
                completed(c, launch_id, job_id, &name, false, &mut effects)?.err()
            } else if flag("skipped") {
                update(c, job_id, &[("status", json!("RUNNING")), ("current_operation", json!("Skipped current queue item"))])?;
                effects.push(Effect::Log(log(format!("{name} skipped current queue item"), "INFO", "job.skipped_current", job_id)));
                None
            } else {
                let error = result
                    .and_then(|r| r.get("error"))
                    .filter(|v| truthy(v))
                    .map(py_str)
                    .unwrap_or_else(|| format!("isolated worker exited with code {}", exitcode.map(|e| e.to_string()).unwrap_or_else(|| "None".into())));
                update(
                    c,
                    job_id,
                    &[("status", json!("FAILED")), ("error", json!(first_chars(&error, 1000))), ("current_operation", json!("Isolated worker failed"))],
                )?;
                let mut line = log(format!("{name} failed in isolated worker: {error}"), "ERROR", "job.failed", job_id);
                line.operation = get_or_empty(c, job_id)?.get("current_operation").and_then(Value::as_str).map(str::to_string);
                line.details = Some(json!({"job_type": job.get("job_type").cloned().unwrap_or(Value::Null), "worker_pid": pid, "exitcode": exitcode}));
                line.error = Some(format!("RuntimeError: {error}"));
                effects.push(Effect::Log(line));
                None
            }
        }
    };
    if let Some(raised) = raised {
        // the exception Python raised while writing the outcome goes to its `except Exception` like an engine's
        let failure = FailureInfo { type_name: raised.type_name, message: &raised.message, is_timeout: false, is_os_error: false, is_input_error: false };
        failed(c, orch, launch_id, job_id, job, &name, &failure, pipeline, jitter, &mut effects)?;
    }
    Ok(effects)
}

/// `_run_locked_impl`'s `finally`, after the engine (not after a [`Gate::Leave`]). `drained`: the job's pipeline went idle within
/// its grace period.
pub fn after_run(c: &Connection, st: &mut ControlState, job_id: &str, job: &Row, drained: bool) -> R<Vec<Effect>> {
    let mut effects = Vec::new();
    if !drained && update(c, job_id, &[("worker_state", json!("STOPPING")), ("current_operation", json!("Waiting for cancelled blocking operation to exit"))]).is_ok() {
        let name = job_name(text(job, "job_type"));
        effects.push(Effect::Log(log(format!("{name} cancellation drain exceeded grace period"), "WARN", "job.blocking_operation_drain_timeout", job_id)));
    }
    st.cancelled.remove(job_id);
    st.paused_jobs.remove(job_id);
    st.skip_current.remove(job_id);
    if TERMINAL.contains(&status(&get_or_empty(c, job_id)?).as_str()) {
        st.cancel_requested_at.remove(job_id);
        st.cancel_escalated.remove(job_id);
    }
    Ok(effects)
}

/// `_run_job`'s `finally`: the execution ends with the job's outcome (a job queued again counts as failed or interrupted for this
/// execution) and its lane slots are given back. Errors are ignored, as in Python.
pub fn end(c: &Connection, orch: &mut Orchestrator, job_id: &str, execution: &Execution) {
    if let Ok(latest) = get_or_empty(c, job_id) {
        let final_status = latest.get("status").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| "FAILED".into());
        let failure_class = latest.get("failure_class").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
        let execution_status = if final_status == "QUEUED" || final_status == "DELAYED" {
            if failure_class.is_empty() {
                "INTERRUPTED".to_string()
            } else {
                "FAILED".to_string()
            }
        } else {
            final_status
        };
        let _ = orch.finish_execution(c, job_id, &execution.execution_id, &execution_status, &failure_class);
    }
    let _ = leases::release_execution_lane_slots(c, Some(&execution.execution_id), None, "RELEASED");
}
