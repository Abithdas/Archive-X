//! The job manager in the front door (Phase 3 step 1, wiring batch W2c): `ax_jobs::manager::JobManager` over the archive database,
//! with the backend for what is still Python's.
//!
//! It runs only when it is switched on (`--rust-jobs`, or `ARCHIVE_X_RUST_JOBS=1`, which the desktop launcher sets for both
//! processes), and only once the backend gave it the jobs: the backend, started with the same switch, waits for the claim
//! (`/internal/engine/claim`) and runs the jobs itself if none comes in time (`jobs/engine_host.py`). The claim says where the database
//! is, this run's launch id and the temporary folders start-up recovery tidies.
//!
//! What the manager needs of the backend goes over the front door's own connection to it:
//! - [`BackendLink`], the manager's [`EngineLink`]: the engines still run there (`/internal/engine/run`, `advance`, `events`,
//!   `control`, `watch`);
//! - [`BackendSink`], its [`Sink`]: the event log stays the backend's (`/internal/engine/log`, in order, from a queue so the
//!   manager never waits for it), and so does the Media Manager runner (its state read every half-second, its pause, resume and
//!   stop asked for: `/internal/engine/runner`);
//! - the requests: what the backend's engines and routes ask of the manager (a job submitted, pause all, a job's pause, resume,
//!   recovery, skip or stop) are read with a long poll (`/internal/engine/requests`) and done in order; each one the caller waits
//!   for is answered (`/internal/engine/answer`).

use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ax_db::rusqlite::{Connection, OpenFlags};
use ax_jobs::controls::Effect;
use ax_jobs::lifecycle::Runner;
use ax_jobs::manager::{JobManager, ManagerConfig, Sink};
use ax_jobs::python_engine::{EngineLink, Step};
use ax_jobs::recovery::{LogLine, TempRoots};
use hyper::Method;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::proxy::Proxy;

/// How long a request waits at the backend for something to read before it is asked again.
const REQUESTS_POLL: f64 = 25.0;
/// How often the Media Manager runner's state is read.
const RUNNER_EVERY: Duration = Duration::from_millis(500);
/// How long the front door keeps asking for the claim while the backend comes up.
const CLAIM_TRIES: u32 = 20;
/// How often the backend is sent the watchdog's view (it shows a view for 10 s).
const WATCHDOG_VIEW_EVERY: Duration = Duration::from_secs(2);
/// Start-up recovery's age for a temporary work folder to be tidied (`cleanup_stale_temp_files`).
const TEMP_OLDER_THAN: i64 = 86400;

fn enc(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).to_string()
}

/// The manager's link to the engines, over the front door's connection to the backend.
#[derive(Clone)]
pub struct BackendLink(pub Arc<Proxy>);

impl BackendLink {
    fn call(&self, method: Method, path: String, body: Option<Value>, retry: bool) -> impl Future<Output = Result<Value, String>> + Send + 'static {
        let proxy = self.0.clone();
        async move { proxy.internal_call(method, &path, body.as_ref(), retry).await }
    }
}

impl EngineLink for BackendLink {
    fn run(&self, job_id: &str) -> impl Future<Output = Result<Value, String>> + Send {
        // never sent twice: a start the backend took but whose answer was lost would start the engine again
        self.call(Method::POST, format!("/internal/engine/run?job_id={}", enc(job_id)), None, false)
    }
    fn advance(&self, job_id: &str, step: Step) -> impl Future<Output = Result<Value, String>> + Send {
        self.call(Method::POST, format!("/internal/engine/advance?job_id={}&step={}", enc(job_id), step.as_str()), None, true)
    }
    fn events(&self, job_id: &str, after: u64, timeout: f64) -> impl Future<Output = Result<Value, String>> + Send {
        self.call(Method::GET, format!("/internal/engine/events?job_id={}&after={after}&timeout={timeout}", enc(job_id)), None, true)
    }
    fn control(&self, body: &Value) -> impl Future<Output = Result<Value, String>> + Send {
        self.call(Method::POST, "/internal/engine/control".into(), Some(body.clone()), true)
    }
    fn watch(&self, after: u64) -> impl Future<Output = Result<Value, String>> + Send {
        self.call(Method::GET, format!("/internal/engine/watch?after={after}"), None, true)
    }
}

/// What the sink sends the backend, in order.
enum Out {
    Log(LogLine),
    Runner(&'static str, Option<String>),
    Flush(oneshot::Sender<()>),
}

/// The Media Manager runner as last read, and when.
#[derive(Default)]
struct RunnerSeen {
    runner: Runner,
    snapshot: Option<Value>,
    at: Option<Instant>,
}

/// The manager's [`Sink`] over the backend.
pub struct BackendSink {
    out: mpsc::UnboundedSender<Out>,
    seen: Arc<Mutex<RunnerSeen>>,
}

/// The body `/internal/engine/log` takes for a line.
pub fn log_body(line: &LogLine) -> Value {
    let mut body = json!({"message": line.message, "level": line.level, "event": line.event});
    let m = body.as_object_mut().expect("an object");
    for (k, v) in [("job_id", &line.job_id), ("operation", &line.operation), ("error", &line.error)] {
        if let Some(v) = v {
            m.insert(k.into(), json!(v));
        }
    }
    if let Some(d) = line.details.as_ref().filter(|d| d.is_object()) {
        m.insert("details".into(), d.clone());
    }
    body
}

/// The runner as `/internal/engine/runner` describes it.
pub fn runner_of(v: &Value) -> (Runner, Option<Value>) {
    let text = |k: &str| v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    let runner = Runner {
        last_job_id: text("last_job_id"),
        running: v.get("running").and_then(Value::as_bool).unwrap_or(false),
        error: text("error"),
        finished: v.get("finished").and_then(Value::as_bool).unwrap_or(false),
    };
    (runner, v.get("snapshot").filter(|s| s.is_object()).cloned())
}

impl BackendSink {
    /// The sink, with its sender and its reader of the runner running on the current runtime.
    fn start(proxy: Arc<Proxy>) -> (Arc<BackendSink>, Vec<JoinHandle<()>>) {
        let (tx, mut rx) = mpsc::unbounded_channel::<Out>();
        let seen = Arc::new(Mutex::new(RunnerSeen::default()));
        let p = proxy.clone();
        let sender = tokio::spawn(async move {
            while let Some(out) = rx.recv().await {
                let (path, body) = match out {
                    Out::Flush(done) => {
                        let _ = done.send(());
                        continue;
                    }
                    Out::Log(line) => ("/internal/engine/log", log_body(&line)),
                    Out::Runner(action, job_id) => ("/internal/engine/runner", json!({"action": action, "job_id": job_id})),
                };
                // a line the backend could not take is tried twice more, then said here (the backend's log is the one the app shows)
                let mut failed = None;
                for attempt in 0..3 {
                    match p.internal_call(Method::POST, path, Some(&body), true).await {
                        Ok(_) => {
                            failed = None;
                            break;
                        }
                        Err(e) => failed = Some(e),
                    }
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                }
                if let Some(e) = failed {
                    warn!("the job manager could not send {path} to the backend ({e}): {body}");
                }
            }
        });
        let s = seen.clone();
        let reader = tokio::spawn(async move {
            loop {
                if let Ok(v) = proxy.internal_call(Method::GET, "/internal/engine/runner", None, true).await {
                    let (runner, snapshot) = runner_of(&v);
                    *s.lock().unwrap_or_else(|e| e.into_inner()) = RunnerSeen { runner, snapshot, at: Some(Instant::now()) };
                }
                tokio::time::sleep(RUNNER_EVERY).await;
            }
        });
        (Arc::new(BackendSink { out: tx, seen }), vec![sender, reader])
    }

    /// Wait (up to `limit`) until everything sent so far has reached the backend.
    async fn flush(&self, limit: Duration) {
        let (done, wait) = oneshot::channel();
        if self.out.send(Out::Flush(done)).is_ok() {
            let _ = tokio::time::timeout(limit, wait).await;
        }
    }
}

impl Sink for BackendSink {
    fn log(&self, line: LogLine) {
        let _ = self.out.send(Out::Log(line));
    }
    fn transfer_runner(&self, effect: &Effect) {
        let (action, job_id) = match effect {
            Effect::PauseTransferRunner(j) => ("pause", j),
            Effect::ResumeTransferRunner(j) => ("resume", j),
            Effect::StopTransferRunner(j) => ("stop", j),
            _ => return,
        };
        let _ = self.out.send(Out::Runner(action, Some(job_id.clone())));
    }
    fn runner(&self) -> Runner {
        self.seen.lock().unwrap_or_else(|e| e.into_inner()).runner.clone()
    }
    fn stop_transfer_runner(&self) {
        let _ = self.out.send(Out::Runner("stop", None));
    }
    fn transfer_runner_snapshot(&self) -> Option<Value> {
        let seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        let mut snap = seen.snapshot.clone()?;
        // the heartbeat's age as it is now, not as it was when it was read
        let since = seen.at.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0);
        if let Some(age) = snap.get("last_heartbeat_age").and_then(Value::as_f64) {
            snap["last_heartbeat_age"] = json!(age + since);
        }
        Some(snap)
    }
}

/// Do one request of the backend's: `Ok` holds the answer.
pub async fn do_request<L: EngineLink + Send + Sync + 'static>(m: &JobManager<L>, r: &Value) -> Result<Value, String> {
    let job = || r.get("job_id").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or_else(|| "A job_id".to_string());
    match r.get("op").and_then(Value::as_str).unwrap_or("") {
        "submit" => m.submit(job()?).map(|()| Value::Null),
        "set_paused" => {
            let paused = r.get("paused").and_then(Value::as_bool).ok_or("paused is true or false")?;
            m.set_paused(paused).await;
            Ok(Value::Null)
        }
        "pause_job" => m.pause_job(job()?).await.map(Value::from),
        "resume_job" => m.resume_job(job()?).await.map(Value::from),
        "cancel" => m.cancel(job()?).await.map(Value::from),
        "recover_job" => m.recover_job(job()?).await,
        "skip_current" => {
            m.skip_current(job()?).await;
            Ok(Value::Null)
        }
        other => Err(format!("Unknown request {other:?}")),
    }
}

/// The answer to a request, as `/internal/engine/answer` takes it.
pub fn answer_body(id: &Value, answer: &Result<Value, String>) -> Value {
    match answer {
        Ok(v) => json!({"id": id, "ok": true, "value": v}),
        Err(e) => json!({"id": id, "ok": false, "error": e}),
    }
}

/// Read the backend's requests and do them, in order, for as long as the manager runs. A `stop` request is the backend's exit: the
/// manager stops while the backend still serves (the engines' runs end there, the clean-shutdown marker is written), what it had to say
/// is sent, and the loop ends.
async fn requests_loop<L: EngineLink + Send + Sync + 'static>(m: JobManager<L>, proxy: Arc<Proxy>, sink: Arc<BackendSink>) {
    let mut after: u64 = 0;
    loop {
        let path = format!("/internal/engine/requests?after={after}&timeout={REQUESTS_POLL}");
        let read = match proxy.internal_call(Method::GET, &path, None, true).await {
            Ok(v) => v,
            Err(e) => {
                warn!("could not read the backend's job requests ({e}); trying again");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        // a backend that started again numbers its requests from the start
        if let Some(last) = read.get("last").and_then(Value::as_u64) {
            if last < after {
                after = 0;
                continue;
            }
        }
        for r in read.get("requests").and_then(Value::as_array).cloned().unwrap_or_default() {
            let Some(id) = r.get("id").and_then(Value::as_u64) else { continue };
            if id <= after {
                continue;
            }
            after = id;
            let stop = r.get("op").and_then(Value::as_str) == Some("stop");
            let answer = if stop {
                m.stop().await;
                sink.flush(Duration::from_secs(2)).await;
                Ok(Value::Null)
            } else {
                do_request(&m, &r).await
            };
            if let Err(e) = &answer {
                if r.get("wait").and_then(Value::as_bool) != Some(true) {
                    warn!("a job request of the backend's was refused: {e} ({r})");
                }
            }
            if r.get("wait").and_then(Value::as_bool) == Some(true) {
                if let Err(e) = proxy.internal_call(Method::POST, "/internal/engine/answer", Some(&answer_body(&r["id"], &answer)), true).await {
                    warn!("could not answer the backend's job request {id}: {e}");
                }
            }
            if stop {
                return;
            }
        }
    }
}

/// What the claim gave the manager.
#[derive(Debug, Clone, PartialEq)]
pub struct Claim {
    pub db_path: PathBuf,
    pub launch_id: String,
    pub temp_roots: Vec<PathBuf>,
}

/// The claim's answer: the jobs and what the manager needs, or why not.
pub fn claim_of(v: &Value) -> Result<Claim, String> {
    if v.get("claimed").and_then(Value::as_bool) != Some(true) {
        return Err(v.get("reason").and_then(Value::as_str).unwrap_or("the backend kept the jobs").to_string());
    }
    let text = |k: &str| v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    let db_path = text("db_path").ok_or("the backend did not say where the database is")?;
    let launch_id = text("launch_id").ok_or("the backend did not give its launch id")?;
    let temp_roots = v.get("temp_roots").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(PathBuf::from).collect()).unwrap_or_default();
    Ok(Claim { db_path: db_path.into(), launch_id, temp_roots })
}

/// The running manager and the tasks beside it.
pub struct RustJobs {
    pub manager: JobManager<BackendLink>,
    /// The database the claim named, which the job routes open beside the manager (`jobs_routes.rs`).
    pub db_path: PathBuf,
    /// This run's launch id, the backend's.
    pub launch_id: String,
    pub proxy: Arc<Proxy>,
    sink: Arc<BackendSink>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    /// The status answers kept between requests (`jobs_status.rs`).
    kept: Mutex<crate::jobs_status::Kept>,
}

/// Where the running manager is kept: empty until the backend gave it the jobs, and again once it stopped.
pub type JobsSlot = Arc<Mutex<Option<Arc<RustJobs>>>>;

/// The running manager, if there is one.
pub fn running(slot: &JobsSlot) -> Option<Arc<RustJobs>> {
    slot.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

impl RustJobs {
    /// The status answers kept between requests.
    pub fn kept(&self) -> std::sync::MutexGuard<'_, crate::jobs_status::Kept> {
        self.kept.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Claim the jobs from the backend and start the manager over its database. `None` when the backend kept them (it was not started
    /// with the switch, it already runs them, or the manager could not start, when the jobs are given back).
    pub async fn start(proxy: Arc<Proxy>, cfg: ManagerConfig) -> Option<RustJobs> {
        let mut answer = Err(String::new());
        for attempt in 0..CLAIM_TRIES {
            answer = proxy.internal_call(Method::POST, "/internal/engine/claim", None, false).await;
            match &answer {
                Ok(_) => break,
                // the backend's engine routes are not there: it was started without the switch
                Err(e) if e.contains("404") => break,
                Err(_) if attempt + 1 < CLAIM_TRIES => tokio::time::sleep(Duration::from_millis(500)).await,
                Err(_) => {}
            }
        }
        let claim = match answer.and_then(|v| claim_of(&v)) {
            Ok(c) => c,
            Err(e) => {
                warn!("the job manager is not running here; the backend runs the jobs ({e})");
                return None;
            }
        };
        match Self::start_claimed(proxy.clone(), &claim, cfg) {
            Ok(jobs) => {
                info!("the job manager runs the jobs here, over {}", claim.db_path.display());
                Some(jobs)
            }
            Err(e) => {
                warn!("the job manager could not start ({e}); the jobs go back to the backend");
                if let Err(e) = proxy.internal_call(Method::POST, "/internal/engine/release", Some(&json!({"reason": e})), false).await {
                    warn!("could not give the jobs back to the backend: {e}");
                }
                None
            }
        }
    }

    fn start_claimed(proxy: Arc<Proxy>, claim: &Claim, cfg: ManagerConfig) -> Result<RustJobs, String> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI;
        let conn = Connection::open_with_flags(&claim.db_path, flags).map_err(|e| format!("{}: {e}", claim.db_path.display()))?;
        conn.busy_timeout(ax_db::BUSY_TIMEOUT).map_err(|e| e.to_string())?;
        let (sink, mut tasks) = BackendSink::start(proxy.clone());
        let manager = JobManager::new(conn, BackendLink(proxy.clone()), sink.clone(), &claim.launch_id, cfg);
        let roots: Vec<&std::path::Path> = claim.temp_roots.iter().map(PathBuf::as_path).collect();
        if let Err(e) = manager.start(&TempRoots { roots: &roots, older_than_seconds: TEMP_OLDER_THAN }) {
            for t in tasks {
                t.abort();
            }
            return Err(e);
        }
        tasks.push(tokio::spawn(watchdog_view_loop(manager.clone(), proxy.clone())));
        tasks.push(tokio::spawn(requests_loop(manager.clone(), proxy.clone(), sink.clone()))); // last: `stop` ends it first
        Ok(RustJobs { manager, db_path: claim.db_path.clone(), launch_id: claim.launch_id.clone(), proxy, sink, tasks: Mutex::new(tasks), kept: Mutex::default() })
    }

    /// The app is stopping: the manager stops (its clean-shutdown marker last), and what it still had to say reaches the backend.
    pub async fn stop(&self) {
        let tasks = std::mem::take(&mut *self.tasks.lock().unwrap_or_else(|p| p.into_inner()));
        if let Some(t) = tasks.last() {
            t.abort(); // no more requests
        }
        // the backend may have asked for the stop already (`requests_loop`), while it could still end the engines' runs
        if !self.manager.stopped() {
            self.manager.stop().await;
            self.sink.flush(Duration::from_secs(2)).await;
        }
        for t in tasks {
            t.abort();
        }
    }
}

/// The watchdog's view, sent to the backend for what reads its watchdog there (a job's page, the runtime snapshot): its own does not
/// evaluate the jobs while this manager runs them. A send that fails is tried again on the next turn.
async fn watchdog_view_loop(manager: JobManager<BackendLink>, proxy: Arc<Proxy>) {
    let mut failing = false;
    while !manager.stopped() {
        let body = json!({"snapshot": manager.watchdog_snapshot()});
        match proxy.internal_call(Method::POST, "/internal/engine/watchdogs", Some(&body), false).await {
            Ok(_) => failing = false,
            Err(e) if !failing => {
                failing = true;
                warn!("the backend could not be sent the watchdog's view: {e}");
            }
            Err(_) => {}
        }
        tokio::time::sleep(WATCHDOG_VIEW_EVERY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_line_is_sent_with_what_the_backend_files_it_under() {
        let line = LogLine {
            message: "m".into(),
            level: "WARN",
            event: "job.x",
            job_id: Some("j".into()),
            details: Some(json!({"n": 1})),
            operation: None,
            error: Some("OSError: gone".into()),
        };
        assert_eq!(log_body(&line), json!({"message": "m", "level": "WARN", "event": "job.x", "job_id": "j", "error": "OSError: gone", "details": {"n": 1}}));
        let bare = LogLine { message: "m".into(), level: "INFO", event: "application", details: Some(json!([1])), ..Default::default() };
        assert_eq!(log_body(&bare), json!({"message": "m", "level": "INFO", "event": "application"}), "details that are not an object stay here");
    }

    #[test]
    fn the_runner_and_the_claim_as_the_backend_describes_them() {
        let (r, snap) = runner_of(&json!({"last_job_id": "j", "running": true, "error": "", "finished": true, "snapshot": {"seq": 2}}));
        assert_eq!((r.last_job_id.as_deref(), r.running, r.error, r.finished), (Some("j"), true, None, true));
        assert_eq!(snap, Some(json!({"seq": 2})));
        let (r, snap) = runner_of(&json!({"error": "boom", "snapshot": null}));
        assert_eq!((r.last_job_id, r.running, r.error.as_deref(), r.finished, snap), (None, false, Some("boom"), false, None));

        let c = claim_of(&json!({"claimed": true, "launch_id": "l", "db_path": "/d/a.db", "temp_roots": ["/t", 5]})).unwrap();
        assert_eq!(c, Claim { db_path: "/d/a.db".into(), launch_id: "l".into(), temp_roots: vec!["/t".into()] });
        assert_eq!(claim_of(&json!({"claimed": false, "reason": "late"})).unwrap_err(), "late");
        assert!(claim_of(&json!({"claimed": true, "launch_id": "l"})).unwrap_err().contains("database"));
        assert!(claim_of(&json!({"claimed": true, "db_path": "/d"})).unwrap_err().contains("launch id"));
        assert_eq!(answer_body(&json!(3), &Ok(json!("QUEUED"))), json!({"id": 3, "ok": true, "value": "QUEUED"}));
        assert_eq!(answer_body(&json!(3), &Err("no".into())), json!({"id": 3, "ok": false, "error": "no"}));
    }

    #[test]
    fn the_runners_heartbeat_age_is_as_it_is_now() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let seen = Arc::new(Mutex::new(RunnerSeen::default()));
        let sink = BackendSink { out: tx, seen: seen.clone() };
        assert_eq!(sink.transfer_runner_snapshot(), None, "nothing read yet");
        *seen.lock().unwrap() = RunnerSeen {
            runner: Runner { running: true, ..Default::default() },
            snapshot: Some(json!({"job_id": "j", "last_heartbeat_age": 1.0})),
            at: Some(Instant::now() - Duration::from_millis(500)),
        };
        let age = sink.transfer_runner_snapshot().unwrap()["last_heartbeat_age"].as_f64().unwrap();
        assert!((1.5..2.5).contains(&age), "{age}");
        assert!(sink.runner().running);
        sink.transfer_runner(&Effect::PauseTransferRunner("j".into()));
        sink.transfer_runner(&Effect::StopTransferRunner("k".into()));
        sink.transfer_runner(&Effect::Enqueue("x".into()));
        sink.stop_transfer_runner();
        let mut got = Vec::new();
        while let Ok(Out::Runner(a, j)) = rx.try_recv() {
            got.push((a, j));
        }
        assert_eq!(got, vec![("pause", Some("j".into())), ("stop", Some("k".into())), ("stop", None)]);
    }
}
