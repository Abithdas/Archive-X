//! The job control routes of `web/routes_jobs.py`: what each one checks, which status it answers and what it asks the job manager to do.
//! Like the rest of Phase 3 this is a library the app does not serve yet: `ax-server` mounts it when the Rust manager runs the jobs, with
//! the manager behind [`JobRoutesHost`]. Sign-in is checked before these run, as `require_auth` is in Python.
//!
//! Recorded from the real routes over stub collaborators by `tools/parity/gen_job_routes_vectors.py` and replayed by
//! `tests/job_routes.rs`, status codes, bodies and the calls made, in order.

use crate::manager_policy::{merge_metadata_detail, py_int, py_json_dumps, py_str, truthy};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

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

/// What the resource control routes (`/api/operations/resources`) need from the resource controller, the governor, the database and
/// the Media Manager runner. The server keeps Python's two-second cache in front of [`resources_status`] and clears it after a
/// successful [`resources_update`].
pub trait ResourceRoutesHost {
    /// Whether the resource controller is running at all.
    fn has_resources(&mut self) -> bool;
    fn resource_snapshot(&mut self) -> Value;
    fn resource_status(&mut self) -> Value;
    /// `resources.configure(...)`; `Err` is its `ValueError` or `TypeError`.
    fn configure(&mut self, change: &ResourceChange) -> Result<(), String>;
    fn pause_background(&mut self, reason: &Value);
    fn resume_background(&mut self);
    fn resource_lease_snapshot(&mut self) -> Value;
    /// `None` when the job manager has no lane capacities to show.
    fn execution_lane_capacities(&mut self) -> Option<Value>;
    fn governor_status(&mut self) -> Value;
    fn child_processes(&mut self) -> Value;
    /// `None` when the runner cannot be read.
    fn media_manager_state(&mut self) -> Option<MediaManagerState>;
    fn set_setting(&mut self, key: &str, value: Value);
    fn log(&mut self, message: &str);
}

/// The arguments of `resources.configure`, as Python passes them: absent fields are `Null`.
#[derive(Debug, Clone, PartialEq)]
pub struct ResourceChange {
    /// Lower-cased and trimmed, and one of [`RESOURCE_MODES`].
    pub mode: Option<String>,
    /// The known limits, each made a whole number.
    pub limits: Option<Map<String, Value>>,
    pub playback_gate: Value,
    pub expires_seconds: Value,
    /// `data.get("label") or ""`: not made text.
    pub label: Value,
}

/// The runner's fields the Operations page shows, and the monotonic clock to age its heartbeat by.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaManagerState {
    pub running: bool,
    pub job_id: Value,
    pub mode: Value,
    pub operation: Value,
    pub live: Value,
    pub last_heartbeat: f64,
    pub now: f64,
}

pub const RESOURCE_MODES: [&str; 5] = ["automatic", "playback", "balanced", "background", "manual"];
const LIMIT_KEYS: [&str; 5] = ["conversion", "thumbnail", "preview", "metadata", "upload"];

fn or_empty(v: &Value) -> Value {
    if truthy(v) {
        v.clone()
    } else {
        json!("")
    }
}

fn media_manager_brief(state: Option<MediaManagerState>) -> Value {
    let Some(s) = state else { return json!({"running": false}) };
    let age = (s.now - s.last_heartbeat).max(0.0);
    json!({
        "running": s.running, "job_id": or_empty(&s.job_id), "mode": or_empty(&s.mode),
        "operation": py_str(&or_empty(&s.operation)), "live": py_str(&or_empty(&s.live)), "heartbeat_age": py_round(age, 1),
    })
}

/// `GET /api/operations/resources`.
pub fn resources_status(host: &mut dyn ResourceRoutesHost) -> Reply {
    let resources = if host.has_resources() { host.resource_snapshot() } else { json!({}) };
    let leases = host.resource_lease_snapshot();
    let lanes = host.execution_lane_capacities().unwrap_or_else(|| json!({}));
    let governor = host.governor_status();
    let processes = host.child_processes();
    let brief = media_manager_brief(host.media_manager_state());
    ok(json!({
        "ok": true, "resources": resources, "resource_leases": leases, "execution_lanes": lanes, "governor": governor,
        "processes": processes, "media_manager": brief,
    }))
}

fn resource_change(data: &Map<String, Value>) -> Result<ResourceChange, String> {
    let field = |k: &str| data.get(k).cloned().unwrap_or(Value::Null);
    let mode = match data.get("mode") {
        None | Some(Value::Null) => None,
        Some(m) => {
            let m = py_str(m).to_lowercase().trim().to_string();
            if !RESOURCE_MODES.contains(&m.as_str()) {
                return Err("Invalid resource control mode".into());
            }
            Some(m)
        }
    };
    let limits = match data.get("limits") {
        None | Some(Value::Null) => None,
        Some(Value::Object(given)) => {
            let mut clean = Map::new();
            for (k, v) in given.iter().filter(|(k, _)| LIMIT_KEYS.contains(&k.as_str())) {
                clean.insert(k.clone(), json!(py_int(v).map_err(|e| e.0)?));
            }
            Some(clean)
        }
        Some(_) => return Err("limits must be an object".into()),
    };
    Ok(ResourceChange { mode, limits, playback_gate: field("playback_gate"), expires_seconds: field("expires_seconds"), label: or_empty(&field("label")) })
}

/// Keeps the controls for the next start, in Python's order. `control[key]` on a missing key is a KeyError, which the route does not catch.
fn persist(host: &mut dyn ResourceRoutesHost, control: &Value) -> Result<(), Reply> {
    let key = |k: &str| control.get(k).cloned().ok_or_else(server_error);
    let mode = if control.get("override_seconds_remaining").is_some_and(truthy) { json!("automatic") } else { key("mode")? };
    host.set_setting("ax_resource_control_mode", mode);
    host.set_setting("ax_resource_manual_limits", key("manual_limits")?);
    host.set_setting("ax_resource_playback_gate", key("playback_gate")?);
    host.log(&format!("Resource control changed: {}", py_str(&key("mode_label")?)));
    Ok(())
}

/// `POST /api/operations/resources`: applies a change, then keeps the mode, the manual limits and the playback gate for the next start.
/// A temporary override is kept as `automatic`, so a restart never brings back a mode that was meant to run out.
pub fn resources_update(host: &mut dyn ResourceRoutesHost, body: &Value) -> Reply {
    if !host.has_resources() {
        return error(503, "Resource controller is unavailable");
    }
    let Some(data) = body.as_object() else { return error(400, "Invalid resource control payload") };
    let change = match resource_change(data) {
        Ok(change) => change,
        Err(reason) => return error(400, &reason),
    };
    if let Err(reason) = host.configure(&change) {
        return error(400, &reason);
    }
    match data.get("background_paused") {
        None | Some(Value::Null) => {}
        Some(paused) if truthy(paused) => {
            let reason = if truthy(&change.label) { change.label.clone() } else { json!("Paused by operator") };
            host.pause_background(&reason);
        }
        Some(_) => host.resume_background(),
    }
    let control = host.resource_status();
    if let Err(reply) = persist(host, &control) {
        return reply;
    }
    let resources = host.resource_snapshot();
    let leases = host.resource_lease_snapshot();
    let governor = host.governor_status();
    ok(json!({"ok": true, "resources": resources, "resource_leases": leases, "governor": governor}))
}

/// What the scan starters (`/api/suggestions/scan`, `/api/metadata/sync`) need besides the job controls'.
pub trait ScanRoutesHost: JobRoutesHost {
    /// `db.active_jobs(job_type)`: the job rows still to do or in progress, oldest first; every type for `""`.
    fn active_jobs(&mut self, job_type: &str) -> Vec<Map<String, Value>>;
    /// `db.create_job(job_type, source, destination, destructive, detail=detail)`; returns the new id.
    fn create_detail_job(&mut self, job_type: &str, source: &str, destination: &str, destructive: bool, detail: &str) -> String;
    /// Which of these channel ids are in `channels.telegram_id`.
    fn channels_present(&mut self, ids: &[String]) -> Vec<String>;
    /// Which of these ids are in `performers`.
    fn performers_present(&mut self, ids: &[i64]) -> Vec<i64>;
    /// Which of these ids are in `studios`.
    fn studios_present(&mut self, ids: &[i64]) -> Vec<i64>;
    /// Every performer id, in order.
    fn all_performer_ids(&mut self) -> Vec<i64>;
    /// Every studio id, in order.
    fn all_studio_ids(&mut self) -> Vec<i64>;
}

/// `str(value or "").strip()`.
fn clean_text(v: &Value) -> String {
    py_str(&or_empty(v)).trim().to_string()
}

/// `data.get(key)`, then `[data.get(fallback)]` when it is null, then a list of it when it is not one.
fn listed(data: &Map<String, Value>, key: &str, fallback: impl FnOnce() -> Value) -> Vec<Value> {
    match data.get(key) {
        None | Some(Value::Null) => vec![fallback()],
        Some(Value::Array(items)) => items.clone(),
        Some(other) => vec![other.clone()],
    }
}

/// The distinct non-blank texts of a list, in order.
fn distinct_texts(values: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in values.iter().map(clean_text) {
        if !t.is_empty() && !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

/// `max(25, min(5000, int(data.get("limit", 50))))`, or 50 when it is not a number; 0 when `unbounded`.
fn scan_limit(data: &Map<String, Value>) -> (i64, bool) {
    let limit = py_int(data.get("limit").unwrap_or(&json!(50))).map_or(50, |n| n.clamp(25, 5000));
    let unbounded = data.get("unbounded").is_some_and(truthy);
    (if unbounded { 0 } else { limit }, unbounded)
}

/// The performer or site ids asked for: whether `all` was among them, and the distinct positive whole numbers.
fn scan_ids(data: &Map<String, Value>, key: &str, singular: &str) -> (bool, Vec<i64>) {
    let mut all = false;
    let mut out = Vec::new();
    for value in listed(data, key, || data.get(singular).cloned().unwrap_or(Value::Null)) {
        if clean_text(&value).to_lowercase() == "all" {
            all = true;
            continue;
        }
        if let Ok(n) = py_int(&value) {
            if n > 0 && !out.contains(&n) {
                out.push(n);
            }
        }
    }
    (all, out)
}

fn scan_scopes(data: &Map<String, Value>) -> Vec<&'static str> {
    let mut scopes = Vec::new();
    if let Some(Value::Array(raw)) = data.get("scopes") {
        for value in raw {
            let mode = clean_text(value).to_lowercase();
            if let Some(scope) = ["channel", "performer", "site"].into_iter().find(|s| *s == mode) {
                if !scopes.contains(&scope) {
                    scopes.push(scope);
                }
            }
        }
    }
    if scopes.is_empty() {
        // the single-operation payload of v18.44.34
        let legacy = py_str(or(data.get("mode"), Some(&json!("channel"))).unwrap_or(&Value::Null)).trim().to_lowercase();
        scopes.push(match legacy.as_str() {
            "performer" | "performer_recheck" => "performer",
            "site" | "site_recheck" => "site",
            _ => "channel",
        });
    }
    scopes
}

/// `ids or None`.
fn or_null(ids: Value) -> Value {
    if truthy(&ids) {
        ids
    } else {
        Value::Null
    }
}

/// `POST /api/suggestions/scan`: one job for any mix of channel suggestions, performer rechecks and site rechecks, each checked to exist.
pub fn suggestion_scan(host: &mut dyn ScanRoutesHost, body: &Value) -> Reply {
    let Some(data) = body.as_object() else { return server_error() };
    let scopes = scan_scopes(data);
    let (limit, unbounded) = scan_limit(data);
    let force_recheck = data.get("force_recheck").is_some_and(truthy);
    let channel_ids = distinct_texts(&listed(data, "channel_ids", || or(data.get("channel_id"), data.get("source_channel")).cloned().unwrap_or(Value::Null)));
    let (all_performers, mut performer_ids) = scan_ids(data, "performer_ids", "performer_id");
    let (all_sites, mut site_ids) = scan_ids(data, "site_ids", "site_id");
    if all_performers {
        performer_ids = host.all_performer_ids();
    }
    if all_sites {
        site_ids = host.all_studio_ids();
    }
    if scopes.contains(&"channel") {
        if channel_ids.is_empty() {
            return error(400, "Select at least one source channel");
        }
        let present = host.channels_present(&channel_ids);
        if channel_ids.iter().any(|c| !present.contains(c)) {
            return error(404, "One or more selected channels are not available");
        }
    }
    if scopes.contains(&"performer") {
        if performer_ids.is_empty() {
            return error(400, "Select at least one performer");
        }
        let present = host.performers_present(&performer_ids);
        if performer_ids.iter().any(|p| !present.contains(p)) {
            return error(404, "One or more selected performers were not found");
        }
    }
    if scopes.contains(&"site") {
        if site_ids.is_empty() {
            return error(400, "Select at least one site");
        }
        let present = host.studios_present(&site_ids);
        if site_ids.iter().any(|s| !present.contains(s)) {
            return error(404, "One or more selected sites were not found");
        }
    }
    let detail = py_json_dumps(&json!({
        "mode": "unified", "scopes": scopes, "channel_ids": channel_ids, "performer_ids": performer_ids, "site_ids": site_ids,
        "limit": limit, "unbounded": unbounded, "force_recheck": force_recheck,
    }));
    let source = if channel_ids.len() == 1 { channel_ids[0].as_str() } else { "" };
    if host.is_active("SUGGESTION_SCAN") {
        let active = host.active_jobs("SUGGESTION_SCAN");
        let id = active.first().map_or(Value::Null, |j| field(j, "id").clone());
        return ok(json!({"ok": true, "already_running": true, "id": id}));
    }
    let id = host.create_detail_job("SUGGESTION_SCAN", source, "", false, &detail);
    host.submit(&id);
    ok(json!({
        "ok": true, "id": id, "scopes": scopes, "limit": limit, "channel_ids": or_null(json!(channel_ids)),
        "performer_ids": or_null(json!(performer_ids)), "site_ids": or_null(json!(site_ids)),
    }))
}

/// `POST /api/metadata/sync`: a sync of the channels asked for. Channels asked for while a sync waits join it; while one runs, one
/// more waits behind it.
pub fn metadata_sync(host: &mut dyn ScanRoutesHost, body: &Value) -> Reply {
    let Some(data) = body.as_object() else { return server_error() };
    let mut sources = match data.get("source_channels") {
        Some(Value::Array(raw)) => distinct_texts(raw),
        _ => Vec::new(),
    };
    if sources.is_empty() {
        let source = clean_text(or(data.get("source_channel"), data.get("channel_id")).unwrap_or(&Value::Null));
        if !source.is_empty() {
            sources.push(source);
        }
    }
    let (limit, unbounded) = scan_limit(data);
    let force = data.get("force").is_some_and(truthy);
    if sources.is_empty() {
        return error(400, "Select at least one source channel");
    }
    let detail = py_json_dumps(&json!({"limit": limit, "unbounded": unbounded, "force": force, "source_channels": sources}));
    let active = host.active_jobs("METADATA_SYNC");
    if let Some(queued) = active.iter().find(|j| status_of(j) == Some("QUEUED")) {
        let mut asked = Map::new();
        asked.insert("detail".into(), json!(detail));
        let Ok(merged) = merge_metadata_detail(queued, &[asked]) else { return server_error() };
        let id = field(queued, "id").clone();
        let channels = serde_json::from_str::<Value>(&merged).map_or(Value::Null, |m| m["source_channels"].clone());
        host.update_job(&py_str(&id), Map::from_iter([("detail".to_string(), json!(merged))]));
        return ok(json!({"ok": true, "id": id, "merged": true, "source_channels": channels}));
    }
    let running = !host.active_jobs("METADATA_SYNC").is_empty();
    let id = host.create_detail_job("METADATA_SYNC", "", "", false, &detail);
    host.submit(&id);
    ok(json!({"ok": true, "id": id, "queued_behind_running": running, "limit": limit, "force": force, "source_channels": sources}))
}

/// The Media Manager's workflows, `media_manager/runner.py` `MODES`: the id, the name and what it does.
pub const MEDIA_MANAGER_MODES: [(&str, &str, &str); 9] = [
    (
        "TRANSFER",
        "Transfer job",
        "choose VIDEO/FILE source and destination, orientation, source-channel count, then process one queued item at a time",
    ),
    ("DUPLICATE", "Duplicate job", "scan a channel for duplicate pairs/items and move the older copy to trash after verification"),
    ("CLEANUP", "Channel cleanup", "repair videos missing a companion thumbnail or metadata caption by creating a fresh VIDEO + thumbnail pair"),
    ("AUTO", "Smart Auto — all Telegram workflows", "legacy combined router, repair, and duplicate workflow"),
    ("1", "Content mover", "VIDEO/FILE source to VIDEO/FILE destination"),
    ("2", "Vertical / mobile mover", "portrait videos only"),
    ("3", "Channel organizer", "repair missing thumbnails, move orphan images to trash"),
    ("4", "Duplicate finder", "move older duplicates to trash"),
    ("5", "Smart router", "streamable / vertical / missing-thumbnail / file routing"),
];

/// What the Media Manager routes (`/api/media-manager`) need from its runner and Telegram, besides the scan starters'.
pub trait MediaManagerHost: ScanRoutesHost {
    /// The runner's `snapshot(since)`: its state and the lines after `since`.
    fn media_manager_snapshot(&mut self, since: i64) -> Value;
    /// `core/media_deps.preflight()`: which media tools are there.
    fn media_preflight(&mut self) -> Value;
    fn telegram_connected(&mut self) -> bool;
    /// The runner's `answer(text)`: false when it is not waiting for one.
    fn answer_media_manager(&mut self, text: &str) -> bool;
}

/// `int(since or 0)`, or 0 when it is not a whole number. An empty text fails to parse, so it is 0 too.
fn since_line(since: Option<&str>) -> i64 {
    since.map_or(0, |text| py_int(&json!(text)).unwrap_or(0))
}

fn modes_list() -> Value {
    MEDIA_MANAGER_MODES.iter().map(|(id, name, description)| json!({"id": id, "name": name, "description": description})).collect()
}

/// `GET /api/media-manager?since=`: the runner's state, its lines after `since` (0 when it is not a whole number), and the workflows.
pub fn media_manager_state(host: &mut dyn MediaManagerHost, since: Option<&str>) -> Reply {
    let mut snap = host.media_manager_snapshot(since_line(since));
    let Some(fields) = snap.as_object_mut() else { return server_error() };
    fields.insert("modes".into(), modes_list());
    ok(snap)
}

/// `GET /api/media-manager/preflight`.
pub fn media_manager_preflight(host: &mut dyn MediaManagerHost) -> Reply {
    ok(host.media_preflight())
}

/// `POST /api/media-manager/start`: one Media Manager job at a time, and only while Telegram is connected.
pub fn media_manager_start(host: &mut dyn MediaManagerHost, body: &Value) -> Reply {
    let Some(data) = body.as_object() else { return server_error() };
    let mode = text(or(data.get("mode"), None), "");
    if !MEDIA_MANAGER_MODES.iter().any(|(id, _, _)| *id == mode) {
        return error(400, "Choose a workflow");
    }
    if host.media_manager().1 || host.is_active("MEDIA_MANAGER") {
        return error(409, "Telegram Media Manager is already running");
    }
    if !host.telegram_connected() {
        return error(503, "Telegram is not connected");
    }
    let id = host.create_detail_job("MEDIA_MANAGER", "", "", true, &py_json_dumps(&json!({"mode": mode})));
    host.submit(&id);
    ok(json!({"ok": true, "id": id}))
}

/// `POST /api/media-manager/input`: the operator's answer to the runner's question.
pub fn media_manager_input(host: &mut dyn MediaManagerHost, body: &Value) -> Reply {
    let Some(data) = body.as_object() else { return server_error() };
    if !host.answer_media_manager(&text(or(data.get("text"), None), "")) {
        return error(409, "The Telegram Media Manager is not waiting for an answer");
    }
    ok(json!({"ok": true}))
}

/// `POST /api/media-manager/stop`: cancels the runner's job and every active Media Manager job, then stops the runner. A cancel that
/// fails is not caught, as in Python.
pub fn media_manager_stop(host: &mut dyn MediaManagerHost) -> Reply {
    stop_runner(host, &["MEDIA_MANAGER"])
}

/// Cancels the runner's job and the active jobs of these types, then stops the runner.
fn stop_runner(host: &mut dyn MediaManagerHost, job_types: &[&str]) -> Reply {
    let (job_id, _) = host.media_manager();
    if !job_id.is_empty() && host.cancel(&job_id).is_err() {
        return server_error();
    }
    for job_type in job_types {
        for active in host.active_jobs(job_type) {
            if host.cancel(&py_str(field(&active, "id"))).is_err() {
                return server_error();
            }
        }
    }
    host.stop_media_manager();
    ok(json!({"ok": true}))
}

/// What the Telegram Transfer Manager routes (`/api/telegram-transfer`) need besides the Media Manager's, whose runner they share.
pub trait TransferRoutesHost: MediaManagerHost {
    /// `content_mode.get_mode(db)`: `sfw` or `nsfw`.
    fn content_mode(&mut self) -> String;
    /// `jobs.transfer_active()`: whether a job of the transfer family is still to do or in progress.
    fn transfer_active(&mut self) -> bool;
    /// `Path(text).expanduser()` as text, and whether it is a folder.
    fn photo_folder(&mut self, text: &str) -> (String, bool);
    /// `engines/photo_uploader.scan_photo_folder(folder)`: what the folder holds.
    fn scan_photo_folder(&mut self, folder: &str) -> Value;
}

/// `core/resolution_filter.py` `RESOLUTION_FILTERS`.
pub const RESOLUTION_FILTERS: [&str; 7] = ["ANY", "480P", "720P", "1080P", "1440P", "2160P", "4320P"];

/// `normalize_resolution_filter`: `ANY` when missing, a bare number gets its `P`. Digits of other scripts, which Python's `isdigit`
/// also takes, are not.
fn normalize_resolution_filter(value: Option<&Value>) -> Result<String, &'static str> {
    let mut normalized = text(or(value, None), "ANY").trim().to_uppercase().replace(' ', "");
    // an empty text becomes `P`, refused like the empty text Python keeps
    if normalized.chars().all(|c| c.is_ascii_digit()) {
        normalized.push('P');
    }
    if !RESOLUTION_FILTERS.contains(&normalized.as_str()) {
        return Err("Choose Any resolution or a supported resolution tier");
    }
    Ok(normalized)
}

/// `core/upload_limits.py` `normalize_oversized_file_policy(value, legacy_split_upload=..., default="optimize")`.
fn normalize_oversized_file_policy(value: Option<&Value>, legacy_split_upload: bool) -> Result<String, &'static str> {
    let mut raw = ax_core::text::casefold(text(or(value, None), "").trim());
    if raw.is_empty() {
        raw = if legacy_split_upload { "split" } else { "optimize" }.to_string();
    }
    if !["skip", "optimize", "split"].contains(&raw.as_str()) {
        return Err("Oversized file handling must be one of: skip, optimize, split");
    }
    Ok(raw)
}

/// `core/duration_filter.py` `normalize_max_minutes`: missing, `true` and `false` are no limit.
fn normalize_max_minutes(value: Option<&Value>) -> Result<Option<f64>, String> {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(_)) => Ok(None),
        Some(v) => ax_core::duration_filter::normalize_max_minutes(Some(&py_str(v))),
    }
}

/// `bool(data.get(key, default))`: a key given as null is false.
fn flag(data: &Map<String, Value>, key: &str, default: bool) -> bool {
    data.get(key).map_or(default, truthy)
}

/// `str(data.get(key) or default).strip()`.
fn trimmed(data: &Map<String, Value>, key: &str, default: &str) -> String {
    text(or(data.get(key), None), default).trim().to_string()
}

/// `POST /api/telegram-transfer/start`: an Upload Local Files job from a folder, or a Telegram Transfer job between channels.
pub fn transfer_start(host: &mut dyn TransferRoutesHost, body: &Value) -> Reply {
    let Some(data) = body.as_object() else { return server_error() };
    let source = trimmed(data, "source", "").to_lowercase();
    if source != "local" && source != "telegram" {
        return error(400, "Choose Local Files or Telegram Media");
    }
    let media_type = trimmed(data, "media_type", "VIDEO").to_uppercase();
    if media_type != "VIDEO" && media_type != "PHOTOS" {
        return error(400, "Unsupported local media type");
    }
    if source == "telegram" && media_type != "VIDEO" {
        return error(400, "Photo uploads require a local source folder");
    }
    let resolution_filter = match normalize_resolution_filter(data.get("resolution_filter")) {
        Ok(r) => r,
        Err(reason) => return error(400, reason),
    };
    let max_minutes = match normalize_max_minutes(data.get("max_duration_minutes")) {
        Ok(m) => m,
        Err(reason) => return error(400, &reason),
    };
    if !host.telegram_connected() {
        return error(503, "Telegram is not connected");
    }
    let mut detail = Map::new();
    let mut put = |k: &str, v: Value| {
        detail.insert(k.to_string(), v);
    };
    put("source", json!(source));
    put("workflow", json!("PROCESS"));
    put("preparation", json!("METADATA_ASSETS_FIRST"));
    put("auto_confirm", json!(true));
    put("resolution_filter", json!(resolution_filter));
    put("media_type", json!(media_type));
    if let (Some(minutes), "VIDEO") = (max_minutes, media_type.as_str()) {
        put("max_duration_minutes", json!(minutes));
    }
    let id = if source == "local" {
        match local_upload(host, data, &mut detail) {
            Ok(id) => id,
            Err(reply) => return reply,
        }
    } else {
        match telegram_transfer(host, data, &mut detail) {
            Ok(id) => id,
            Err(reply) => return reply,
        }
    };
    host.submit(&id);
    ok(json!({"ok": true, "id": id, "source": source, "workflow": "PROCESS"}))
}

fn local_upload(host: &mut dyn TransferRoutesHost, data: &Map<String, Value>, detail: &mut Map<String, Value>) -> Result<String, Reply> {
    let folder = trimmed(data, "folder", "");
    let destination = trimmed(data, "destination_channel", "");
    if folder.is_empty() {
        return Err(error(400, "Enter a local source folder"));
    }
    if destination.is_empty() {
        return Err(error(400, "Choose a destination channel"));
    }
    host.validate_local_upload_folder(&folder).map_err(|reason| error(409, &reason))?;
    let policy = normalize_oversized_file_policy(data.get("oversized_file_policy"), flag(data, "split_upload", false)).map_err(|reason| error(400, reason))?;
    // not trimmed, as in Python
    let orientation = text(or(data.get("orientation"), None), "BOTH").to_uppercase();
    if !["HORIZONTAL", "VERTICAL", "BOTH"].contains(&orientation.as_str()) {
        return Err(error(400, "Invalid video orientation"));
    }
    for (k, v) in [
        ("orientation", json!(orientation)),
        ("folder", json!(folder)),
        ("destination_channel", json!(destination)),
        ("include_subfolders", json!(flag(data, "include_subfolders", false))),
        ("delete_local_after_delivery", json!(flag(data, "delete_local_after_delivery", true))),
        ("oversized_file_policy", json!(policy)),
        ("split_upload", json!(policy == "split")),
        ("source_mode", json!("LOCAL")),
        ("destination_mode", json!("TELEGRAM")),
    ] {
        detail.insert(k.to_string(), v);
    }
    Ok(host.create_detail_job("UPLOAD_LOCAL", "", &destination, false, &py_json_dumps(&Value::Object(detail.clone()))))
}

/// `data.get(key)` when it is an object, `{}` otherwise.
fn object_or_empty(data: &Map<String, Value>, key: &str) -> Map<String, Value> {
    data.get(key).and_then(Value::as_object).cloned().unwrap_or_default()
}

fn telegram_transfer(host: &mut dyn TransferRoutesHost, data: &Map<String, Value>, detail: &mut Map<String, Value>) -> Result<String, Reply> {
    let sources = match data.get("source_channels") {
        Some(Value::Array(raw)) => distinct_texts(raw),
        _ => Vec::new(),
    };
    let destination = trimmed(data, "destination_channel", "");
    if sources.is_empty() {
        return Err(error(400, "Select at least one source channel"));
    }
    if destination.is_empty() {
        return Err(error(400, "Choose a destination channel"));
    }
    if sources.contains(&destination) {
        return Err(error(400, "Destination cannot be a source channel"));
    }
    let upper = |key: &str, default: &str| text(or(data.get(key), None), default).to_uppercase();
    let (source_mode, destination_mode, orientation) = (upper("source_mode", "VIDEO"), upper("destination_mode", "VIDEO"), upper("orientation", "BOTH"));
    let formats = ["VIDEO", "FILE"];
    if !formats.contains(&source_mode.as_str()) || !formats.contains(&destination_mode.as_str()) {
        return Err(error(400, "Invalid media format"));
    }
    if !["HORIZONTAL", "VERTICAL", "BOTH"].contains(&orientation.as_str()) {
        return Err(error(400, "Invalid video orientation"));
    }
    let dup = object_or_empty(data, "duplicate_check");
    let cleanup = object_or_empty(data, "cleanup");
    let cleanup_enabled = flag(&cleanup, "enabled", false);
    let trash = trimmed(&cleanup, "trash_channel", "");
    if cleanup_enabled && trash.is_empty() {
        return Err(error(400, "Choose a trash channel when cleanup is enabled"));
    }
    let snapshot_policy = trimmed(data, "snapshot_policy", "existing").to_lowercase();
    if snapshot_policy != "existing" && snapshot_policy != "generate" {
        return Err(error(400, "Invalid snapshot policy"));
    }
    let requested = trimmed(data, "mode", "").to_uppercase();
    let mode = if MEDIA_MANAGER_MODES.iter().any(|(id, _, _)| *id == requested) { requested } else { "TRANSFER".to_string() };
    let prepare = data.get("prepare_metadata").is_some_and(truthy);
    for (k, v) in [
        ("mode", json!(mode)),
        ("source_channels", json!(sources)),
        ("destination_channel", json!(destination)),
        ("source_mode", json!(source_mode)),
        ("destination_mode", json!(destination_mode)),
        ("orientation", json!(orientation)),
        (
            "duplicate_check",
            json!({"source": flag(&dup, "source", true), "destination": flag(&dup, "destination", true), "database": flag(&dup, "database", true)}),
        ),
        ("cleanup", json!({"enabled": cleanup_enabled, "trash_channel": trash})),
        ("snapshot_policy", json!(snapshot_policy)),
        ("prepare_metadata", json!(prepare)),
        ("delete_source", json!(flag(data, "delete_source", true))),
        ("source_count", json!(sources.len())),
        ("processing_policy", json!(if prepare { "INVENTORY_THEN_METADATA_ASSETS_THEN_TRANSFER" } else { "INVENTORY_THEN_TRANSFER" })),
    ] {
        detail.insert(k.to_string(), v);
    }
    Ok(host.create_detail_job("TELEGRAM_TRANSFER", &sources.join(","), &destination, true, &py_json_dumps(&Value::Object(detail.clone()))))
}

/// `GET /api/telegram-transfer?since=`: the runner's console. In SFW mode its lines are left out, since they print file and channel
/// names, adult ones included.
pub fn transfer_state(host: &mut dyn TransferRoutesHost, since: Option<&str>) -> Reply {
    let mut snap = host.media_manager_snapshot(since_line(since));
    let sfw = host.content_mode() == "sfw";
    let active = host.transfer_active();
    let Some(fields) = snap.as_object_mut() else { return server_error() };
    if sfw {
        fields.insert("lines".into(), json!([]));
    }
    fields.insert("transfer_job_active".into(), json!(active));
    fields.insert("modes".into(), modes_list());
    ok(snap)
}

/// `POST /api/telegram-transfer/input`.
pub fn transfer_input(host: &mut dyn TransferRoutesHost, body: &Value) -> Reply {
    let Some(data) = body.as_object() else { return server_error() };
    if !host.answer_media_manager(&text(or(data.get("text"), None), "")) {
        return error(409, "The Telegram Transfer Manager is not waiting for an answer");
    }
    ok(json!({"ok": true}))
}

/// `POST /api/telegram-transfer/stop`: also cancels the active transfer and Media Manager rows, so Stop holds even when the runner
/// has already ended and its row has not caught up.
pub fn transfer_stop(host: &mut dyn TransferRoutesHost) -> Reply {
    stop_runner(host, &["TELEGRAM_TRANSFER", "MEDIA_MANAGER"])
}

/// `POST /api/telegram-transfer/scan-photos`: what a photo folder holds, before an upload of it is started.
pub fn transfer_scan_photos(host: &mut dyn TransferRoutesHost, body: &Value) -> Reply {
    let Some(data) = body.as_object() else { return server_error() };
    let given = trimmed(data, "folder", "");
    if given.is_empty() {
        return error(400, "Enter a local photo source folder");
    }
    let (folder, is_dir) = host.photo_folder(&given);
    if !is_dir {
        return error(400, &format!("Photo source folder does not exist: {folder}"));
    }
    if let Err(reason) = host.validate_local_upload_folder(&folder) {
        return error(409, &reason);
    }
    ok(host.scan_photo_folder(&folder))
}

/// What the transfer lanes (`GET /api/telegram-transfer/lanes`) need besides the transfer and resource routes'.
pub trait LanesHost: TransferRoutesHost + ResourceRoutesHost {
    /// `COALESCE(content_rating, 'nsfw')` of the channels among these ids (`main.channels`, not the mode's filtered view).
    fn channel_ratings(&mut self, ids: &[String]) -> HashMap<String, String>;
    /// `db.get_job_transfer_telemetry(ids)`: job id → its telemetry row.
    fn job_transfer_telemetry(&mut self, ids: &[String]) -> Map<String, Value>;
    /// `telegram_id` and `title` of every channel.
    fn channel_titles(&mut self) -> Vec<(Value, Value)>;
    /// `web/transfer_lanes.transfer_lane_metrics(job, telemetry)`.
    fn transfer_lane_metrics(&mut self, job: &Map<String, Value>, telemetry: &Value) -> Value;
    /// `engines/local_scanner.lane_rows(db)`: the folders on this PC being looked through or prepared; `None` when it fails.
    fn local_lane_rows(&mut self) -> Option<Vec<Map<String, Value>>>;
    /// `governor.snapshot()`; `None` when it fails.
    fn governor_snapshot(&mut self) -> Option<Value>;
}

/// The job types the transfer lanes show.
pub const LANE_TYPES: [&str; 6] = ["TELEGRAM_TRANSFER", "UPLOAD_LOCAL", "MEDIA_MANAGER", "METADATA_CHANNEL_PIPELINE", "METADATA_ASSETS", "CONTENT_AUTOMATION"];

/// `engines/local_scanner.py` `LOCAL_BASE`: local folders get channel ids below every Telegram one.
pub const LOCAL_BASE: i64 = -9_000_000_000_000;

/// Python's `round(x, digits)`: to the nearest, ties to even on the exact value. Rust's fixed-precision formatting rounds the same way.
fn py_round(x: f64, digits: usize) -> f64 {
    format!("{x:.digits$}").parse().unwrap_or(x)
}

/// Python's `float(value)`; `None` for what it raises on.
pub(crate) fn py_float(v: &Value) -> Option<f64> {
    match v {
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// `metadata_channel_pipeline._int`: `int(value)`, else `int(float(value))`, else 0.
fn loose_int(v: &Value) -> i64 {
    py_int(v).ok().or_else(|| py_float(v).filter(|f| f.is_finite()).map(|f| f.trunc() as i64)).unwrap_or(0)
}

/// `metadata_channel_pipeline.stage_view`: a channel scan counted in stages shows one bar by stages.
pub(crate) fn stage_view(job_type: &str, detail: &Map<String, Value>) -> Result<Option<(i64, i64, f64)>, Reply> {
    let Some(Value::Object(snap)) = detail.get("progress").filter(|_| job_type == "METADATA_CHANNEL_PIPELINE") else { return Ok(None) };
    let total = loose_int(snap.get("stages_total").unwrap_or(&Value::Null));
    if total <= 0 {
        return Ok(None);
    }
    let progress = match snap.get("stage_progress").filter(|v| truthy(v)) {
        None => 0.0,
        Some(v) => py_float(v).ok_or_else(server_error)?,
    };
    Ok(Some((loose_int(snap.get("stages_done").unwrap_or(&Value::Null)), total, progress)))
}

/// `str(value or "")`.
fn text_of(v: Option<&Value>) -> String {
    text(or(v, None), "")
}

fn lane_row(host: &mut dyn LanesHost, job: &Map<String, Value>, names: &HashMap<String, String>, telemetry: &Map<String, Value>) -> Result<Value, Reply> {
    let job_type = text_of(job.get("job_type"));
    // `json.loads(detail or "{}")`, kept only when it is an object
    let detail = match job.get("detail") {
        Some(Value::String(s)) if !s.is_empty() => serde_json::from_str::<Value>(s).ok().and_then(|d| d.as_object().cloned()).unwrap_or_default(),
        _ => Map::new(),
    };
    let count = |k: &str| py_int(or(job.get(k), None).unwrap_or(&json!(0)));
    let (mut completed, mut total) = match (count("completed"), count("total")) {
        (Ok(c), Ok(t)) => (c, t),
        _ => (0, 0),
    };
    let mut progress = match job.get("progress").filter(|v| truthy(v)) {
        Some(v) => py_float(v).ok_or_else(server_error)?,
        None if total != 0 => 100.0 * completed as f64 / total as f64,
        None => 0.0,
    };
    if !(0.0..=100.0).contains(&progress) {
        // not `clamp`, which keeps a NaN: Python's `max(0.0, min(100.0, nan))` is 100
        #[allow(clippy::manual_clamp)]
        {
            progress = progress.min(100.0).max(0.0);
        }
    }
    let mut stage = Value::Null;
    if let Some((done, stages, stage_progress)) = stage_view(&job_type, &detail)? {
        stage = json!({"completed": completed, "total": total});
        (completed, total, progress) = (done, stages, stage_progress);
    }
    let channel = |k: &str| {
        let id = text_of(job.get(k));
        names.get(&id).cloned().unwrap_or(id)
    };
    let id = text_of(job.get("id"));
    let row_telemetry = telemetry.get(&id).cloned().unwrap_or_else(|| json!({}));
    let mut row = json!({
        "id": id, "type": job_type, "status": text_of(job.get("status")),
        "operation": text(or(job.get("current_operation"), or(detail.get("stage"), None)), "Queued"),
        "current_item": text_of(or(job.get("current_item"), detail.get("current_item"))),
        "completed": completed, "total": total, "progress": py_round(progress, 1), "stage": stage,
        "source": text_of(detail.get("source")), "workflow": text_of(detail.get("workflow")),
        "source_channel": channel("source_channel"), "destination_channel": channel("destination_channel"),
    });
    row["metrics"] = host.transfer_lane_metrics(job, &row_telemetry);
    Ok(row)
}

/// `GET /api/telegram-transfer/lanes`: the transfer and scan lanes of the open content mode, the folders being looked through, and how
/// many tasks the other mode has (only counted, never shown).
pub fn transfer_lanes(host: &mut dyn LanesHost) -> Reply {
    let mut other_mode: Vec<Map<String, Value>> = Vec::new();
    let lane_jobs: Vec<Map<String, Value>> = host.active_jobs("").into_iter().filter(|j| LANE_TYPES.contains(&text_of(j.get("job_type")).as_str())).collect();
    let (lane_jobs, other) = split_for_mode(host, lane_jobs);
    other_mode.extend(other);
    let telemetry = if lane_jobs.is_empty() {
        Map::new()
    } else {
        let ids: Vec<String> = lane_jobs.iter().map(|j| py_str(field(j, "id"))).collect();
        host.job_transfer_telemetry(&ids)
    };
    let names: HashMap<String, String> = host
        .channel_titles()
        .into_iter()
        .map(|(id, title)| {
            let id = py_str(&id);
            let name = if truthy(&title) { py_str(&title) } else { id.clone() };
            (id, name)
        })
        .collect();
    let mut rows = Vec::new();
    for job in &lane_jobs {
        match lane_row(host, job, &names, &telemetry) {
            Ok(row) => rows.push(row),
            Err(reply) => return reply,
        }
    }
    if let Some(local_rows) = host.local_lane_rows() {
        let folder_jobs: Vec<Map<String, Value>> = local_rows
            .iter()
            .filter_map(|r| {
                let id = text_of(r.get("id"));
                let n: i64 = id.strip_prefix("local:").filter(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))?.parse().ok()?;
                let row = json!({"id": field(r, "id"), "source_channel": (LOCAL_BASE - n).to_string()});
                row.as_object().cloned()
            })
            .collect();
        let (_, other_folders) = split_for_mode(host, folder_jobs);
        let hidden: Vec<String> = other_folders.iter().map(|j| py_str(field(j, "id"))).collect();
        for r in local_rows {
            if hidden.contains(&py_str(field(&r, "id"))) {
                let summary = json!({"id": field(&r, "id"), "status": field(&r, "status")});
                other_mode.push(summary.as_object().cloned().unwrap_or_default());
            } else {
                rows.push(Value::Object(r));
            }
        }
    }
    let resources = if host.has_resources() { host.resource_snapshot() } else { json!({}) };
    let governor = host.governor_snapshot().unwrap_or_else(|| json!({}));
    ok(json!({"ok": true, "jobs": rows, "resources": resources, "governor": governor, "other_mode_jobs": crate::job_mode::other_summary(&other_mode)}))
}

fn split_for_mode(host: &mut dyn LanesHost, jobs: crate::job_mode::Jobs) -> (crate::job_mode::Jobs, crate::job_mode::Jobs) {
    let mode = host.content_mode();
    let modes = crate::job_mode::modes_of(&jobs, |ids| host.channel_ratings(ids));
    crate::job_mode::split_by_mode(jobs, &modes, &mode)
}

/// What the Metadata & Assets preflight needs.
pub trait MetadataPreflightHost {
    /// `metadata_channel_pipeline.dependency_plan(db, channels, stages)`: what the chosen stages need that is not saved yet.
    fn dependency_plan(&mut self, channels: &[String], stages: &[String]) -> Value;
}

/// The stage names the preflight takes, and the stage each one means.
const STAGE_ALIASES: [(&str, &str); 9] = [
    ("inventory", "inventory"),
    ("metadata", "metadata"),
    ("metadata_match", "metadata"),
    ("performers", "performers"),
    ("performer_data", "performers"),
    ("channel_data", "channel_data"),
    ("related_entities", "channel_data"),
    ("snapshots", "snapshots"),
    ("playback_snapshots", "snapshots"),
];

/// `for value in raw or []`: a list's items, a text's characters, an object's keys. `Err` for a number or `true`, which Python cannot
/// go through.
fn py_items(raw: Option<&Value>) -> Result<Vec<Value>, Reply> {
    match raw {
        None => Ok(Vec::new()),
        Some(v) if !truthy(v) => Ok(Vec::new()),
        Some(Value::Array(items)) => Ok(items.clone()),
        Some(Value::String(s)) => Ok(s.chars().map(|c| json!(c.to_string())).collect()),
        Some(Value::Object(o)) => Ok(o.keys().map(|k| json!(k)).collect()),
        Some(_) => Err(server_error()),
    }
}

/// `POST /api/metadata-assets/preflight`: checks the channels and stages chosen, then asks the pipeline what they need first.
pub fn metadata_assets_preflight(host: &mut dyn MetadataPreflightHost, body: &Value) -> Reply {
    let Some(data) = body.as_object() else { return server_error() };
    let fallback = json!([data.get("channel_id").cloned().unwrap_or(Value::Null)]);
    let raw_channels = match data.get("channel_ids") {
        None | Some(Value::Null) => Some(&fallback),
        given => given,
    };
    let channels = match py_items(raw_channels) {
        Ok(items) => distinct_texts(&items),
        Err(reply) => return reply,
    };
    if channels.is_empty() {
        return error(400, "Select at least one channel");
    }
    let mut stages: Vec<String> = Vec::new();
    let items = match py_items(data.get("stages")) {
        Ok(items) => items,
        Err(reply) => return reply,
    };
    for value in items {
        let name = clean_text(&value).to_lowercase();
        if let Some((_, canonical)) = STAGE_ALIASES.iter().find(|(alias, _)| *alias == name) {
            if !stages.iter().any(|s| s == canonical) {
                stages.push(canonical.to_string());
            }
        }
    }
    if stages.is_empty() {
        return error(400, "Select at least one processing stage");
    }
    ok(host.dependency_plan(&channels, &stages))
}
