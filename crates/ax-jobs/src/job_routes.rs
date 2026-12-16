//! The job control routes of `web/routes_jobs.py`: what each one checks, which status it answers and what it asks the job manager to do.
//! Like the rest of Phase 3 this is a library the app does not serve yet: `ax-server` mounts it when the Rust manager runs the jobs, with
//! the manager behind [`JobRoutesHost`]. Sign-in is checked before these run, as `require_auth` is in Python.
//!
//! Recorded from the real routes over stub collaborators by `tools/parity/gen_job_routes_vectors.py` and replayed by
//! `tests/job_routes.rs`, status codes, bodies and the calls made, in order.

use crate::manager_policy::{py_str, truthy};
use serde_json::{json, Map, Value};

/// What the routes need from the database and the job manager.
pub trait JobRoutesHost {
    fn get_job(&mut self, job_id: &str) -> Option<Map<String, Value>>;
    fn is_active(&mut self, job_type: &str) -> bool;
    /// `validate_local_upload_folder`: `Err` with the reason a folder may not be uploaded from.
    fn validate_local_upload_folder(&mut self, folder: &str) -> Result<(), String>;
    /// `db.create_job(job_type, source, destination, False, ...)`; returns the new id.
    fn create_job(&mut self, job: &NewJob) -> String;
    fn submit(&mut self, job_id: &str);
    fn clear_maintenance_suppression(&mut self, job_type: &str, reason: &str);
    /// `jobs.recover_job`; `Err` is its `ValueError`.
    fn recover_job(&mut self, job_id: &str) -> Result<Value, String>;
    fn update_job(&mut self, job_id: &str, fields: Map<String, Value>);
    /// `jobs.recovery.record(job_id, event, status=..., operation=..., payload=...)`.
    fn record_recovery(&mut self, job_id: &str, event: &str, status: &str, operation: &str, payload: Value);
    fn pause_job(&mut self, job_id: &str) -> Result<Value, String>;
    fn resume_job(&mut self, job_id: &str) -> Result<Value, String>;
    fn skip_current(&mut self, job_id: &str);
    fn cancel(&mut self, job_id: &str) -> Result<Value, String>;
    /// The Media Manager runner's job and whether it is running.
    fn media_manager(&mut self) -> (String, bool);
    fn stop_media_manager(&mut self);
    fn recovery_snapshot(&mut self) -> Value;
    fn pipeline_snapshot(&mut self) -> Value;
}

/// The arguments of `db.create_job` other than the constant `False`; the last five are passed on as Python had them.
#[derive(Debug, Clone, PartialEq)]
pub struct NewJob {
    pub job_type: String,
    pub source: String,
    pub destination: String,
    pub detail: String,
    pub depends_on: Value,
    pub priority: Value,
    pub max_retries: Value,
    pub deadline_at: Value,
    pub resource_requirements: Value,
}

/// A route's answer: the status and the JSON body. An error is FastAPI's `{"detail": ...}`; an unhandled exception is a 500 whose
/// body is the text `Internal Server Error`.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub status: u16,
    pub body: Value,
}

fn ok(body: Value) -> Reply {
    Reply { status: 200, body }
}

fn error(status: u16, detail: &str) -> Reply {
    Reply { status, body: json!({ "detail": detail }) }
}

fn server_error() -> Reply {
    Reply { status: 500, body: json!("Internal Server Error") }
}

/// `str(value or fallback)` where Python's `or` takes the fallback for any falsy value.
fn or<'a>(value: Option<&'a Value>, fallback: Option<&'a Value>) -> Option<&'a Value> {
    match value {
        Some(v) if truthy(v) => Some(v),
        _ => fallback,
    }
}

fn text(value: Option<&Value>, default: &str) -> String {
    value.map(py_str).unwrap_or_else(|| default.to_string())
}

/// The job types the pause and resume controls accept.
pub const PAUSABLE: [&str; 13] = [
    "METADATA_SYNC",
    "SUGGESTION_SCAN",
    "ENTITY_IMAGE_SYNC",
    "THUMBNAIL_INDEXER",
    "METADATA_ASSETS",
    "METADATA_CHANNEL_PIPELINE",
    "UPLOAD_LOCAL",
    "MEDIA_MANAGER",
    "TELEGRAM_TRANSFER",
    "ASSET_PREFETCH",
    "PREVIEW_PREFETCH",
    "CONTENT_AUTOMATION",
    "BACKUP_CREATE",
];

fn field<'a>(job: &'a Map<String, Value>, key: &str) -> &'a Value {
    job.get(key).unwrap_or(&Value::Null)
}

fn status_of(job: &Map<String, Value>) -> Option<&str> {
    field(job, "status").as_str()
}

fn type_of(job: &Map<String, Value>) -> Option<&str> {
    field(job, "job_type").as_str()
}

/// `POST /api/jobs`: starts Metadata match or Upload Local Files, one active job of each.
pub fn create_job(host: &mut dyn JobRoutesHost, body: &Value) -> Reply {
    let Some(data) = body.as_object() else { return server_error() };
    let get = |k: &str| data.get(k);
    let job_type = text(or(get("job_type"), None), "");
    if job_type != "METADATA_SYNC" && job_type != "UPLOAD_LOCAL" {
        return error(400, "Unknown module");
    }
    if host.is_active(&job_type) {
        return error(409, "This module is already running — see Active jobs");
    }
    let empty = json!("");
    let source = text(or(get("source_channel"), Some(get("source").unwrap_or(&empty))), "");
    let destination = text(or(get("destination_channel"), Some(get("destination").unwrap_or(&empty))), "");
    let detail = text(Some(get("detail").unwrap_or(&empty)), "");
    let depends_on = match or(get("depends_on"), or(get("dependencies"), None)) {
        Some(Value::String(s)) => json!(s.split(',').map(str::trim).filter(|x| !x.is_empty()).collect::<Vec<_>>()),
        Some(v) => v.clone(),
        None => json!([]),
    };
    if job_type == "UPLOAD_LOCAL" {
        // `json.loads(detail or "{}")` where a failure means `{}`: an empty detail fails to parse, so it is `{}` too
        let parsed: Value = serde_json::from_str(&detail).unwrap_or_else(|_| json!({}));
        let Some(payload) = parsed.as_object() else { return server_error() };
        let folder = text(or(payload.get("folder"), None), "").trim().to_string();
        if folder.is_empty() {
            return error(400, "Local Upload requires a source folder.");
        }
        if let Err(reason) = host.validate_local_upload_folder(&folder) {
            return error(409, &reason);
        }
    }
    let job = NewJob {
        job_type,
        source,
        destination,
        detail,
        depends_on,
        priority: get("priority").cloned().unwrap_or(Value::Null),
        max_retries: get("max_retries").cloned().unwrap_or(json!(3)),
        deadline_at: get("deadline_at").cloned().unwrap_or(Value::Null),
        resource_requirements: or(get("resource_requirements"), None).cloned().unwrap_or(json!({})),
    };
    let id = host.create_job(&job);
    host.submit(&id);
    ok(json!({ "id": id }))
}

/// `GET /api/jobs/recovery`.
pub fn recovery(host: &mut dyn JobRoutesHost) -> Reply {
    ok(json!({"ok": true, "recovery": host.recovery_snapshot()}))
}

/// `GET /api/jobs/pipelines`.
pub fn pipelines(host: &mut dyn JobRoutesHost) -> Reply {
    ok(json!({"ok": true, "pipelines": host.pipeline_snapshot()}))
}

/// `POST /api/jobs/{id}/retry`. An interrupted job is recovered instead; one that cannot be answers 500, as in Python (its `ValueError`
/// is not caught there).
pub fn retry(host: &mut dyn JobRoutesHost, job_id: &str) -> Reply {
    let Some(job) = host.get_job(job_id) else { return error(404, "Job not found") };
    if !matches!(status_of(&job), Some("FAILED" | "CANCELLED" | "INTERRUPTED")) {
        return error(409, "Job is not retryable from its current state");
    }
    if let Some(t @ ("ASSET_PREFETCH" | "PREVIEW_PREFETCH")) = type_of(&job) {
        host.clear_maintenance_suppression(t, "Operator explicitly retried maintenance");
    }
    if status_of(&job) == Some("INTERRUPTED") {
        return match host.recover_job(job_id) {
            Ok(v) => ok(v),
            Err(_) => server_error(),
        };
    }
    let mut fields = Map::new();
    fields.insert("status".into(), json!("QUEUED"));
    fields.insert("error".into(), json!(""));
    fields.insert("current_operation".into(), json!("Retry queued"));
    host.update_job(job_id, fields);
    host.submit(job_id);
    host.record_recovery(job_id, "RETRY_QUEUED", "QUEUED", "Retry", json!({"source": "api"}));
    ok(json!({"ok": true, "status": "QUEUED"}))
}

fn pausable(host: &mut dyn JobRoutesHost, job_id: &str) -> Result<Map<String, Value>, Reply> {
    let Some(job) = host.get_job(job_id) else { return Err(error(404, "Job not found")) };
    if !type_of(&job).is_some_and(|t| PAUSABLE.contains(&t)) {
        return Err(error(409, "This job type does not support pause/resume controls"));
    }
    Ok(job)
}

fn status_reply(answer: Result<Value, String>) -> Reply {
    match answer {
        Ok(status) => ok(json!({"ok": true, "status": status})),
        Err(reason) => error(409, &reason),
    }
}

/// `POST /api/jobs/{id}/pause`.
pub fn pause(host: &mut dyn JobRoutesHost, job_id: &str) -> Reply {
    let job = match pausable(host, job_id) {
        Ok(job) => job,
        Err(reply) => return reply,
    };
    if matches!(status_of(&job), Some("INTERRUPTED" | "RECOVERING")) {
        return error(409, "Interrupted/recovering jobs cannot be paused. Use Recover & Resume or Stop.");
    }
    status_reply(host.pause_job(job_id))
}

/// `POST /api/jobs/{id}/resume`.
pub fn resume(host: &mut dyn JobRoutesHost, job_id: &str) -> Reply {
    if let Err(reply) = pausable(host, job_id) {
        return reply;
    }
    status_reply(host.resume_job(job_id))
}

/// `POST /api/jobs/{id}/recover`.
pub fn recover(host: &mut dyn JobRoutesHost, job_id: &str) -> Reply {
    match host.recover_job(job_id) {
        Ok(v) => ok(v),
        Err(reason) => error(409, &reason),
    }
}

/// `POST /api/jobs/{id}/skip-current`: Upload Local Files skips the file it is on.
pub fn skip_current(host: &mut dyn JobRoutesHost, job_id: &str) -> Reply {
    let job = match host.get_job(job_id) {
        Some(job) if type_of(&job) == Some("UPLOAD_LOCAL") => job,
        _ => return error(404, "Upload job not found"),
    };
    host.skip_current(job_id);
    let current = or(job.get("current_item"), None).map(py_str).unwrap_or_default();
    ok(json!({"ok": true, "status": "SKIP_REQUESTED", "current_item": current}))
}

/// `POST /api/jobs/{id}/cancel`. The answer is the row's status after the request (the manager's answer when the row is gone), and
/// the Media Manager runner is stopped when it is running this job.
pub fn cancel(host: &mut dyn JobRoutesHost, job_id: &str) -> Reply {
    let answered = match host.cancel(job_id) {
        Ok(status) => status,
        Err(reason) => return error(if reason == "Job not found" { 404 } else { 409 }, &reason),
    };
    let (runner_job, running) = host.media_manager();
    if runner_job == job_id && running {
        host.stop_media_manager();
    }
    let latest = host.get_job(job_id).unwrap_or_default();
    let status = py_str(or(latest.get("status"), Some(&answered)).unwrap_or(&Value::Null));
    let stopping = status == "CANCEL_REQUESTED";
    ok(json!({"ok": true, "status": status, "stopping": stopping}))
}
