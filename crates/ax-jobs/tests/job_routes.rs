//! Replays `job_routes_cases.json` (recorded from Python's real routes by `tools/parity/gen_job_routes_vectors.py`) on
//! `ax_jobs::job_routes`: the same status, the same body and the same calls to the manager, in order.

use ax_jobs::job_routes::{
    self, JobRoutesHost, LanesHost, MediaManagerHost, MediaManagerState, MetadataPreflightHost, NewJob, Reply, ResourceChange, ResourceRoutesHost, ScanRoutesHost,
    TransferRoutesHost,
};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

struct World {
    world: Value,
    calls: Vec<Value>,
}

impl World {
    fn note(&mut self, call: Value) {
        self.calls.push(call);
    }
    fn answer(&self, key: &str) -> Result<Value, String> {
        let spec = &self.world[key];
        match spec.get("raise") {
            Some(reason) => Err(reason.as_str().unwrap().to_string()),
            None => Ok(spec.get("return").cloned().unwrap_or(Value::Null)),
        }
    }
}

impl JobRoutesHost for World {
    fn get_job(&mut self, job_id: &str) -> Option<Map<String, Value>> {
        self.world["jobs"].get(job_id).and_then(|j| j.as_object().cloned())
    }
    fn is_active(&mut self, job_type: &str) -> bool {
        self.note(json!(["is_active", job_type]));
        self.world["active"].as_array().unwrap().iter().any(|t| t == job_type)
    }
    fn validate_local_upload_folder(&mut self, folder: &str) -> Result<(), String> {
        self.note(json!(["validate_local_upload_folder", folder]));
        match self.world.get("folder_error").and_then(Value::as_str) {
            Some(reason) if !reason.is_empty() => Err(reason.to_string()),
            _ => Ok(()),
        }
    }
    fn create_job(&mut self, job: &NewJob) -> String {
        let kw = json!({
            "deadline_at": job.deadline_at, "depends_on": job.depends_on, "detail": job.detail, "max_retries": job.max_retries,
            "priority": job.priority, "resource_requirements": job.resource_requirements,
        });
        self.note(json!(["create_job", job.job_type, job.source, job.destination, false, kw]));
        "new-job".into()
    }
    fn submit(&mut self, job_id: &str) {
        self.note(json!(["submit", job_id]));
    }
    fn clear_maintenance_suppression(&mut self, job_type: &str, reason: &str) {
        self.note(json!(["clear_maintenance_suppression", job_type, reason]));
    }
    fn recover_job(&mut self, job_id: &str) -> Result<Value, String> {
        self.note(json!(["recover_job", job_id]));
        self.answer("recover")
    }
    fn update_job(&mut self, job_id: &str, fields: Map<String, Value>) {
        self.note(json!(["update_job", job_id, fields]));
    }
    fn record_recovery(&mut self, job_id: &str, event: &str, status: &str, operation: &str, payload: Value) {
        self.note(json!(["recovery.record", job_id, event, {"operation": operation, "payload": payload, "status": status}]));
    }
    fn pause_job(&mut self, job_id: &str) -> Result<Value, String> {
        self.note(json!(["pause_job", job_id]));
        self.answer("pause")
    }
    fn resume_job(&mut self, job_id: &str) -> Result<Value, String> {
        self.note(json!(["resume_job", job_id]));
        self.answer("resume")
    }
    fn skip_current(&mut self, job_id: &str) {
        self.note(json!(["skip_current", job_id]));
    }
    fn cancel(&mut self, job_id: &str) -> Result<Value, String> {
        self.note(json!(["cancel", job_id]));
        let out = self.answer("cancel")?;
        let spec = self.world["cancel"].clone();
        if let Some(sets) = spec.get("sets").filter(|s| s.as_str().is_some_and(|s| !s.is_empty())) {
            self.world["jobs"][job_id]["status"] = sets.clone();
        }
        if spec.get("deletes").and_then(Value::as_bool) == Some(true) {
            self.world["jobs"].as_object_mut().unwrap().remove(job_id);
        }
        Ok(out)
    }
    fn media_manager(&mut self) -> (String, bool) {
        let r = &self.world["runner"];
        (r["job_id"].as_str().unwrap_or("").to_string(), r["running"].as_bool().unwrap_or(false))
    }
    fn stop_media_manager(&mut self) {
        self.note(json!(["runner.stop"]));
    }
    fn recovery_snapshot(&mut self) -> Value {
        self.note(json!(["recovery_snapshot"]));
        self.world["recovery_snapshot"].clone()
    }
    fn pipeline_snapshot(&mut self) -> Value {
        self.note(json!(["pipeline_snapshot"]));
        self.world["pipeline_snapshot"].clone()
    }
}

impl ResourceRoutesHost for World {
    fn has_resources(&mut self) -> bool {
        self.world.get("resources").is_some_and(|r| !r.is_null())
    }
    fn resource_snapshot(&mut self) -> Value {
        self.note(json!(["resources.snapshot"]));
        self.world["resources"]["snapshot"].clone()
    }
    fn resource_status(&mut self) -> Value {
        self.note(json!(["resources.status"]));
        self.world["resources"]["status"].clone()
    }
    fn configure(&mut self, c: &ResourceChange) -> Result<(), String> {
        let kw = json!({"expires_seconds": c.expires_seconds, "label": c.label, "limits": c.limits, "mode": c.mode, "playback_gate": c.playback_gate});
        self.note(json!(["resources.configure", kw]));
        match self.world["resources"].get("configure_error").and_then(Value::as_str) {
            Some(reason) if !reason.is_empty() => Err(reason.to_string()),
            _ => Ok(()),
        }
    }
    fn pause_background(&mut self, reason: &Value) {
        self.note(json!(["resources.pause_background", reason]));
    }
    fn resume_background(&mut self) {
        self.note(json!(["resources.resume_background"]));
    }
    fn resource_lease_snapshot(&mut self) -> Value {
        self.note(json!(["resource_lease_snapshot"]));
        self.world["leases"].clone()
    }
    fn execution_lane_capacities(&mut self) -> Option<Value> {
        let lanes = self.world.get("lanes").filter(|l| !l.is_null())?.clone();
        self.note(json!(["execution_lane_capacities"]));
        Some(lanes)
    }
    fn governor_status(&mut self) -> Value {
        self.note(json!(["governor.status"]));
        self.world["governor"].clone()
    }
    fn child_processes(&mut self) -> Value {
        self.world["processes"].clone()
    }
    fn media_manager_state(&mut self) -> Option<MediaManagerState> {
        let r = self.world.get("runner").cloned().unwrap_or_else(|| json!({}));
        if r.get("broken").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        let or_null = |k: &str| r.get(k).cloned().unwrap_or(Value::Null);
        Some(MediaManagerState {
            // the recorder's runner keeps `bool(running)`
            running: r["running"].as_bool().unwrap_or_else(|| r["running"].as_i64().is_some_and(|n| n != 0)),
            job_id: r.get("job_id").cloned().unwrap_or(json!("")),
            mode: or_null("mode"),
            operation: r.get("operation").cloned().unwrap_or(json!("")),
            live: r.get("live").cloned().unwrap_or(json!("")),
            last_heartbeat: r["heartbeat"].as_f64().unwrap_or(1000.0),
            // the recorder's monotonic clock
            now: 1000.0,
        })
    }
    fn set_setting(&mut self, key: &str, value: Value) {
        self.note(json!(["set_setting", key, value]));
    }
    fn log(&mut self, message: &str) {
        self.note(json!(["log", message, "INFO"]));
    }
}

const LIVE: [&str; 7] = ["QUEUED", "RUNNING", "PAUSING", "PAUSED", "CANCEL_REQUESTED", "INTERRUPTED", "RECOVERING"];

impl World {
    fn catalog_ids(&self, table: &str) -> Vec<i64> {
        self.world["catalog"][table].as_array().unwrap().iter().map(|v| v.as_i64().unwrap()).collect()
    }
}

impl ScanRoutesHost for World {
    fn active_jobs(&mut self, job_type: &str) -> Vec<Map<String, Value>> {
        // an empty type is Python's `active_jobs()`: every type
        let asked = if job_type.is_empty() { Value::Null } else { json!(job_type) };
        self.note(json!(["active_jobs", asked]));
        let mut rows: Vec<Map<String, Value>> = self.world["jobs"]
            .as_object()
            .unwrap()
            .values()
            .filter_map(|r| r.as_object().cloned())
            .filter(|r| LIVE.contains(&r["status"].as_str().unwrap()) && (job_type.is_empty() || r["job_type"] == job_type))
            .collect();
        // the recorder orders by `created_at`, then id
        let key = |r: &Map<String, Value>| (r.get("created_at").and_then(Value::as_str).unwrap_or("").to_string(), r["id"].as_str().unwrap().to_string());
        rows.sort_by_key(key);
        rows
    }
    fn create_detail_job(&mut self, job_type: &str, source: &str, destination: &str, destructive: bool, detail: &str) -> String {
        self.note(json!(["create_job", job_type, source, destination, destructive, {"detail": detail}]));
        "new-job".into()
    }
    fn channels_present(&mut self, ids: &[String]) -> Vec<String> {
        let known = self.world["catalog"]["channels"].as_array().unwrap();
        ids.iter().filter(|c| known.iter().any(|k| k == c.as_str())).cloned().collect()
    }
    fn performers_present(&mut self, ids: &[i64]) -> Vec<i64> {
        let known = self.catalog_ids("performers");
        ids.iter().copied().filter(|i| known.contains(i)).collect()
    }
    fn studios_present(&mut self, ids: &[i64]) -> Vec<i64> {
        let known = self.catalog_ids("studios");
        ids.iter().copied().filter(|i| known.contains(i)).collect()
    }
    fn all_performer_ids(&mut self) -> Vec<i64> {
        let mut ids = self.catalog_ids("performers");
        ids.sort_unstable();
        ids
    }
    fn all_studio_ids(&mut self) -> Vec<i64> {
        let mut ids = self.catalog_ids("studios");
        ids.sort_unstable();
        ids
    }
}

impl MediaManagerHost for World {
    fn media_manager_snapshot(&mut self, since: i64) -> Value {
        self.note(json!(["runner.snapshot", since]));
        let running = self.world["runner"]["running"].as_bool().unwrap_or(false);
        self.world.get("mm_snapshot").filter(|s| !s.is_null()).cloned().unwrap_or_else(|| json!({"running": running, "lines": []}))
    }
    fn media_preflight(&mut self) -> Value {
        self.note(json!(["media_deps.preflight"]));
        json!({"ok": true, "ffmpeg": "7.1", "missing": []})
    }
    fn telegram_connected(&mut self) -> bool {
        self.world.get("connected").and_then(Value::as_bool).unwrap_or(true)
    }
    fn answer_media_manager(&mut self, text: &str) -> bool {
        self.note(json!(["runner.answer", text]));
        self.world.get("answers").and_then(Value::as_bool).unwrap_or(false)
    }
}

impl TransferRoutesHost for World {
    fn content_mode(&mut self) -> String {
        self.world.get("content_mode").and_then(Value::as_str).unwrap_or("nsfw").to_string()
    }
    fn transfer_active(&mut self) -> bool {
        self.note(json!(["transfer_active"]));
        self.world.get("transfer_active").and_then(Value::as_bool).unwrap_or(false)
    }
    fn photo_folder(&mut self, text: &str) -> (String, bool) {
        // the recorder's PurePosixPath: `~` is /home/ax, repeated and trailing slashes go
        let expanded = if text == "~" || text.starts_with("~/") { format!("/home/ax{}", &text[1..]) } else { text.to_string() };
        let mut path = expanded.split('/').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("/");
        if expanded.starts_with('/') {
            path.insert(0, '/');
        }
        self.note(json!(["is_dir", path]));
        let folders = self.world.get("folders").cloned().unwrap_or_else(|| json!(["/media/photos", "/home/ax/photos"]));
        let is_dir = folders.as_array().unwrap().iter().any(|f| f == path.as_str());
        (path, is_dir)
    }
    fn scan_photo_folder(&mut self, folder: &str) -> Value {
        self.note(json!(["scan_photo_folder", folder]));
        json!({"folder": folder, "direct_files": 3, "recursive_files": 5})
    }
}

impl LanesHost for World {
    fn channel_ratings(&mut self, ids: &[String]) -> HashMap<String, String> {
        self.note(json!(["channel_ratings"]));
        let cat = &self.world["catalog"];
        let known = cat["channels"].as_array().unwrap();
        ids.iter()
            .filter(|i| known.iter().any(|k| k == i.as_str()))
            .map(|i| (i.clone(), cat["ratings"].get(i.as_str()).and_then(Value::as_str).unwrap_or("nsfw").to_string()))
            .collect()
    }
    fn job_transfer_telemetry(&mut self, ids: &[String]) -> Map<String, Value> {
        self.note(json!(["get_job_transfer_telemetry", ids]));
        let all = self.world.get("telemetry").and_then(Value::as_object).cloned().unwrap_or_default();
        all.into_iter().filter(|(k, _)| ids.contains(k)).collect()
    }
    fn channel_titles(&mut self) -> Vec<(Value, Value)> {
        let cat = &self.world["catalog"];
        cat["channels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c.clone(), cat["titles"].get(c.as_str().unwrap()).cloned().unwrap_or(Value::Null)))
            .collect()
    }
    fn transfer_lane_metrics(&mut self, job: &Map<String, Value>, telemetry: &Value) -> Value {
        self.note(json!(["transfer_lane_metrics", job.get("id"), telemetry]));
        json!({"rate": telemetry.get("rate").cloned().unwrap_or(json!(0))})
    }
    fn local_lane_rows(&mut self) -> Option<Vec<Map<String, Value>>> {
        self.note(json!(["local_scanner.lane_rows"]));
        if self.world.get("local_broken").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        let rows = self.world.get("local_rows").and_then(Value::as_array).cloned().unwrap_or_default();
        Some(rows.into_iter().filter_map(|r| r.as_object().cloned()).collect())
    }
    fn governor_snapshot(&mut self) -> Option<Value> {
        self.note(json!(["governor.snapshot"]));
        if self.world.get("governor_broken").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        Some(json!({"lanes": {"rpc": 1}}))
    }
}

impl MetadataPreflightHost for World {
    fn dependency_plan(&mut self, channels: &[String], stages: &[String]) -> Value {
        self.note(json!(["dependency_plan", channels, stages]));
        json!({"ok": true, "channels": channels, "stages": stages, "missing": []})
    }
}

fn route(host: &mut World, method: &str, address: &str, body: &Value) -> Reply {
    let (path, query) = address.split_once('?').unwrap_or((address, ""));
    // the recorder's queries hold one `since`, with spaces written as %20
    let since = query.strip_prefix("since=").map(|q| q.replace("%20", " "));
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match (method, parts.as_slice()) {
        ("POST", ["api", "jobs"]) => job_routes::create_job(host, body),
        ("GET", ["api", "telegram-transfer", "lanes"]) => job_routes::transfer_lanes(host),
        ("POST", ["api", "metadata-assets", "preflight"]) => job_routes::metadata_assets_preflight(host, body),
        ("GET", ["api", "telegram-transfer"]) => job_routes::transfer_state(host, since.as_deref()),
        ("POST", ["api", "telegram-transfer", "start"]) => job_routes::transfer_start(host, body),
        ("POST", ["api", "telegram-transfer", "input"]) => job_routes::transfer_input(host, body),
        ("POST", ["api", "telegram-transfer", "stop"]) => job_routes::transfer_stop(host),
        ("POST", ["api", "telegram-transfer", "scan-photos"]) => job_routes::transfer_scan_photos(host, body),
        ("GET", ["api", "media-manager"]) => job_routes::media_manager_state(host, since.as_deref()),
        ("GET", ["api", "media-manager", "preflight"]) => job_routes::media_manager_preflight(host),
        ("POST", ["api", "media-manager", "start"]) => job_routes::media_manager_start(host, body),
        ("POST", ["api", "media-manager", "input"]) => job_routes::media_manager_input(host, body),
        ("POST", ["api", "media-manager", "stop"]) => job_routes::media_manager_stop(host),
        ("POST", ["api", "suggestions", "scan"]) => job_routes::suggestion_scan(host, body),
        ("POST", ["api", "metadata", "sync"]) => job_routes::metadata_sync(host, body),
        ("GET", ["api", "operations", "resources"]) => job_routes::resources_status(host),
        ("POST", ["api", "operations", "resources"]) => job_routes::resources_update(host, body),
        ("GET", ["api", "jobs", "recovery"]) => job_routes::recovery(host),
        ("GET", ["api", "jobs", "pipelines"]) => job_routes::pipelines(host),
        ("POST", ["api", "jobs", id, action]) => match *action {
            "retry" => job_routes::retry(host, id),
            "pause" => job_routes::pause(host, id),
            "resume" => job_routes::resume(host, id),
            "recover" => job_routes::recover(host, id),
            "skip-current" => job_routes::skip_current(host, id),
            "cancel" => job_routes::cancel(host, id),
            other => panic!("{other}"),
        },
        other => panic!("{other:?}"),
    }
}

#[test]
fn every_recorded_request_gets_the_recorded_answer_and_calls() {
    let cases: Value = serde_json::from_str(include_str!("job_routes_cases.json")).unwrap();
    let cases = cases["cases"].as_array().unwrap();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let mut host = World { world: case["world"].clone(), calls: Vec::new() };
        // the text the recorder sent, in its key order (the case file sorts keys)
        let body: Value = serde_json::from_str(case["sent"].as_str().unwrap()).unwrap();
        let reply = route(&mut host, case["method"].as_str().unwrap(), case["path"].as_str().unwrap(), &body);
        assert_eq!(reply.status, case["status"].as_u64().unwrap() as u16, "{name}: status");
        assert_eq!(reply.body, case["response"], "{name}: body");
        assert_eq!(Value::Array(host.calls), case["calls"], "{name}: calls");
    }
    assert!(cases.len() >= 242, "{} cases", cases.len());
}
