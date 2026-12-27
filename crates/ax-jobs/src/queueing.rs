//! How work reaches the worker (`jobs/manager.py` `submit`, `_coalesce_duplicate_job`, `_enqueue_job`, `_requeue_after`, the start's
//! queue of jobs that came before it, `is_active`).
//!
//! The database is the durable truth; the queue in memory only orders the jobs the worker takes next. It holds each job once and at
//! most [`MAX_QUEUED`] of them (more wait as `ORCHESTRATOR_BACKPRESSURE`), ordered by the orchestrator's effective priority and then
//! by arrival, as Python's `asyncio.PriorityQueue` of `(priority, sequence, job id)`. `tests/queueing.rs` replays what Python did
//! (`tools/parity/gen_queueing_vectors.py`).

use std::collections::BTreeSet;

use ax_db::job_reads;
use ax_db::jobs::{self, JournalEntry};
use ax_db::leases::{self, Admission, Now};
use ax_db::rusqlite::Connection;
use serde_json::{json, Map, Value};

use crate::controls::ControlState;
use crate::execution::ExecError;
use crate::manager_policy::{self, py_str, truthy};
use crate::orchestrator::{priority_of, ManagerView, Orchestrator};

/// `max_queued_runtime_items`.
pub const MAX_QUEUED: usize = 256;
/// `COALESCIBLE_JOB_TYPES`: background kinds where a second identical request joins the first.
pub const COALESCIBLE_JOB_TYPES: [&str; 5] = ["ASSET_PREFETCH", "PREVIEW_PREFETCH", "SUGGESTION_SCAN", "METADATA_SYNC", "THUMBNAIL_INDEXER"];
/// `TRANSFER_FAMILY`.
pub const TRANSFER_FAMILY: [&str; 3] = ["TELEGRAM_TRANSFER", "UPLOAD_LOCAL", "MEDIA_MANAGER"];
/// `METADATA_ASSET_FAMILY`.
pub const METADATA_ASSET_FAMILY: [&str; 6] = ["METADATA_ASSETS", "METADATA_CHANNEL_PIPELINE", "METADATA_SYNC", "SUGGESTION_SCAN", "ENTITY_IMAGE_SYNC", "THUMBNAIL_INDEXER"];

type R<T> = Result<T, ExecError>;
type Row = Map<String, Value>;

/// The worker's queue. Created when the manager starts (`ControlState::queue_started`); before that, work waits in
/// `ControlState::pending_before_start`.
#[derive(Debug)]
pub struct Queue {
    entries: BTreeSet<(i64, u64, String)>,
    /// `_queued_ids`: the jobs on the queue, or taken off it and not yet looked at by the worker.
    pub queued_ids: BTreeSet<String>,
    /// `_queue_sequence`.
    pub sequence: u64,
    /// `max_queued_runtime_items`.
    pub max: usize,
}

impl Default for Queue {
    fn default() -> Self {
        Queue { entries: BTreeSet::new(), queued_ids: BTreeSet::new(), sequence: 0, max: MAX_QUEUED }
    }
}

impl Queue {
    /// The next job, as `queue.get()` gives it: the lowest priority number first, then the earliest. Like Python, the job stays
    /// in `queued_ids` until the worker looks at it ([`Queue::taken`]).
    pub fn take_next(&mut self) -> Option<String> {
        self.entries.pop_first().map(|(_, _, id)| id)
    }

    /// `self._queued_ids.discard(jid)`, the worker's first step.
    pub fn taken(&mut self, job_id: &str) {
        self.queued_ids.remove(job_id);
    }

    /// What is waiting, in order: `(priority, sequence, job id)`.
    pub fn entries(&self) -> Vec<(i64, u64, String)> {
        self.entries.iter().cloned().collect()
    }
}

fn update(c: &Connection, job_id: &str, pairs: &[(&str, Value)]) -> R<()> {
    let fields: Row = pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
    Ok(jobs::update_job(c, job_id, &fields)?)
}

fn field(job: &Row, key: &str) -> String {
    job.get(key).filter(|v| truthy(v)).map(py_str).unwrap_or_default()
}

/// `_enqueue_job`. `reset_admission`: the job is admitted afresh (`READY`); a retry or a requeue after a wait keeps its admission.
#[allow(clippy::too_many_arguments)]
pub fn enqueue(c: &Connection, orch: &Orchestrator, mgr: &dyn ManagerView, st: &mut ControlState, q: &mut Queue, job_id: &str, reset_admission: bool, now: Now) -> R<()> {
    if q.queued_ids.contains(job_id) {
        return Ok(());
    }
    if !st.queue_started {
        if !st.pending_before_start.iter().any(|j| j == job_id) {
            st.pending_before_start.push(job_id.into());
        }
        return Ok(());
    }
    let row = job_reads::get_job(c, job_id)?.unwrap_or_else(|| Row::from_iter([("job_type".to_string(), json!(""))]));
    if q.queued_ids.len() >= q.max {
        let wait = Admission {
            reason: "ORCHESTRATOR_BACKPRESSURE".into(),
            priority: Some(priority_of(&row)),
            operation: Some("Waiting for orchestrator capacity".into()),
            ..Default::default()
        };
        leases::set_job_admission(c, now, job_id, "WAITING", &wait)?;
        return Ok(());
    }
    let priority = orch.effective_priority(c, mgr, &row);
    if reset_admission {
        let ready = Admission { priority: Some(priority), operation: Some("Queued for admission".into()), ..Default::default() };
        let _ = leases::set_job_admission(c, now, job_id, "READY", &ready); // errors ignored, as in Python
    }
    q.sequence += 1;
    q.queued_ids.insert(job_id.into());
    q.entries.insert((priority, q.sequence, job_id.into()));
    Ok(())
}

/// `_coalesce_duplicate_job`: a queued background job identical to one already queued or running (same kind, source, destination
/// and detail) is cancelled into it. Returns whether it was.
pub fn coalesce_duplicate(c: &Connection, job_id: &str) -> R<bool> {
    let Some(job) = job_reads::get_job(c, job_id)? else { return Ok(false) };
    let job_type = job.get("job_type").and_then(Value::as_str).unwrap_or("");
    if !COALESCIBLE_JOB_TYPES.contains(&job_type) || job.get("status").and_then(Value::as_str) != Some("QUEUED") {
        return Ok(false);
    }
    let detail = job.get("detail").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
    for other in job_reads::active_jobs(c, Some(job_type))? {
        let other_id = other.get("id").map(py_str).unwrap_or_default();
        let other_status = other.get("status").and_then(Value::as_str).unwrap_or("");
        if other_id == job_id || (other_status != "QUEUED" && other_status != "RUNNING") {
            continue;
        }
        if field(&other, "source_channel") == field(&job, "source_channel")
            && field(&other, "destination_channel") == field(&job, "destination_channel")
            && field(&other, "detail") == detail
        {
            let target = other.get("id").cloned().unwrap_or(Value::Null);
            let shown = if target.is_null() { "None".to_string() } else { py_str(&target) };
            update(
                c,
                job_id,
                &[
                    ("status", json!("CANCELLED")),
                    ("current_operation", json!(format!("Coalesced into existing job {shown}"))),
                    ("detail", json!(format!("Coalesced into {shown}"))),
                ],
            )?;
            jobs::append_job_journal(
                c,
                job_id,
                "JOB_COALESCED",
                &JournalEntry {
                    status: Some("CANCELLED".into()),
                    operation: Some("Duplicate work coalesced".into()),
                    payload: Some(json!({"target_job_id": target})),
                    ..Default::default()
                },
            )?;
            return Ok(true);
        }
    }
    Ok(false)
}

/// `submit`: a new job joins an identical one, or goes on the queue (or waits for it).
pub fn submit(c: &Connection, orch: &Orchestrator, mgr: &dyn ManagerView, st: &mut ControlState, q: &mut Queue, job_id: &str, now: Now) -> R<()> {
    if coalesce_duplicate(c, job_id)? {
        return Ok(());
    }
    if !st.queue_started {
        if !st.pending_before_start.iter().any(|j| j == job_id) {
            st.pending_before_start.push(job_id.into());
        }
        return Ok(());
    }
    enqueue(c, orch, mgr, st, q, job_id, true, now)
}

/// The start's turn for the work that came before the queue existed: the queue starts, and that work goes on it in order. Python
/// does this between the start-up scan and the merge of waiting metadata jobs (`recovery::startup`, which the caller runs around it).
pub fn start_queue(c: &Connection, orch: &Orchestrator, mgr: &dyn ManagerView, st: &mut ControlState, q: &mut Queue, now: Now) -> R<()> {
    st.queue_started = true;
    for job_id in std::mem::take(&mut st.pending_before_start) {
        enqueue(c, orch, mgr, st, q, &job_id, true, now)?;
    }
    Ok(())
}

/// `_requeue_after`, once its wait is over: the job goes back on the queue (its admission kept) if it is still queued and the app is
/// not stopping.
#[allow(clippy::too_many_arguments)]
pub fn requeue_due(c: &Connection, orch: &Orchestrator, mgr: &dyn ManagerView, st: &mut ControlState, q: &mut Queue, job_id: &str, stopping: bool, now: Now) -> R<()> {
    if stopping {
        return Ok(());
    }
    match job_reads::get_job(c, job_id)? {
        Some(job) if job.get("status").and_then(Value::as_str) == Some("QUEUED") => enqueue(c, orch, mgr, st, q, job_id, false, now),
        _ => Ok(()),
    }
}

/// `is_active`: a job of this kind would run into active work. Transfers and Metadata & Assets kinds conflict when they share an
/// execution lane with an active job of those families; any other kind when one of its own kind is active.
pub fn is_active(c: &Connection, job_type: &str) -> R<bool> {
    if !TRANSFER_FAMILY.contains(&job_type) && !METADATA_ASSET_FAMILY.contains(&job_type) {
        return Ok(!job_reads::active_jobs(c, Some(job_type))?.is_empty());
    }
    let requested = Row::from_iter([("job_type".to_string(), json!(job_type)), ("detail".to_string(), json!("{}"))]);
    manager_policy::execution_keys(&requested)?; // computed by Python first, and raises where it does
    for active in job_reads::active_jobs(c, None)? {
        let t = active.get("job_type").and_then(Value::as_str).unwrap_or("");
        if !TRANSFER_FAMILY.contains(&t) && !METADATA_ASSET_FAMILY.contains(&t) {
            continue;
        }
        if manager_policy::execution_lanes_conflict(&requested, &active)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `transfer_active`.
pub fn transfer_active(c: &Connection) -> R<bool> {
    for t in TRANSFER_FAMILY {
        if !job_reads::active_jobs(c, Some(t))?.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `metadata_assets_active`.
pub fn metadata_assets_active(c: &Connection) -> R<bool> {
    for t in METADATA_ASSET_FAMILY {
        if !job_reads::active_jobs(c, Some(t))?.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}
