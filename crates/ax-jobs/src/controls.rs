//! The operator's controls of a job: `jobs/manager.py` `pause_job`, `resume_job`, `recover_job`, `cancel`, `watchdog_stop_unrecovered`
//! and the skip flag.
//!
//! Each control changes the job's row (in the caller's transaction) and the manager's in-memory control state ([`ControlState`]), and
//! returns what the running manager still has to do ([`Effect`]): pause, resume or stop the Telegram Transfer runner if it runs this job,
//! cancel the job's live task, queue the job, write a log line. Whether a job has a live task is the caller's to say (`live`), as is the
//! monotonic clock a stop request is timed by. Errors carry Python's message (the routes show it). `tests/controls.rs` replays what
//! Python did (`tools/parity/gen_controls_vectors.py`).
//!
//! `recover_job` waits in Python for the Telegram runner to stop before it changes anything: [`recover_job`] expects the caller to have
//! done that (the runner's thread is the caller's).

use std::collections::{BTreeMap, BTreeSet};

use ax_core::text::casefold;
use ax_db::job_reads;
use ax_db::jobs;
use ax_db::rusqlite::Connection;
use serde_json::{json, Map, Value};

use crate::recovery::{self, LogLine, RecoveryError, INTERRUPTED, JOB_NAMES, RECOVERING, RESTART_DISCARD_MAINTENANCE};

const TERMINAL: [&str; 4] = ["COMPLETED", "COMPLETED_WITH_ERRORS", "FAILED", "CANCELLED"];
const TRANSFER_TYPES: [&str; 2] = ["TELEGRAM_TRANSFER", "MEDIA_MANAGER"];

/// The manager's in-memory control state (`_cancelled`, `_paused_jobs`, `_skip_current`, `_cancel_requested_at`, `_cancel_escalated`,
/// `_pending_before_start`). Lost with the process; the job rows are the durable truth.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ControlState {
    pub cancelled: BTreeSet<String>,
    pub paused_jobs: BTreeSet<String>,
    pub skip_current: BTreeSet<String>,
    pub cancel_requested_at: BTreeMap<String, f64>,
    pub cancel_escalated: BTreeSet<String>,
    /// Jobs to queue once the worker starts (resumed before it did).
    pub pending_before_start: Vec<String>,
    /// The worker's queue exists (`self.queue is not None`).
    pub queue_started: bool,
}

impl ControlState {
    pub(crate) fn forget(&mut self, job_id: &str) {
        self.cancelled.remove(job_id);
        self.paused_jobs.remove(job_id);
        self.skip_current.remove(job_id);
        self.cancel_requested_at.remove(job_id);
        self.cancel_escalated.remove(job_id);
    }

    pub fn skip_current(&mut self, job_id: &str) {
        self.skip_current.insert(job_id.into());
    }

    pub fn skip_requested(&self, job_id: &str) -> bool {
        self.skip_current.contains(job_id)
    }

    pub fn pause_requested(&self, job_id: &str) -> bool {
        self.paused_jobs.contains(job_id)
    }

    pub fn clear_skip(&mut self, job_id: &str) {
        self.skip_current.remove(job_id);
    }

    /// `cancel_requested`: the app is stopping, or a stop was asked for this job.
    pub fn cancel_requested(&self, stopping: bool, job_id: &str) -> bool {
        stopping || self.cancelled.contains(job_id)
    }
}

/// Something the running manager does after a control.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Pause the Telegram Transfer runner if its current or last job is this one.
    PauseTransferRunner(String),
    /// Resume it, on the same condition.
    ResumeTransferRunner(String),
    /// Stop it, on the same condition.
    StopTransferRunner(String),
    /// Cancel the job's live task. `wait`: and wait for it to end before going on (`recover_job`).
    CancelTask {
        job_id: String,
        wait: bool,
    },
    /// Terminate the job's isolated worker process, if it has one.
    TerminateWorker(String),
    /// Forget the job's task (`self.running.pop`).
    DropTask(String),
    /// Put the job on the worker's queue (`_enqueue_job`).
    Enqueue(String),
    /// Put it back without resetting its admission (`_enqueue_job(jid, reset_admission=False)`, a retry).
    EnqueueKeepingAdmission(String),
    /// Put it back after a pause, if it is still `QUEUED` then and the app is not stopping (`_requeue_after`).
    RequeueAfter {
        job_id: String,
        delay: f64,
    },
    Log(LogLine),
}

#[derive(Debug)]
pub enum ControlError {
    /// Python's `ValueError`, shown to the operator.
    Refused(String),
    /// What Python raises by accident (a detail that is JSON but not an object), as its message.
    Python(String),
    Db(RecoveryError),
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ControlError::Refused(m) | ControlError::Python(m) => write!(f, "{m}"),
            ControlError::Db(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ControlError {}

impl<E: Into<RecoveryError>> From<E> for ControlError {
    fn from(e: E) -> Self {
        ControlError::Db(e.into())
    }
}

type R<T> = Result<T, ControlError>;

fn refused<T>(m: impl Into<String>) -> R<T> {
    Err(ControlError::Refused(m.into()))
}

fn text<'a>(job: &'a Map<String, Value>, key: &str) -> &'a str {
    job.get(key).and_then(Value::as_str).unwrap_or("")
}

fn update(c: &Connection, job_id: &str, pairs: &[(&str, Value)]) -> R<()> {
    let fields: Map<String, Value> = pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
    jobs::update_job(c, job_id, &fields)?;
    Ok(())
}

fn get(c: &Connection, job_id: &str) -> R<Option<Map<String, Value>>> {
    Ok(job_reads::get_job(c, job_id)?)
}

fn status(job: &Map<String, Value>) -> String {
    text(job, "status").to_uppercase()
}

/// `JOB_NAMES.get(job_type, fallback)`.
fn name_or<'a>(job_type: &'a str, fallback: &'a str) -> &'a str {
    JOB_NAMES.iter().find(|(t, _)| *t == job_type).map(|(_, n)| *n).unwrap_or(fallback)
}

fn log(message: String, level: &'static str, event: &'static str, job_id: &str, details: Option<Value>) -> Effect {
    Effect::Log(LogLine { message, level, event, job_id: Some(job_id.into()), details, ..Default::default() })
}

/// The detail with `resume_after_restart` set, as `json.dumps(payload, ensure_ascii=False)` writes it. Python reads the detail with
/// `json.loads` (anything unreadable is `{}`) and fails on a value that is not an object.
fn with_resume_marker(detail: &str) -> R<String> {
    let mut payload = match serde_json::from_str::<Value>(detail) {
        Ok(v) => v,
        Err(_) => Value::Object(Map::new()),
    };
    match &mut payload {
        Value::Object(m) => {
            m.insert("resume_after_restart".into(), Value::Bool(true));
        }
        Value::Array(_) => return Err(ControlError::Python("list indices must be integers or slices, not str".into())),
        other => {
            let kind = match other {
                Value::String(_) => "str",
                Value::Bool(_) => "bool",
                Value::Number(n) if n.is_f64() => "float",
                Value::Number(_) => "int",
                _ => "NoneType",
            };
            return Err(ControlError::Python(format!("'{kind}' object does not support item assignment")));
        }
    }
    Ok(ax_core::pyjson::dumps(&payload, false))
}

/// `job.get("detail") or "{}"`.
fn detail_or_empty(job: &Map<String, Value>) -> String {
    match job.get("detail") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => "{}".into(),
    }
}

/// `pause_job`: a queued job is paused at once, a running one asked to pause at its next safe point. Returns the state reached.
pub fn pause_job(c: &Connection, st: &mut ControlState, job_id: &str) -> R<(String, Vec<Effect>)> {
    let Some(job) = get(c, job_id)? else { return refused("Job not found") };
    let s = status(&job);
    if TERMINAL.contains(&s.as_str()) {
        return refused(format!("Job is already {}", s.to_lowercase().replace('_', " ")));
    }
    if s == INTERRUPTED || s == RECOVERING {
        return refused("Interrupted/recovering jobs cannot be paused. Use Recover & Resume or Stop.");
    }
    if s == "CANCEL_REQUESTED" {
        return refused("Job is stopping and cannot be paused");
    }
    if !["QUEUED", "RUNNING", "PAUSING", "PAUSED"].contains(&s.as_str()) {
        return refused(format!("Job cannot be paused from {}", if s.is_empty() { "unknown" } else { &s }));
    }
    st.paused_jobs.insert(job_id.into());
    let mut effects = Vec::new();
    if TRANSFER_TYPES.contains(&text(&job, "job_type")) {
        effects.push(Effect::PauseTransferRunner(job_id.into()));
    }
    let reached = match s.as_str() {
        "QUEUED" => {
            update(c, job_id, &[("status", json!("PAUSED")), ("current_operation", json!("Paused before start"))])?;
            "PAUSED"
        }
        "RUNNING" => {
            update(c, job_id, &[("status", json!("PAUSING")), ("current_operation", json!("Pause requested — finishing current safe operation"))])?;
            "PAUSING"
        }
        "PAUSED" => "PAUSED",
        _ => "PAUSING",
    };
    Ok((reached.into(), effects))
}

/// `resume_job`: a job with a live task carries on; one without goes back on the queue.
pub fn resume_job(c: &Connection, st: &mut ControlState, job_id: &str, live: bool) -> R<(String, Vec<Effect>)> {
    let Some(job) = get(c, job_id)? else { return refused("Job not found") };
    let s = status(&job);
    if s != "PAUSED" && s != "PAUSING" {
        return refused(format!("Job cannot be resumed from {}", if s.is_empty() { "unknown" } else { &s }));
    }
    st.paused_jobs.remove(job_id);
    let mut effects = Vec::new();
    let transfer = TRANSFER_TYPES.contains(&text(&job, "job_type"));
    if transfer {
        effects.push(Effect::ResumeTransferRunner(job_id.into()));
    }
    if live {
        update(c, job_id, &[("status", json!("RUNNING")), ("current_operation", json!("Resuming"))])?;
        return Ok(("RUNNING".into(), effects));
    }
    let mut detail = detail_or_empty(&job);
    // a transfer stopped by a restart restores its saved manifest instead of asking to be set up again
    if transfer && casefold(text(&job, "current_operation")).contains("interrupted by restart") {
        detail = with_resume_marker(&detail)?;
    }
    update(c, job_id, &[("status", json!("QUEUED")), ("current_operation", json!("Resuming")), ("detail", json!(detail))])?;
    if !st.queue_started {
        if !st.pending_before_start.iter().any(|j| j == job_id) {
            st.pending_before_start.push(job_id.into());
        }
    } else {
        effects.push(Effect::Enqueue(job_id.into()));
    }
    Ok(("QUEUED".into(), effects))
}

/// `recover_job`: hard-recover a stalled or interrupted job without restarting the app. The caller has already stopped the Telegram
/// runner if it was running this job. Returns Python's answer (`{"ok", "action", "status"}`).
pub fn recover_job(c: &Connection, st: &mut ControlState, job_id: &str, live: bool, launch_id: &str) -> R<(Value, Vec<Effect>)> {
    let Some(job) = get(c, job_id)? else { return refused("Job not found") };
    let s = text(&job, "status").to_string();
    if !["RUNNING", "PAUSING", "QUEUED", INTERRUPTED, RECOVERING].contains(&s.as_str()) {
        if s == "PAUSED" {
            let (_, effects) = resume_job(c, st, job_id, live)?;
            return Ok((json!({"ok": true, "action": "resumed", "status": "QUEUED"}), effects));
        }
        return refused(format!("Job is not recoverable from {}", if s.is_empty() { "unknown" } else { &s }));
    }
    let mut effects = Vec::new();
    if s == INTERRUPTED {
        let began = recovery::begin_recovery(c, job_id, launch_id)?;
        effects.extend(began.map(Effect::Log));
        update(c, job_id, &[("status", json!("QUEUED")), ("current_operation", json!("Recovery queued from persisted checkpoint"))])?;
        let now = get(c, job_id)?.unwrap_or_default();
        recovery::record_event(c, launch_id, job_id, "RECOVERY_QUEUED", Some("QUEUED"), recovery::checkpoint_for(c, &now)?)?;
    } else if s == RECOVERING {
        update(c, job_id, &[("status", json!("QUEUED")), ("current_operation", json!("Recovery retry queued"))])?;
    }
    if live {
        st.cancelled.insert(job_id.into());
        effects.push(Effect::CancelTask { job_id: job_id.into(), wait: true });
    }
    effects.push(Effect::DropTask(job_id.into()));
    st.cancelled.remove(job_id);
    st.paused_jobs.remove(job_id);
    st.skip_current.remove(job_id);
    let mut detail = detail_or_empty(&job);
    if TRANSFER_TYPES.contains(&text(&job, "job_type")) {
        detail = with_resume_marker(&detail)?;
    }
    update(c, job_id, &[("status", json!("QUEUED")), ("current_operation", json!("Recovered — resuming from saved state")), ("detail", json!(detail))])?;
    effects.push(Effect::Enqueue(job_id.into()));
    let jt = text(&job, "job_type");
    effects.push(log(format!("{} manually recovered and re-queued", name_or(jt, jt)), "WARN", "job.recovered", job_id, None));
    Ok((json!({"ok": true, "action": "recovered", "status": "QUEUED"}), effects))
}

/// `cancel`: Stop. A job with no live task is cancelled at once; a running one is asked to stop and finishes cooperatively (the
/// lifecycle monitor escalates it after a while, timed from `monotonic`). Returns the state reached.
pub fn cancel(c: &Connection, st: &mut ControlState, job_id: &str, live: bool, monotonic: f64) -> R<(String, Vec<Effect>)> {
    let Some(job) = get(c, job_id)? else {
        st.forget(job_id);
        return refused("Job not found");
    };
    let s = status(&job);
    if TERMINAL.contains(&s.as_str()) {
        st.forget(job_id); // stale controls must never poison the in-memory cancel set
        return Ok((s, Vec::new()));
    }
    if !["QUEUED", "RUNNING", "PAUSING", "PAUSED", "CANCEL_REQUESTED", INTERRUPTED, RECOVERING].contains(&s.as_str()) {
        return refused(format!("Job cannot be stopped from {}", if s.is_empty() { "unknown" } else { &s }));
    }
    st.cancelled.insert(job_id.into());
    st.paused_jobs.remove(job_id);
    st.skip_current.remove(job_id);
    if s == INTERRUPTED || s == RECOVERING {
        update(c, job_id, &[("status", json!("CANCELLED")), ("current_operation", json!("Stopped; pending recovery discarded"))])?;
        st.cancelled.remove(job_id);
        return Ok(("CANCELLED".into(), Vec::new()));
    }
    let jt = text(&job, "job_type").to_string();
    let mut effects = Vec::new();
    if RESTART_DISCARD_MAINTENANCE.contains(&jt.as_str()) {
        recovery::suppress_maintenance(c, &jt, job_id, "Operator stopped automatic maintenance; explicit retry required")?;
        effects.push(log(
            format!("{} operator suppression enabled", name_or(&jt, &jt)),
            "INFO",
            "job.maintenance_suppressed",
            job_id,
            Some(json!({"job_type": jt})),
        ));
        if live {
            effects.push(Effect::CancelTask { job_id: job_id.into(), wait: false });
        }
        update(c, job_id, &[("status", json!("CANCELLED")), ("current_operation", json!("Stopped — disposable maintenance cancelled"))])?;
        st.cancel_requested_at.remove(job_id);
        st.cancel_escalated.remove(job_id);
        st.cancelled.remove(job_id);
        return Ok(("CANCELLED".into(), effects));
    }
    if TRANSFER_TYPES.contains(&jt.as_str()) {
        effects.push(Effect::StopTransferRunner(job_id.into()));
    }
    if !live {
        update(c, job_id, &[("status", json!("CANCELLED")), ("current_operation", json!("Cancelled before resume"))])?;
        st.cancel_requested_at.remove(job_id);
        st.cancel_escalated.remove(job_id);
        st.cancelled.remove(job_id);
        return Ok(("CANCELLED".into(), effects));
    }
    if s != "CANCEL_REQUESTED" {
        update(c, job_id, &[("status", json!("CANCEL_REQUESTED")), ("current_operation", json!("Stop requested — finishing current operation"))])?;
    }
    st.cancel_requested_at.entry(job_id.into()).or_insert(monotonic);
    Ok(("CANCEL_REQUESTED".into(), effects))
}

/// `watchdog_stop_unrecovered`: close a job whose watchdog grace ran out. A normal stop is asked first (its error is ignored, as in
/// Python), then the job's worker and task are ended and the row made terminal. `false` when the job is not active.
pub fn watchdog_stop_unrecovered(c: &Connection, st: &mut ControlState, job_id: &str, reason: &str, live: bool, monotonic: f64) -> R<(bool, Vec<Effect>)> {
    let job = get(c, job_id)?.unwrap_or_default();
    let s = status(&job);
    if !["RUNNING", "QUEUED", "PAUSING", "PAUSED", "CANCEL_REQUESTED", INTERRUPTED, RECOVERING].contains(&s.as_str()) {
        return Ok((false, Vec::new()));
    }
    let mut effects = match cancel(c, st, job_id, live, monotonic) {
        Ok((_, e)) => e,
        Err(ControlError::Db(e)) => return Err(ControlError::Db(e)),
        Err(_) => Vec::new(),
    };
    effects.push(Effect::TerminateWorker(job_id.into()));
    // Python's `task.done()` is still false right after the stop cancelled a maintenance task, so the task is cancelled a second time
    if live {
        effects.push(Effect::CancelTask { job_id: job_id.into(), wait: false });
    }
    let reason_or = if reason.is_empty() { "watchdog_unrecovered_stall" } else { reason };
    update(
        c,
        job_id,
        &[
            ("status", json!("CANCELLED")),
            ("worker_state", json!("STOPPED")),
            ("current_operation", json!("Stopped by watchdog after unrecovered-job recovery grace expired")),
            ("error", json!(reason_or.chars().take(1000).collect::<String>())),
        ],
    )?;
    let jt = text(&job, "job_type");
    effects.push(log(
        format!("{} force-stopped: {reason}", name_or(jt, if jt.is_empty() { "Job" } else { jt })),
        "ERROR",
        "watchdog.unrecovered_force_stop",
        job_id,
        Some(json!({"job_type": job.get("job_type").cloned().unwrap_or(Value::Null), "previous_status": s, "reason": reason.chars().take(1000).collect::<String>()})),
    ));
    Ok((true, effects))
}
