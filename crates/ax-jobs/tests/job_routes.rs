//! Replays `job_routes_cases.json` (recorded from Python's real routes by `tools/parity/gen_job_routes_vectors.py`) on
//! `ax_jobs::job_routes`: the same status, the same body and the same calls to the manager, in order.

use ax_jobs::job_routes::{self, JobRoutesHost, NewJob, Reply};
use serde_json::{json, Map, Value};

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

fn route(host: &mut World, method: &str, path: &str, body: &Value) -> Reply {
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    // the recorder sends `{}` when a case has no body
    let empty = json!({});
    let body = if body.is_null() { &empty } else { body };
    match (method, parts.as_slice()) {
        ("POST", ["api", "jobs"]) => job_routes::create_job(host, body),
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
        let reply = route(&mut host, case["method"].as_str().unwrap(), case["path"].as_str().unwrap(), &case["body"]);
        assert_eq!(reply.status, case["status"].as_u64().unwrap() as u16, "{name}: status");
        assert_eq!(reply.body, case["response"], "{name}: body");
        assert_eq!(Value::Array(host.calls), case["calls"], "{name}: calls");
    }
    assert!(cases.len() >= 56, "{} cases", cases.len());
}
