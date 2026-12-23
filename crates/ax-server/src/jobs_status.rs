//! The status routes answered by the front door from the job manager it runs (Phase 3 steps 4 and 5, wired in W2d part 2):
//! `GET /api/status`, `/api/bootstrap`, `/api/watchdogs` and `/api/diagnostics/summary`. While the front door runs the jobs, the
//! backend's own manager is not started, so what these read of it (the watchdog of each run, the queue, the lanes' drain) is only
//! right here. The handlers are `ax_jobs::status_routes` and `ax_jobs::diag_routes`, recorded from Python; this is their host:
//! - the jobs, their dependencies, the channels' ratings and the open mode are read by `ax_jobs::job_rows` on a read-only connection;
//! - the watchdogs, the pause, the queue and the drain are the manager's;
//! - what only the backend knows (the transfer governor, Telegram, the playback engine, the event stream, the page enricher, the
//!   media tools, the settings the app starts with, the diagnostic ledger) is read from it in one call, `/internal/engine/status-parts`.
//!
//! The mode is read here and by the backend. When the two answers differ (the mode changed between them), the answer is the SFW one,
//! the side that shows less. The other diagnostics routes read nothing of the manager and stay the backend's.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use ax_db::rusqlite::{Connection, OpenFlags};
use ax_jobs::diag_routes::{self, DiagnosticsHost};
use ax_jobs::job_mode::Jobs;
use ax_jobs::job_routes::Reply;
use ax_jobs::job_rows;
use ax_jobs::manager_policy::py_str;
use ax_jobs::status_routes::{self, BootstrapHost, StatusHost};
use hyper::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};
use tokio::runtime::Handle;

use crate::jobs::RustJobs;
use crate::proxy::Body;

/// A status route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusRoute {
    Status,
    Bootstrap,
    Watchdogs,
    Summary,
}

impl StatusRoute {
    /// What the backend is asked for (`for=`), if anything.
    fn parts(self) -> Option<&'static str> {
        match self {
            StatusRoute::Status => Some("status"),
            StatusRoute::Bootstrap => Some("bootstrap"),
            StatusRoute::Summary => Some("summary"),
            StatusRoute::Watchdogs => None,
        }
    }
}

/// The route this request is for.
pub fn route_for(method: &Method, path: &str) -> Option<StatusRoute> {
    if method != Method::GET {
        return None;
    }
    Some(match path {
        "/api/status" => StatusRoute::Status,
        "/api/bootstrap" => StatusRoute::Bootstrap,
        "/api/watchdogs" => StatusRoute::Watchdogs,
        "/api/diagnostics/summary" => StatusRoute::Summary,
        _ => return None,
    })
}

/// How long one status answer is shared, per mode (`status_snapshot(max_age=1.0)`).
const STATUS_TTL: f64 = 1.0;

/// The answers kept between requests: the last status of each mode, and the summary's own cache.
#[derive(Debug, Default)]
pub struct Kept {
    status: HashMap<String, (f64, String)>,
    summary: diag_routes::SummaryCache,
}

/// Seconds on a clock that only goes forward.
fn monotonic() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

const SERVER_ERROR: &str = "Internal Server Error";

/// The route's answer, done off the runtime's threads (the host waits on the database and on the backend).
pub async fn answer(jobs: Arc<RustJobs>, route: StatusRoute, request: &HeaderMap) -> Response<Body> {
    let out = done(jobs, route, STATUS_TTL).await;
    match out {
        // `Response(content=payload, media_type="application/json", headers={"Cache-Control": "no-store"})`
        Answer::Status(text) => crate::optimize::typed_response(request, "application/json", &[("Cache-Control", "no-store")], text.into_bytes()),
        Answer::Text(text) => crate::optimize::json_response(request, text.into_bytes()),
        Answer::Reply(reply) => crate::jobs_routes::respond(reply, request),
        Answer::Error => crate::jobs_routes::respond(Reply { status: 500, body: json!(SERVER_ERROR) }, request),
    }
}

/// The status body as `/api/status` sends it, shared with that route's answers for up to `max_age` seconds per mode (the live updates
/// ask with `OPERATIONS_STATUS_CACHE_SECONDS`, 0.25 s, the route with 1 s: Python's `status_snapshot(max_age=...)`). `None` when it
/// could not be made (the route's 500).
pub async fn status_text(jobs: Arc<RustJobs>, max_age: f64) -> Option<String> {
    match done(jobs, StatusRoute::Status, max_age).await {
        Answer::Status(text) => Some(text),
        _ => None,
    }
}

async fn done(jobs: Arc<RustJobs>, route: StatusRoute, max_age: f64) -> Answer {
    let rt = Handle::current();
    tokio::task::spawn_blocking(move || {
        let mut host = match Side::open(&jobs, rt, route.parts()) {
            Ok(h) => h,
            Err(e) => {
                tracing::error!("status routes: {e}");
                return Answer::Error;
            }
        };
        let out = run(&mut host, route, max_age);
        match host.failed {
            Some(e) => {
                tracing::error!("status route {route:?}: {e}");
                Answer::Error
            }
            None => out,
        }
    })
    .await
    .unwrap_or(Answer::Error)
}

enum Answer {
    /// The status body as Python writes it.
    Status(String),
    /// A JSON body as FastAPI writes it.
    Text(String),
    Reply(Reply),
    Error,
}

fn run(host: &mut Side, route: StatusRoute, max_age: f64) -> Answer {
    match route {
        StatusRoute::Status => {
            let mode = job_rows::content_mode(&host.c);
            let now = monotonic();
            if let Some((at, text)) = host.jobs.kept().status.get(&mode) {
                if now - at < max_age {
                    return Answer::Status(text.clone());
                }
            }
            match status_routes::status(host) {
                Ok(text) => {
                    // kept under the mode it was made for, which is SFW when the two reads of the mode differed
                    let made_for = host.content_mode();
                    host.jobs.kept().status.insert(made_for, (monotonic(), text.clone()));
                    Answer::Status(text)
                }
                Err(_) => Answer::Error,
            }
        }
        StatusRoute::Bootstrap => status_routes::bootstrap(host).map(Answer::Text).unwrap_or(Answer::Error),
        StatusRoute::Watchdogs => Answer::Reply(diag_routes::watchdogs(host)),
        StatusRoute::Summary => {
            // the cache is the jobs' own, kept while the summary is made: the next poll waits for it rather than make it twice
            let jobs = host.jobs.clone();
            let mut kept = jobs.kept();
            Answer::Reply(diag_routes::summary(host, &mut kept.summary))
        }
    }
}

/// What the routes need, for one request.
struct Side {
    c: Connection,
    jobs: Arc<RustJobs>,
    rt: Handle,
    /// What the backend is asked for, and what it answered once asked.
    parts_for: Option<&'static str>,
    parts: Option<Map<String, Value>>,
    /// The open mode, once read.
    mode: Option<String>,
    /// What went wrong, when something did: the answer is then a 500.
    failed: Option<String>,
}

impl Side {
    fn open(jobs: &Arc<RustJobs>, rt: Handle, parts_for: Option<&'static str>) -> Result<Side, String> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI;
        let c = Connection::open_with_flags(&jobs.db_path, flags).map_err(|e| format!("{}: {e}", jobs.db_path.display()))?;
        c.busy_timeout(ax_db::BUSY_TIMEOUT).map_err(|e| e.to_string())?;
        Ok(Side { c, jobs: jobs.clone(), rt, parts_for, parts: None, mode: None, failed: None })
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

    /// The backend's parts, asked for once.
    fn parts(&mut self) -> &Map<String, Value> {
        if self.parts.is_none() {
            let got = match self.parts_for {
                Some(kind) => {
                    let path = format!("/internal/engine/status-parts?for={kind}");
                    match self.rt.block_on(self.jobs.proxy.internal_call(Method::GET, &path, None, true)) {
                        Ok(Value::Object(o)) => Ok(o),
                        Ok(_) => Err("the backend's status parts are not an object".to_string()),
                        Err(e) => Err(e),
                    }
                }
                None => Err("this route reads nothing of the backend".to_string()),
            };
            let got = self.checked(got);
            self.parts = Some(got);
        }
        self.parts.as_ref().expect("set above")
    }

    /// One part: a part the backend did not send is a failure (the answer is a 500, as when Python raises).
    fn part(&mut self, key: &str) -> Value {
        match self.parts().get(key).cloned() {
            Some(v) => v,
            None => {
                self.fail(format!("the backend sent no {key}"));
                Value::Null
            }
        }
    }

    /// A part Python leaves out (`None`) when the object it comes from has no such thing.
    fn optional(&mut self, key: &str) -> Option<Value> {
        Some(self.part(key)).filter(|v| !v.is_null())
    }

    fn list(&mut self, key: &str) -> Vec<Value> {
        match self.part(key) {
            Value::Array(items) => items,
            Value::Null => Vec::new(),
            other => {
                self.fail(format!("{key} is not a list: {other}"));
                Vec::new()
            }
        }
    }

    fn manager(&self) -> Value {
        self.jobs.manager.snapshot()
    }

    /// A route this host does not serve was asked for something: the answer is a 500.
    fn not_served<T: Default>(&mut self, what: &str) -> T {
        self.fail(format!("{what} is the backend's"));
        T::default()
    }
}

impl StatusHost for Side {
    fn content_mode(&mut self) -> String {
        if let Some(mode) = &self.mode {
            return mode.clone();
        }
        let here = job_rows::content_mode(&self.c);
        let mode = if self.parts_for.is_some() {
            let there = self.part("content_mode");
            if there == Value::String(here.clone()) {
                here
            } else {
                "sfw".to_string()
            }
        } else {
            here
        };
        self.mode = Some(mode.clone());
        mode
    }

    fn channel_ratings(&mut self, ids: &[String]) -> HashMap<String, String> {
        let r = job_rows::channel_ratings(&self.c, ids);
        self.checked(r)
    }

    fn job_dashboard_snapshot(&mut self) -> (Jobs, Value) {
        let r = job_rows::dashboard_snapshot(&self.c);
        self.checked(r)
    }

    fn watchdogs(&mut self) -> Option<Value> {
        Some(self.jobs.manager.watchdog_snapshot())
    }

    fn governor_status(&mut self) -> Result<Value, String> {
        match self.parts().get("governor_error") {
            Some(e) => Err(py_str(e)),
            None => Ok(self.part("governor")),
        }
    }

    fn channel_scans(&mut self) -> Vec<Value> {
        self.list("channel_scans")
    }

    fn dashboard_stats(&mut self) -> Value {
        self.part("dashboard_stats")
    }

    fn telegram_performance(&mut self) -> Option<Value> {
        self.optional("telegram_performance")
    }

    fn job_dependencies(&mut self, job_id: &Value) -> Value {
        let r = job_rows::job_dependencies(&self.c, &py_str(job_id));
        self.checked(r)
    }

    fn playback_row(&mut self, sfw: bool) -> Option<Value> {
        let mut row = self.optional("playback_row")?;
        if sfw {
            // the backend blanked it for its own read of the mode; this is for ours
            row["item"] = json!("");
            if let Some(p) = row.get_mut("playback").and_then(Value::as_object_mut) {
                p.insert("title".into(), json!(""));
            }
        }
        Some(row)
    }

    fn recent_structured_events(&mut self) -> Vec<Value> {
        self.list("events")
    }

    fn data_versions(&mut self) -> Value {
        self.part("data_versions")
    }

    fn content_automation(&mut self, _active_jobs: &[Map<String, Value>]) -> Value {
        // the backend reads it with the open mode's active jobs, the same rows as these
        self.part("content_automation")
    }

    fn resource_registry(&mut self) -> Value {
        self.part("resource_registry")
    }

    fn orchestration(&mut self) -> Option<Value> {
        let mut snapshot = self.optional("orchestration")?;
        // the backend's own manager is not started: the queue, the runs and the drain are this one's
        let m = self.manager();
        if let Some(o) = snapshot.as_object_mut() {
            o.insert("queue_depth".into(), m["queued"].clone());
            o.insert("running".into(), json!(m["running"].as_array().map_or(0, Vec::len)));
            o.insert("lane_drain".into(), m["drain"].clone());
        }
        Some(snapshot)
    }

    fn resource_lease_snapshot(&mut self) -> Value {
        self.part("resource_leases")
    }

    fn execution_lane_capacities(&mut self) -> Option<Value> {
        self.optional("execution_lanes")
    }

    fn background_priority(&mut self) -> Option<Value> {
        self.optional("background_priority")
    }

    fn enricher(&mut self) -> Option<(usize, Value, usize)> {
        let v = self.optional("enricher")?;
        let n = |x: &Value| x.as_u64().map(|n| n as usize);
        match v.as_array().map(Vec::as_slice) {
            Some([a, b, c]) if n(a).is_some() && n(c).is_some() => Some((n(a)?, b.clone(), n(c)?)),
            _ => {
                self.fail(format!("the page enricher's counts are not three numbers: {v}"));
                None
            }
        }
    }

    fn telethon_available(&mut self) -> bool {
        self.part("telethon_available").as_bool().unwrap_or(false)
    }

    fn telegram_connected(&mut self) -> Value {
        self.part("telegram_connected")
    }

    fn telegram_status_text(&mut self) -> Value {
        self.part("telegram_status")
    }

    fn paused(&mut self) -> bool {
        self.manager()["paused"].as_bool().unwrap_or(false)
    }

    fn app_version(&mut self) -> String {
        py_str(&self.part("app_version"))
    }
}

impl BootstrapHost for Side {
    fn library_channels(&mut self) -> Vec<Value> {
        self.list("library_channels")
    }

    fn media_preflight(&mut self) -> Value {
        self.part("preflight")
    }

    fn telegram_config(&mut self) -> Value {
        self.part("telegram_config")
    }

    fn telegram_has_client(&mut self) -> bool {
        self.part("telegram_has_client").as_bool().unwrap_or(false)
    }

    fn setting(&mut self, key: &str, _default: Value) -> Value {
        // the backend read each with its default (`_BOOTSTRAP_SETTINGS` in `web/routes.py`)
        match self.part("settings").get(key).cloned() {
            Some(v) => v,
            None => {
                self.fail(format!("the backend sent no setting {key}"));
                Value::Null
            }
        }
    }

    fn send_settings(&mut self) -> Value {
        self.part("send_settings")
    }

    fn is_default_login(&mut self) -> Value {
        self.part("is_default_login")
    }

    fn automation_config_masked(&mut self) -> Value {
        self.part("automation_config")
    }
}

impl DiagnosticsHost for Side {
    fn active_jobs(&mut self) -> Jobs {
        let r = job_rows::active_jobs(&self.c);
        self.checked(r)
    }

    fn get_job(&mut self, job_id: &str) -> Option<Map<String, Value>> {
        let r = job_rows::get_job(&self.c, job_id);
        self.checked(r)
    }

    fn ignored_errors(&mut self, _limit: usize) -> Vec<Value> {
        // only the summary is served here, which reads 20 (`swallowed.snapshot(20)`)
        self.list("ignored_errors")
    }

    fn observability_snapshot(&mut self, _recent_limit: i64, _errors_limit: i64) -> Value {
        self.part("observability")
    }

    fn diagnostic_health(&mut self) -> Value {
        self.part("diagnostic_health")
    }

    fn metadata_assets(&mut self, _limit: i64) -> Value {
        self.part("metadata_assets")
    }

    fn telegram_transfer(&mut self, _limit: i64) -> Value {
        self.part("telegram_transfer")
    }

    fn content_automation_area(&mut self, _limit: i64) -> Value {
        self.part("content_automation_area")
    }

    fn monotonic(&mut self) -> f64 {
        monotonic()
    }

    // what the other diagnostics routes read; they stay the backend's
    fn structured_events(&mut self, _limit: i64) -> Vec<Value> {
        self.not_served("the event stream")
    }
    fn playback_status(&mut self) -> Option<Value> {
        self.not_served("the playback status")
    }
    fn browser_snapshot(&mut self) -> Value {
        self.not_served("the browser telemetry")
    }
    fn playback_log_path(&mut self) -> String {
        self.not_served("the playback log")
    }
    fn playback_log_tail(&mut self, _limit: i64) -> Vec<String> {
        self.not_served("the playback log")
    }
    fn now_iso(&mut self) -> String {
        self.not_served("the clock of an incident")
    }
    fn record_event(&mut self, _event: &str, _level: &str, _message: &str, _details: Value) {
        self.not_served::<()>("the event stream")
    }
    fn http_metrics(&mut self) -> Value {
        self.not_served("the HTTP metrics")
    }
    fn reset_http_metrics(&mut self) -> Value {
        self.not_served("the HTTP metrics")
    }
    fn utc_stamp(&mut self) -> String {
        self.not_served("the metrics download")
    }
    fn ingest_browser(&mut self, _session_id: &str, _snapshot: &Map<String, Value>, _resources: &[Value], _events: &[Value]) -> Result<(), String> {
        self.not_served::<()>("the browser telemetry");
        Err("the backend's".into())
    }
    fn last_browser_log(&mut self) -> f64 {
        self.not_served("the browser telemetry")
    }
    fn set_last_browser_log(&mut self, _at: f64) {
        self.not_served::<()>("the browser telemetry")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_status_routes_are_known_by_their_paths() {
        let r = |m: Method, p: &str| route_for(&m, p);
        assert_eq!(r(Method::GET, "/api/status"), Some(StatusRoute::Status));
        assert_eq!(r(Method::GET, "/api/bootstrap"), Some(StatusRoute::Bootstrap));
        assert_eq!(r(Method::GET, "/api/watchdogs"), Some(StatusRoute::Watchdogs));
        assert_eq!(r(Method::GET, "/api/diagnostics/summary"), Some(StatusRoute::Summary));
        for (m, p) in [
            (Method::POST, "/api/status"),
            (Method::GET, "/api/status/"),
            (Method::GET, "/api/diagnostics/ignored-errors"),
            (Method::GET, "/api/diagnostics/playback"),
            (Method::GET, "/api/diagnostics/summary/x"),
        ] {
            assert_eq!(r(m.clone(), p), None, "{m} {p}");
        }
        assert_eq!(StatusRoute::Watchdogs.parts(), None, "the watchdogs ask nothing of the backend");
        assert_eq!(StatusRoute::Summary.parts(), Some("summary"));
    }
}
