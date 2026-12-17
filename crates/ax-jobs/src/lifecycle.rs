//! One pass of the manager's lifecycle monitor (`jobs/manager.py` `_watch_job_lifecycle`, which Python runs every half second).
//!
//! A pass, in Python's order:
//! 1. a Stop whose worker has already gone is closed (`CANCELLED`, "Stopped"), and one still running after the grace period is
//!    escalated: the job's isolated worker is ended and its task cancelled, once;
//! 2. the execution leases of the jobs that still run are renewed, and jobs whose lease ran out are marked `INTERRUPTED` (the
//!    orchestrator's `recover_expired_leases`) and their tasks cancelled;
//! 3. a Telegram Transfer job is settled from its runner's state when the runner (its own thread in Python) has stopped: stopped,
//!    failed or completed.
//!
//! What the pass needs of the running manager is passed in ([`Live`], [`Runner`]); what it asks the manager to do comes back as
//! [`Effect`]s. `tests/lifecycle.rs` replays what Python did (`tools/parity/gen_lifecycle_vectors.py`).

use ax_db::job_reads;
use ax_db::jobs::{self, JobError};
use ax_db::rusqlite::Connection;
use serde_json::{json, Map, Value};

use crate::controls::{ControlState, Effect};
use crate::orchestrator::{OrchError, Orchestrator};
use crate::recovery::LogLine;

/// `max(5.0, getattr(config, "JOB_OPERATOR_CANCEL_GRACE_SECONDS", 20.0))`: `config.py` does not set it.
pub const CANCEL_GRACE_SECONDS: f64 = 20.0;

const TERMINAL: [&str; 4] = ["COMPLETED", "COMPLETED_WITH_ERRORS", "FAILED", "CANCELLED"];
const TRANSFER_TYPES: [&str; 2] = ["MEDIA_MANAGER", "TELEGRAM_TRANSFER"];

/// The manager's tasks as the pass sees them.
pub trait Live {
    /// The job has a task that has not finished (`task is not None and not task.done()`).
    fn live(&self, job_id: &str) -> bool;
    /// The job has a task at all, finished or not (`job_id in self.running`).
    fn has_task(&self, job_id: &str) -> bool;
    /// The execution each running job holds (`_execution_context`), in the manager's order.
    fn executions(&self) -> Vec<(String, String)>;
}

/// The Telegram Transfer runner's state (`media_manager.runner.RUNNER`).
#[derive(Debug, Clone, Default)]
pub struct Runner {
    pub last_job_id: Option<String>,
    pub running: bool,
    /// `str(runner.error)` when it is set (truthy).
    pub error: Option<String>,
    /// `runner.completed is not None or runner.seq`.
    pub finished: bool,
}

#[derive(Debug)]
pub enum LifecycleError {
    Orchestrator(OrchError),
    Job(JobError),
}

impl std::fmt::Display for LifecycleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LifecycleError::Orchestrator(e) => write!(f, "{e}"),
            LifecycleError::Job(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for LifecycleError {}

impl From<OrchError> for LifecycleError {
    fn from(e: OrchError) -> Self {
        LifecycleError::Orchestrator(e)
    }
}

impl From<JobError> for LifecycleError {
    fn from(e: JobError) -> Self {
        LifecycleError::Job(e)
    }
}

impl From<ax_db::rusqlite::Error> for LifecycleError {
    fn from(e: ax_db::rusqlite::Error) -> Self {
        LifecycleError::Job(e.into())
    }
}

fn text<'a>(job: &'a Map<String, Value>, key: &str) -> &'a str {
    job.get(key).and_then(Value::as_str).unwrap_or("")
}

fn fields(pairs: &[(&str, Value)]) -> Map<String, Value> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
}

fn log(message: String, level: &'static str, event: &'static str, job_id: Option<&str>, details: Option<Value>) -> Effect {
    Effect::Log(LogLine { message, level, event, job_id: job_id.map(str::to_string), details, ..Default::default() })
}

/// `_reconcile_job`: a late write after the job already reached a final state (the watchdog stopped it in between) is dropped.
fn reconcile(c: &Connection, job_id: &str, pairs: &[(&str, Value)]) -> Result<(), LifecycleError> {
    match jobs::update_job(c, job_id, &fields(pairs)) {
        Err(JobError::Invalid(m)) if m.starts_with("Invalid job transition") => {
            let current = job_reads::get_job(c, job_id)?.map(|j| text(&j, "status").to_string()).unwrap_or_default();
            if TERMINAL.contains(&current.as_str()) {
                Ok(())
            } else {
                Err(JobError::Invalid(m).into())
            }
        }
        other => Ok(other?),
    }
}

impl LifecycleError {
    /// The name of the exception Python raises for it (`type(exc).__name__`).
    pub fn python_name(&self) -> &'static str {
        match self {
            LifecycleError::Job(JobError::Invalid(_)) | LifecycleError::Orchestrator(OrchError::Db(JobError::Invalid(_))) => "ValueError",
            LifecycleError::Job(JobError::Conflict(_)) | LifecycleError::Orchestrator(OrchError::Db(JobError::Conflict(_))) => "RuntimeError",
            LifecycleError::Orchestrator(OrchError::Python(_)) => "Exception",
            _ => "OperationalError",
        }
    }
}

/// The monitor between passes: the last error it logged (Python logs each distinct failure once, not every half second).
#[derive(Debug, Default)]
pub struct Monitor {
    pub last_error: String,
}

impl Monitor {
    /// One pass. `stopping`: the app is shutting down (every job counts as asked to stop). An error ends the pass, after what it had
    /// already done; it is logged when it differs from the last one, and the next pass tries again.
    #[allow(clippy::too_many_arguments)]
    pub fn tick(&mut self, c: &Connection, orch: &mut Orchestrator, st: &mut ControlState, tasks: &dyn Live, runner: &Runner, stopping: bool, monotonic: f64) -> Vec<Effect> {
        let mut effects = Vec::new();
        if let Err(e) = pass(c, orch, st, tasks, runner, stopping, monotonic, &mut effects) {
            let error = format!("{}: {e}", e.python_name());
            if error != self.last_error {
                effects.push(log(format!("Job lifecycle reconciliation failed: {error}"), "WARN", "application", None, None));
                self.last_error = error;
            }
        }
        effects
    }
}

#[allow(clippy::too_many_arguments)]
fn pass(
    c: &Connection,
    orch: &mut Orchestrator,
    st: &mut ControlState,
    tasks: &dyn Live,
    runner: &Runner,
    stopping: bool,
    monotonic: f64,
    effects: &mut Vec<Effect>,
) -> Result<(), LifecycleError> {
    let active_now = job_reads::active_jobs(c, None)?;
    for job in &active_now {
        let id = text(job, "id");
        if text(job, "status").to_uppercase() != "CANCEL_REQUESTED" || id.is_empty() {
            continue;
        }
        let requested_at = *st.cancel_requested_at.entry(id.into()).or_insert(monotonic);
        if !tasks.live(id) {
            // the worker has gone: the stop is done (an error here is skipped, as in Python)
            if let Ok(Some(latest)) = job_reads::get_job(c, id) {
                if text(&latest, "status").to_uppercase() == "CANCEL_REQUESTED"
                    && jobs::update_job(c, id, &fields(&[("status", json!("CANCELLED")), ("worker_state", json!("STOPPED")), ("current_operation", json!("Stopped"))])).is_ok()
                {
                    effects.push(log("Job stop reconciled after worker exit".into(), "INFO", "job.cancelled", Some(id), None));
                }
            }
            st.cancel_requested_at.remove(id);
            st.cancel_escalated.remove(id);
            st.cancelled.remove(id);
            st.paused_jobs.remove(id);
            st.skip_current.remove(id);
            continue;
        }
        if monotonic - requested_at < CANCEL_GRACE_SECONDS || st.cancel_escalated.contains(id) {
            continue;
        }
        st.cancel_escalated.insert(id.into());
        effects.push(Effect::TerminateWorker(id.into()));
        effects.push(log(
            format!("Job did not stop cooperatively within {CANCEL_GRACE_SECONDS:.0}s; escalating cancellation"),
            "WARN",
            "job.cancel_escalated",
            Some(id),
            Some(json!({"job_type": job.get("job_type").cloned().unwrap_or(Value::Null), "grace_seconds": CANCEL_GRACE_SECONDS})),
        ));
        effects.push(Effect::CancelTask { job_id: id.into(), wait: false });
    }

    // durable execution leases: renewed for the jobs that still run, recovered for the ones that ran out
    for (jid, execution_id) in tasks.executions() {
        if tasks.live(&jid) {
            let _ = orch.heartbeat_execution(c, &jid, &execution_id, "RUNNING");
        }
    }
    for expired in orch.recover_expired_leases(c)? {
        if tasks.live(&expired) {
            effects.push(Effect::CancelTask { job_id: expired, wait: false });
        }
    }

    for job in &active_now {
        if !TRANSFER_TYPES.contains(&text(job, "job_type")) {
            continue;
        }
        let jid = text(job, "id");
        if jid.is_empty() || Some(jid) != runner.last_job_id.as_deref() || runner.running {
            continue;
        }
        let status = text(job, "status");
        if !["RUNNING", "CANCEL_REQUESTED", "PAUSING"].contains(&status) && !tasks.has_task(jid) {
            continue;
        }
        if status == "CANCEL_REQUESTED" || st.cancel_requested(stopping, jid) {
            reconcile(c, jid, &[("status", json!("CANCELLED")), ("current_operation", json!("Stopped"))])?;
            st.cancelled.remove(jid);
            continue;
        }
        if let Some(error) = &runner.error {
            let error: String = error.chars().take(1000).collect();
            reconcile(c, jid, &[("status", json!("FAILED")), ("error", json!(error)), ("current_operation", json!("Media Manager failed"))])?;
        } else if runner.finished {
            reconcile(c, jid, &[("status", json!("COMPLETED")), ("progress", json!(100)), ("current_operation", json!("Completed"))])?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // In Python the job can reach a final state on another thread between the monitor's snapshot and its write; a replay of one
    // thread cannot make that happen, so the drop is checked here.
    #[test]
    fn a_late_write_to_a_finished_job_is_dropped_and_any_other_refusal_is_not() {
        let c = Connection::open_in_memory().unwrap();
        ax_db::schema::create_fresh(&c).unwrap();
        for (id, status) in [("done", "COMPLETED"), ("pausing", "PAUSING")] {
            c.execute(
                "INSERT INTO jobs(id,job_type,status,created_at,updated_at) VALUES (?1,'TELEGRAM_TRANSFER',?2,'2031-01-01T00:00:00+00:00','2031-01-01T00:00:00+00:00')",
                [id, status],
            )
            .unwrap();
        }
        let failed = [("status", json!("FAILED")), ("current_operation", json!("Media Manager failed"))];
        reconcile(&c, "done", &failed).unwrap();
        assert_eq!(text(&job_reads::get_job(&c, "done").unwrap().unwrap(), "status"), "COMPLETED");
        let err = reconcile(&c, "pausing", &failed).unwrap_err();
        assert_eq!(err.to_string(), "Invalid job transition PAUSING -> FAILED");
        assert_eq!(err.python_name(), "ValueError");
    }
}
