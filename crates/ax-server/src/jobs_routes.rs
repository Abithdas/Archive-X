//! The job control routes of `web/routes_jobs.py` answered by the front door from the job manager it runs (Phase 3 step 4 batch 1,
//! wired in W2d): `POST /api/jobs`, `GET /api/jobs/recovery` and `/api/jobs/pipelines`, and a job's retry, pause, resume, recover,
//! skip-current and cancel. The handlers are `ax_jobs::job_routes`, recorded from Python; this is their host:
//! - the job rows, the journal and the maintenance settings are read and written here, on a connection of the front door's own
//!   beside the manager's (as Python's routes use the app's database beside the manager);
//! - the controls are the manager's (`ax_jobs::manager::JobManager`), which pushes them to the engines;
//! - what only the backend knows is asked of it: the pipelines in its memory (`/internal/engine/pipelines`), whether a folder may be
//!   uploaded from (`/internal/engine/upload-folder`), and the Media Manager runner (`/internal/engine/runner`).
//!
//! The routes are answered here only while the manager runs; before the backend gives it the jobs, and when it keeps them, they go
//! to the backend as before. A database or backend failure is the 500 an exception is in Python.

use std::sync::Arc;

use ax_db::rusqlite::{Connection, OpenFlags};
use ax_jobs::job_routes::{self, JobRoutesHost, NewJob, Reply};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::header::CONTENT_TYPE;
use hyper::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tokio::runtime::Handle;

use crate::jobs::RustJobs;
use crate::proxy::Body;

/// A job control route, with the job's id when it names one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobRoute {
    Create,
    Recovery,
    Pipelines,
    Retry(String),
    Pause(String),
    Resume(String),
    Recover(String),
    SkipCurrent(String),
    Cancel(String),
}

impl JobRoute {
    /// Whether the route changes something (the cross-site check applies to it).
    pub fn mutating(&self) -> bool {
        !matches!(self, JobRoute::Recovery | JobRoute::Pipelines)
    }
}

/// The route this request is for. A job's id is one path segment, percent-decoded, as FastAPI's `{job_id}` takes it.
pub fn route_for(method: &Method, path: &str) -> Option<JobRoute> {
    match (method, path) {
        (&Method::POST, "/api/jobs") => return Some(JobRoute::Create),
        (&Method::GET, "/api/jobs/recovery") => return Some(JobRoute::Recovery),
        (&Method::GET, "/api/jobs/pipelines") => return Some(JobRoute::Pipelines),
        (&Method::POST, _) => {}
        _ => return None,
    }
    let (id, action) = path.strip_prefix("/api/jobs/")?.split_once('/')?;
    if id.is_empty() {
        return None;
    }
    let id = percent_encoding::percent_decode_str(id).decode_utf8().ok()?.into_owned();
    Some(match action {
        "retry" => JobRoute::Retry(id),
        "pause" => JobRoute::Pause(id),
        "resume" => JobRoute::Resume(id),
        "recover" => JobRoute::Recover(id),
        "skip-current" => JobRoute::SkipCurrent(id),
        "cancel" => JobRoute::Cancel(id),
        _ => return None,
    })
}

/// The route's answer, done off the runtime's threads (the host waits on the database and on the manager).
pub async fn answer(jobs: Arc<RustJobs>, route: JobRoute, body: Bytes, request: &HeaderMap) -> Response<Body> {
    let rt = Handle::current();
    let reply = tokio::task::spawn_blocking(move || {
        let mut host = match Host::open(&jobs, rt) {
            Ok(h) => h,
            Err(e) => {
                tracing::error!("job routes: {e}");
                return Reply { status: 500, body: json!("Internal Server Error") };
            }
        };
        let reply = run(&mut host, &route, &body);
        match host.failed {
            Some(e) => {
                tracing::error!("job route {route:?}: {e}");
                Reply { status: 500, body: json!("Internal Server Error") }
            }
            None => reply,
        }
    })
    .await
    .unwrap_or_else(|_| Reply { status: 500, body: json!("Internal Server Error") });
    respond(reply, request)
}

fn run(host: &mut Host, route: &JobRoute, body: &[u8]) -> Reply {
    match route {
        // `await request.json()`: a body that is not JSON raises, which is a 500
        JobRoute::Create => job_routes::create_job(host, &serde_json::from_slice(body).unwrap_or(Value::Null)),
        JobRoute::Recovery => job_routes::recovery(host),
        JobRoute::Pipelines => job_routes::pipelines(host),
        JobRoute::Retry(id) => job_routes::retry(host, id),
        JobRoute::Pause(id) => job_routes::pause(host, id),
        JobRoute::Resume(id) => job_routes::resume(host, id),
        JobRoute::Recover(id) => job_routes::recover(host, id),
        JobRoute::SkipCurrent(id) => job_routes::skip_current(host, id),
        JobRoute::Cancel(id) => job_routes::cancel(host, id),
    }
}

/// A reply as FastAPI sends it: a JSON body (a 200 with the app's ETag and compression), or the plain-text 500.
pub fn respond(reply: Reply, request: &HeaderMap) -> Response<Body> {
    let status = StatusCode::from_u16(reply.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if status == StatusCode::OK {
        return crate::optimize::json_response(request, serde_json::to_vec(&reply.body).unwrap_or_default());
    }
    let (kind, bytes) = match reply.body {
        Value::String(s) => ("text/plain; charset=utf-8", s.into_bytes()),
        other => ("application/json", serde_json::to_vec(&other).unwrap_or_default()),
    };
    Response::builder().status(status).header(CONTENT_TYPE, kind).body(Full::new(Bytes::from(bytes)).map_err(|n| match n {}).boxed()).unwrap()
}

/// Python's `int(value)` for a number a client sent: a whole number, a float cut toward zero, a bool, or a string of digits.
fn py_int(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// `db.create_job`'s arguments as the route passes them on, or why Python would raise.
fn new_job(job: &NewJob) -> Result<(ax_db::jobs::NewJob, Vec<String>), String> {
    let priority = match &job.priority {
        Value::Null => None,
        v => Some(py_int(v).ok_or_else(|| format!("priority {v} is not a number"))?),
    };
    let max_retries = py_int(&job.max_retries).ok_or_else(|| format!("max_retries {} is not a number", job.max_retries))?;
    let deadline_at = match &job.deadline_at {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        v => return Err(format!("deadline_at {v} cannot be stored")),
    };
    // `for x in dependencies or []` and `str(x)`; Python's `or` already turned an empty value into `[]`
    let depends_on = match &job.depends_on {
        Value::Null => Vec::new(),
        Value::Array(a) => a.iter().map(ax_jobs::manager_policy::py_str).collect(),
        Value::Object(m) => m.keys().cloned().collect(),
        v => return Err(format!("depends_on {v} is not a list")),
    };
    Ok((
        ax_db::jobs::NewJob {
            source: job.source.clone(),
            destination: job.destination.clone(),
            detail: job.detail.clone(),
            priority,
            max_retries,
            deadline_at,
            resource_requirements: Some(job.resource_requirements.clone()),
            ..Default::default()
        },
        depends_on,
    ))
}

/// What the routes need, for one request.
struct Host {
    c: Connection,
    jobs: Arc<RustJobs>,
    rt: Handle,
    /// What went wrong, when something did: the answer is then a 500, and nothing more is written.
    failed: Option<String>,
    /// The Media Manager runner's job, as last read.
    runner_job: String,
}

impl Host {
    fn open(jobs: &Arc<RustJobs>, rt: Handle) -> Result<Host, String> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI;
        let c = Connection::open_with_flags(&jobs.db_path, flags).map_err(|e| format!("{}: {e}", jobs.db_path.display()))?;
        c.busy_timeout(ax_db::BUSY_TIMEOUT).map_err(|e| e.to_string())?;
        Ok(Host { c, jobs: jobs.clone(), rt, failed: None, runner_job: String::new() })
    }

    fn ok(&self) -> bool {
        self.failed.is_none()
    }

    fn fail(&mut self, e: impl std::fmt::Display) {
        if self.failed.is_none() {
            self.failed = Some(e.to_string());
        }
    }

    fn checked<T: Default, E: std::fmt::Display>(&mut self, r: Result<T, E>) -> T {
        r.unwrap_or_else(|e| {
            self.fail(e);
            T::default()
        })
    }

    fn backend(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Value, String> {
        self.rt.block_on(self.jobs.proxy.internal_call(method, path, body, true))
    }
}

impl JobRoutesHost for Host {
    fn get_job(&mut self, job_id: &str) -> Option<Map<String, Value>> {
        let r = ax_db::job_reads::get_job(&self.c, job_id);
        self.checked(r)
    }

    fn is_active(&mut self, job_type: &str) -> bool {
        let r = ax_jobs::queueing::is_active(&self.c, job_type);
        self.checked(r)
    }

    fn validate_local_upload_folder(&mut self, folder: &str) -> Result<(), String> {
        match self.backend(Method::POST, "/internal/engine/upload-folder", Some(&json!({"folder": folder}))) {
            Ok(v) if v.get("ok") == Some(&Value::Bool(true)) => Ok(()),
            Ok(v) => Err(v.get("reason").and_then(Value::as_str).unwrap_or("This folder cannot be uploaded from.").to_string()),
            Err(e) => {
                self.fail(e);
                Ok(())
            }
        }
    }

    fn create_job(&mut self, job: &NewJob) -> String {
        if !self.ok() {
            return String::new();
        }
        let (row, deps) = match new_job(job) {
            Ok(x) => x,
            Err(e) => {
                self.fail(e);
                return String::new();
            }
        };
        let created = (|| -> Result<String, ax_db::jobs::JobError> {
            let tx = self.c.unchecked_transaction()?;
            let id = ax_db::jobs::create_job(&tx, &job.job_type, &row)?;
            tx.commit()?;
            // Python adds the dependencies after the job is committed, in a step of their own
            ax_db::jobs::add_job_dependencies(&self.c, &id, &deps, "SUCCESS")?;
            Ok(id)
        })();
        self.checked(created)
    }

    fn submit(&mut self, job_id: &str) {
        if self.ok() {
            let r = self.jobs.manager.submit(job_id);
            self.checked(r);
        }
    }

    fn clear_maintenance_suppression(&mut self, job_type: &str, reason: &str) {
        if self.ok() {
            let r = ax_jobs::recovery::clear_maintenance_suppression(&self.c, job_type, reason);
            self.checked(r);
        }
    }

    fn recover_job(&mut self, job_id: &str) -> Result<Value, String> {
        self.rt.block_on(self.jobs.manager.recover_job(job_id))
    }

    fn update_job(&mut self, job_id: &str, fields: Map<String, Value>) {
        if self.ok() {
            let r = ax_db::jobs::update_job(&self.c, job_id, &fields);
            self.checked(r);
        }
    }

    fn record_recovery(&mut self, job_id: &str, event: &str, status: &str, operation: &str, payload: Value) {
        if self.ok() {
            let r = ax_jobs::recovery::record_operation(&self.c, &self.jobs.launch_id, job_id, event, status, operation, payload);
            self.checked(r);
        }
    }

    fn pause_job(&mut self, job_id: &str) -> Result<Value, String> {
        self.rt.block_on(self.jobs.manager.pause_job(job_id)).map(Value::String)
    }

    fn resume_job(&mut self, job_id: &str) -> Result<Value, String> {
        self.rt.block_on(self.jobs.manager.resume_job(job_id)).map(Value::String)
    }

    fn skip_current(&mut self, job_id: &str) {
        self.rt.block_on(self.jobs.manager.skip_current(job_id));
    }

    fn cancel(&mut self, job_id: &str) -> Result<Value, String> {
        self.rt.block_on(self.jobs.manager.cancel(job_id)).map(Value::String)
    }

    /// `RUNNER.job_id` and `RUNNER.running`, read now: the stop that follows is for the job the runner is on at this moment.
    fn media_manager(&mut self) -> (String, bool) {
        match self.backend(Method::GET, "/internal/engine/runner", None) {
            Ok(v) => {
                self.runner_job = v.pointer("/snapshot/job_id").and_then(Value::as_str).unwrap_or("").to_string();
                (self.runner_job.clone(), v.get("running").and_then(Value::as_bool).unwrap_or(false))
            }
            Err(e) => {
                // the stop the job asked for is done; only the runner's own stop could not be looked at
                tracing::warn!("job routes: the Media Manager runner could not be read: {e}");
                (String::new(), false)
            }
        }
    }

    fn stop_media_manager(&mut self) {
        let body = json!({"action": "stop", "job_id": self.runner_job});
        if let Err(e) = self.backend(Method::POST, "/internal/engine/runner", Some(&body)) {
            tracing::warn!("job routes: the Media Manager runner could not be stopped: {e}");
        }
    }

    fn recovery_snapshot(&mut self) -> Value {
        let r = ax_jobs::recovery::recovery_snapshot(&self.c, &self.jobs.launch_id);
        self.checked(r)
    }

    fn pipeline_snapshot(&mut self) -> Value {
        match self.backend(Method::GET, "/internal/engine/pipelines", None) {
            Ok(v) => v.get("pipelines").cloned().unwrap_or(Value::Null),
            Err(e) => {
                self.fail(e);
                Value::Null
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_job_controls_are_known_by_their_paths() {
        let r = |m: Method, p: &str| route_for(&m, p);
        assert_eq!(r(Method::POST, "/api/jobs"), Some(JobRoute::Create));
        assert_eq!(r(Method::GET, "/api/jobs/recovery"), Some(JobRoute::Recovery));
        assert_eq!(r(Method::GET, "/api/jobs/pipelines"), Some(JobRoute::Pipelines));
        assert_eq!(r(Method::POST, "/api/jobs/ab12/retry"), Some(JobRoute::Retry("ab12".into())));
        assert_eq!(r(Method::POST, "/api/jobs/ab12/pause"), Some(JobRoute::Pause("ab12".into())));
        assert_eq!(r(Method::POST, "/api/jobs/ab12/resume"), Some(JobRoute::Resume("ab12".into())));
        assert_eq!(r(Method::POST, "/api/jobs/ab12/recover"), Some(JobRoute::Recover("ab12".into())));
        assert_eq!(r(Method::POST, "/api/jobs/ab12/skip-current"), Some(JobRoute::SkipCurrent("ab12".into())));
        assert_eq!(r(Method::POST, "/api/jobs/a%20b/cancel"), Some(JobRoute::Cancel("a b".into())), "the id is decoded");
        // the rest stays the backend's
        for (m, p) in [
            (Method::GET, "/api/jobs"),
            (Method::GET, "/api/jobs/ab12"),
            (Method::GET, "/api/jobs/ab12/cancel"),
            (Method::HEAD, "/api/jobs/recovery"),
            (Method::POST, "/api/jobs/recovery"),
            (Method::POST, "/api/jobs//cancel"),
            (Method::POST, "/api/jobs/ab12/cancel/now"),
            (Method::POST, "/api/jobs/ab12/delete"),
            (Method::POST, "/api/jobs/%FF/cancel"),
            (Method::POST, "/api/jobsx"),
        ] {
            assert_eq!(r(m.clone(), p), None, "{m} {p}");
        }
        assert!(JobRoute::Cancel("x".into()).mutating() && JobRoute::Create.mutating());
        assert!(!JobRoute::Recovery.mutating() && !JobRoute::Pipelines.mutating());
    }

    #[test]
    fn a_new_jobs_numbers_are_read_as_python_reads_them() {
        let job = |priority: Value, max_retries: Value, deadline_at: Value, depends_on: Value| NewJob {
            job_type: "METADATA_SYNC".into(),
            source: "s".into(),
            destination: "d".into(),
            detail: "{}".into(),
            depends_on,
            priority,
            max_retries,
            deadline_at,
            resource_requirements: json!({}),
        };
        let (row, deps) = new_job(&job(json!(7.9), json!("4"), json!("2026-12-31"), json!(["a", 5]))).unwrap();
        assert_eq!((row.priority, row.max_retries, row.deadline_at.as_deref()), (Some(7), 4, Some("2026-12-31")));
        assert_eq!(deps, vec!["a".to_string(), "5".to_string()]);
        let (row, deps) = new_job(&job(Value::Null, json!(true), Value::Null, json!({"x": 1}))).unwrap();
        assert_eq!((row.priority, row.max_retries, row.deadline_at, deps), (None, 1, None, vec!["x".to_string()]));
        assert!(new_job(&job(json!("high"), json!(3), Value::Null, json!([]))).is_err(), "int('high') raises");
        assert!(new_job(&job(Value::Null, json!(null), Value::Null, json!([]))).is_err(), "int(None) raises");
        assert!(new_job(&job(Value::Null, json!(3), json!([1]), json!([]))).is_err(), "a list cannot be stored");
        assert!(new_job(&job(Value::Null, json!(3), Value::Null, json!(5))).is_err(), "a number is not iterable");
    }

    #[test]
    fn a_reply_is_sent_as_fastapi_sends_it() {
        let h = HeaderMap::new();
        let r = respond(Reply { status: 409, body: json!({"detail": "no"}) }, &h);
        assert_eq!((r.status(), r.headers()[CONTENT_TYPE].to_str().unwrap()), (StatusCode::CONFLICT, "application/json"));
        let r = respond(Reply { status: 500, body: json!("Internal Server Error") }, &h);
        assert_eq!((r.status(), r.headers()[CONTENT_TYPE].to_str().unwrap()), (StatusCode::INTERNAL_SERVER_ERROR, "text/plain; charset=utf-8"));
        let r = respond(Reply { status: 200, body: json!({"ok": true}) }, &h);
        assert!(r.status() == StatusCode::OK && r.headers().contains_key(hyper::header::ETAG));
    }
}
