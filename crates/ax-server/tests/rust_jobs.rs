//! The job manager in the front door (jobs.rs) against a backend that speaks the engine host's routes: the claim, a job the backend
//! submits run to its end through the engine's conversation, the log and the runner sent to the backend, the requests answered, the
//! stop, and a claim refused or given back.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ax_db::jobs::{self, NewJob};
use ax_db::rusqlite::Connection;
use ax_jobs::manager::ManagerConfig;
use ax_server::config::{Config, Limits};
use ax_server::jobs::RustJobs;
use ax_server::proxy::Proxy;
use bytes::Bytes;
use http_body_util::{combinators::BoxBody, BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use tokio::net::TcpListener;

const KEY: &str = "0123456789abcdef0123456789abcdef";
type B = BoxBody<Bytes, Infallible>;

/// What the fake backend was asked and what it answers.
#[derive(Default)]
struct Backend {
    /// The claim's answer (`None`: the engine routes are not there, 404).
    claim: Option<Value>,
    requests: Vec<Value>,
    answers: Vec<Value>,
    logs: Vec<Value>,
    runner_actions: Vec<Value>,
    released: Vec<Value>,
    runs: Vec<String>,
    /// Each run's events so far.
    events: HashMap<String, Vec<Value>>,
    controls: Vec<Value>,
    runner: Value,
    /// Each advance: (job, step).
    advances: Vec<(String, String)>,
    /// The `after` of each read of a run's events.
    events_after: Vec<usize>,
    /// The next this many log lines are refused (500), as a backend that is busy.
    refuse_logs: usize,
    /// What `/internal/engine/pipelines` answers.
    pipelines: Value,
    /// The folders asked about, and why they may not be uploaded from (`None`: they may).
    folders: Vec<String>,
    folder_refusal: Option<String>,
    /// Paths the backend fails to answer (500), as a backend that is busy or broken.
    failing: Vec<&'static str>,
    /// What `/internal/engine/status-parts` answers for each `for`, and the `for` of each time it was asked.
    parts: HashMap<String, Value>,
    parts_asked: Vec<String>,
    /// The watchdog views the front door sent.
    watchdog_views: Vec<Value>,
    /// A run goes on until it is ended (`/internal/engine/control` with `abort`), as an engine that is mid-work.
    hold_runs: bool,
}

type Shared = Arc<Mutex<Backend>>;

fn reply(status: u16, body: Value) -> Response<B> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())).boxed())
        .unwrap()
}

fn query(req: &Request<Incoming>) -> HashMap<String, String> {
    req.uri()
        .query()
        .unwrap_or("")
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), percent_encoding::percent_decode_str(v).decode_utf8_lossy().into_owned()))
        .collect()
}

fn push_event(b: &mut Backend, job: &str, event: Value) {
    let list = b.events.entry(job.to_string()).or_default();
    let mut e = event;
    e["seq"] = json!(list.len() + 1);
    list.push(e);
}

async fn handler(shared: Shared, req: Request<Incoming>) -> Result<Response<B>, Infallible> {
    if req.headers().get("x-archive-x-internal").and_then(|v| v.to_str().ok()) != Some(KEY) {
        return Ok(reply(404, json!({"detail": "Not Found"})));
    }
    let q = query(&req);
    let json_body = req.headers().get("content-type").and_then(|v| v.to_str().ok()) == Some("application/json");
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    let body: Value = {
        let bytes = req.into_body().collect().await.map(|c| c.to_bytes()).unwrap_or_default();
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    if !body.is_null() && !json_body {
        return Ok(reply(415, json!({"detail": "A JSON body"})));
    }
    let job = q.get("job_id").cloned().unwrap_or_default();
    if shared.lock().unwrap().failing.contains(&path.as_str()) {
        return Ok(reply(500, json!({"detail": "broken"})));
    }
    Ok(match (method.as_str(), path.as_str()) {
        ("POST", "/internal/engine/claim") => match shared.lock().unwrap().claim.clone() {
            Some(v) => reply(200, v),
            None => reply(404, json!({"detail": "Not Found"})),
        },
        ("GET", "/internal/engine/requests") => {
            let after: u64 = q.get("after").and_then(|a| a.parse().ok()).unwrap_or(0);
            // a short wait stands in for the long poll
            for _ in 0..10 {
                let found = {
                    let b = shared.lock().unwrap();
                    // the last request read is sent again: the front door must not do it twice
                    let out: Vec<Value> = b.requests.iter().filter(|r| r["id"].as_u64().unwrap() >= after).cloned().collect();
                    (!out.is_empty()).then(|| json!({"requests": out, "last": b.requests.len()}))
                };
                if let Some(v) = found {
                    return Ok(reply(200, v));
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let last = shared.lock().unwrap().requests.len();
            reply(200, json!({"requests": [], "last": last}))
        }
        ("POST", "/internal/engine/answer") => {
            shared.lock().unwrap().answers.push(body);
            reply(200, json!({"ok": true, "known": true}))
        }
        ("POST", "/internal/engine/log") => {
            // the backend takes a moment over the stop's last line, so a stop that did not wait for it would return before it was taken
            if body["event"] == "recovery.clean_shutdown" {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            let mut b = shared.lock().unwrap();
            if b.refuse_logs > 0 {
                b.refuse_logs -= 1;
                return Ok(reply(500, json!({"detail": "busy"})));
            }
            b.logs.push(body);
            reply(200, json!({"ok": true}))
        }
        ("GET", "/internal/engine/runner") => reply(200, shared.lock().unwrap().runner.clone()),
        ("POST", "/internal/engine/runner") => {
            shared.lock().unwrap().runner_actions.push(body);
            reply(200, json!({"ok": true, "done": true}))
        }
        ("POST", "/internal/engine/watchdogs") => {
            shared.lock().unwrap().watchdog_views.push(body);
            reply(200, json!({"ok": true}))
        }
        ("GET", "/internal/engine/status-parts") => {
            let mut b = shared.lock().unwrap();
            let kind = q.get("for").cloned().unwrap_or_default();
            b.parts_asked.push(kind.clone());
            match b.parts.get(&kind).cloned() {
                Some(v) => reply(200, v),
                None => reply(400, json!({"detail": "for is status, bootstrap or summary"})),
            }
        }
        ("GET", "/internal/engine/pipelines") => reply(200, json!({"pipelines": shared.lock().unwrap().pipelines.clone()})),
        ("POST", "/internal/engine/upload-folder") => {
            let mut b = shared.lock().unwrap();
            b.folders.push(body["folder"].as_str().unwrap_or("").to_string());
            match b.folder_refusal.clone() {
                Some(reason) => reply(200, json!({"ok": false, "reason": reason})),
                None => reply(200, json!({"ok": true})),
            }
        }
        ("POST", "/internal/engine/release") => {
            shared.lock().unwrap().released.push(body);
            reply(200, json!({"ok": true, "released": true}))
        }
        ("POST", "/internal/engine/run") => {
            let mut b = shared.lock().unwrap();
            b.runs.push(job.clone());
            push_event(&mut b, &job, json!({"event": "slots_taken", "isolated": false}));
            reply(200, json!({"started": true}))
        }
        ("POST", "/internal/engine/advance") => {
            let mut b = shared.lock().unwrap();
            b.advances.push((job.clone(), q.get("step").cloned().unwrap_or_default()));
            match q.get("step").map(String::as_str) {
                Some("go") if b.hold_runs => {}
                Some("go") => push_event(&mut b, &job, json!({"event": "outcome", "kind": "returned"})),
                Some("settled") => {
                    push_event(&mut b, &job, json!({"event": "drained", "drained": true}));
                    push_event(&mut b, &job, json!({"event": "done"}));
                }
                _ => {}
            }
            reply(200, json!({"ok": true}))
        }
        ("GET", "/internal/engine/events") => {
            let after: usize = q.get("after").and_then(|a| a.parse().ok()).unwrap_or(0);
            shared.lock().unwrap().events_after.push(after);
            for _ in 0..10 {
                let found = {
                    let b = shared.lock().unwrap();
                    let known = b.events.contains_key(&job);
                    let out: Vec<Value> = b.events.get(&job).map(|l| l[after.min(l.len())..].to_vec()).unwrap_or_default();
                    (!out.is_empty() || !known).then(|| json!({"known": known, "events": out}))
                };
                if let Some(v) = found {
                    return Ok(reply(200, v));
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            reply(200, json!({"known": true, "events": []}))
        }
        ("POST", "/internal/engine/control") => {
            let mut b = shared.lock().unwrap();
            if body["abort"] == json!(true) {
                if let Some(ended) = body["job_id"].as_str().map(str::to_string) {
                    push_event(&mut b, &ended, json!({"event": "outcome", "kind": "shutdown"}));
                    push_event(&mut b, &ended, json!({"event": "done"}));
                }
            }
            b.controls.push(body);
            reply(200, json!({"paused_all": false, "running": []}))
        }
        ("GET", "/internal/engine/watch") => reply(200, json!({"events": [], "last": 0, "missed": false, "pipelines": [], "processes": {}, "children": {}, "telegram": null})),
        _ => reply(404, json!({"detail": "Not Found"})),
    })
}

async fn backend(shared: Shared) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { return };
            let shared = shared.clone();
            tokio::spawn(async move {
                let service = service_fn(move |req| handler(shared.clone(), req));
                let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), service).await;
            });
        }
    });
    addr
}

fn proxy_to(upstream: SocketAddr) -> Arc<Proxy> {
    Proxy::new(&Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        upstream,
        upstream_plain: true,
        dist: PathBuf::from("."),
        cert: None,
        key: None,
        proxy_key: KEY.into(),
        print_ready: false,
        limits: Limits::default(),
        db: None,
        native_routes: Vec::new(),
        launch_secret: None,
        session_touch_interval: Duration::from_secs(300),
        rust_jobs: true,
    })
}

fn database() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let c = Connection::open(&path).unwrap();
    ax_db::schema::create_fresh(&c).unwrap();
    ax_jobs::execution::ensure_tables(&c).unwrap();
    (dir, path)
}

fn status(path: &PathBuf, job_id: &str) -> String {
    Connection::open(path).unwrap().query_row("SELECT status FROM jobs WHERE id=?", [job_id], |r| r.get(0)).unwrap()
}

async fn until(what: &str, f: impl Fn() -> bool) {
    for _ in 0..300 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {what}");
}

fn claimed(path: &std::path::Path) -> Value {
    json!({"claimed": true, "launch_id": "launch-t", "db_path": path.to_string_lossy(), "temp_roots": []})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_front_door_runs_the_jobs_the_backend_hands_it() {
    let (_dir, path) = database();
    let shared: Shared = Arc::default();
    shared.lock().unwrap().claim = Some(claimed(&path));
    shared.lock().unwrap().runner = json!({"last_job_id": null, "running": false, "error": null, "finished": false, "snapshot": null});
    shared.lock().unwrap().refuse_logs = 2; // the first line is refused twice and taken the third time
    let proxy = proxy_to(backend(shared.clone()).await);
    let running = RustJobs::start(proxy, ManagerConfig::default()).await.expect("the manager runs here");

    // a job the backend created and submitted runs through the engine's conversation to its end
    let c = Connection::open(&path).unwrap();
    let job = jobs::create_job(&c, "METADATA_SYNC", &NewJob::default()).unwrap();
    let other = jobs::create_job(&c, "TELEGRAM_TRANSFER", &NewJob::default()).unwrap();
    c.execute("UPDATE jobs SET status='PAUSED' WHERE id=?", [&other]).unwrap();
    shared.lock().unwrap().requests.push(json!({"id": 1, "op": "submit", "job_id": job, "wait": false}));
    until("the job completes", || status(&path, &job) == "COMPLETED").await;
    until("the run ends", || shared.lock().unwrap().advances.len() == 2).await;
    assert_eq!(shared.lock().unwrap().runs, vec![job.clone()]);
    assert_eq!(shared.lock().unwrap().advances, vec![(job.clone(), "go".to_string()), (job.clone(), "settled".to_string())]);
    assert!(shared.lock().unwrap().events_after.iter().any(|a| *a > 0), "the run's events are read on from the last one seen");
    until("its lines reach the backend's log", || shared.lock().unwrap().logs.iter().any(|l| l["job_id"] == json!(job))).await;

    // what a caller waits for is answered; a refusal carries Python's message; an unknown request is refused
    {
        let mut b = shared.lock().unwrap();
        b.requests.push(json!({"id": 2, "op": "resume_job", "job_id": other, "wait": true}));
        b.requests.push(json!({"id": 3, "op": "cancel", "job_id": "nobody", "wait": true}));
        b.requests.push(json!({"id": 4, "op": "jump", "wait": true}));
        b.requests.push(json!({"id": 5, "op": "set_paused", "paused": true, "wait": false}));
    }
    until("three answers", || shared.lock().unwrap().answers.len() == 3).await;
    let answers = shared.lock().unwrap().answers.clone();
    assert_eq!(answers[0], json!({"id": 2, "ok": true, "value": "QUEUED"}));
    assert_eq!(answers[1], json!({"id": 3, "ok": false, "error": "Job not found"}));
    assert_eq!(answers[2]["ok"], json!(false));
    assert!(answers[2]["error"].as_str().unwrap().contains("jump"), "{answers:?}");
    // the resumed Telegram transfer job's runner is resumed on the backend, if it is the runner's
    until("the runner's resume", || shared.lock().unwrap().runner_actions.iter().any(|a| a["action"] == "resume")).await;
    assert_eq!(shared.lock().unwrap().runner_actions[0], json!({"action": "resume", "job_id": other}));
    until("pause all pushed", || shared.lock().unwrap().controls.iter().any(|c| c["paused_all"] == json!(true))).await;

    // a Telegram Transfer job whose runner finished is settled from the runner's state, as the backend reports it
    let transfer = jobs::create_job(&c, "TELEGRAM_TRANSFER", &NewJob::default()).unwrap();
    c.execute("UPDATE jobs SET status='RUNNING' WHERE id=?", [&transfer]).unwrap();
    shared.lock().unwrap().runner = json!({"last_job_id": transfer, "running": false, "error": null, "finished": true, "snapshot": {"job_id": transfer}});
    until("the transfer job settled from its runner", || status(&path, &transfer) == "COMPLETED").await;

    // a backend that started again numbers its requests from 1: they are read from the start
    let third = jobs::create_job(&c, "METADATA_SYNC", &NewJob::default()).unwrap();
    c.execute("UPDATE jobs SET status='PAUSED' WHERE id=?", [&third]).unwrap();
    shared.lock().unwrap().requests = vec![json!({"id": 1, "op": "resume_job", "job_id": third, "wait": true})];
    until("the restarted backend's request answered", || shared.lock().unwrap().answers.len() == 4).await;
    assert_eq!(shared.lock().unwrap().answers[3], json!({"id": 1, "ok": true, "value": "QUEUED"}));

    running.stop().await;
    let b = shared.lock().unwrap();
    assert_eq!(b.logs.iter().filter(|l| l["event"] == "recovery.clean_shutdown").count(), 1, "each line reached the log once");
    assert_eq!(b.answers.len(), 4, "each request was done once");
    assert_eq!(b.runner_actions.last(), Some(&json!({"action": "stop", "job_id": null})), "the runner is stopped if it runs");
    assert!(b.logs.iter().any(|l| l["event"] == "recovery.clean_shutdown"), "the stop's last line reached the log before the stop returned");
    let marker: String = Connection::open(&path).unwrap().query_row("SELECT value FROM settings WHERE key='recovery.clean_shutdown'", [], |r| r.get(0)).unwrap();
    assert!(marker.contains("launch-t"), "{marker}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_backends_exit_stops_the_manager_while_the_backend_still_serves() {
    let (_dir, path) = database();
    let shared: Shared = Arc::default();
    shared.lock().unwrap().claim = Some(claimed(&path));
    shared.lock().unwrap().runner = json!({"last_job_id": null, "running": false, "error": null, "finished": false, "snapshot": null});
    let proxy = proxy_to(backend(shared.clone()).await);
    let running = RustJobs::start(proxy, ManagerConfig::default()).await.expect("the manager runs here");
    let c = Connection::open(&path).unwrap();
    let job = jobs::create_job(&c, "METADATA_SYNC", &NewJob::default()).unwrap();
    // a run that never ends by itself: the stop ends it on the backend
    shared.lock().unwrap().hold_runs = true;
    shared.lock().unwrap().requests.push(json!({"id": 1, "op": "submit", "job_id": job, "wait": false}));
    until("the run starts", || shared.lock().unwrap().runs.len() == 1).await;

    // the backend is about to exit: it asks the manager to stop, and waits for the answer
    shared.lock().unwrap().requests.push(json!({"id": 2, "op": "stop", "wait": true}));
    until("the stop answered", || shared.lock().unwrap().answers.len() == 1).await;
    {
        let b = shared.lock().unwrap();
        assert_eq!(b.answers[0], json!({"id": 2, "ok": true, "value": null}));
        assert!(b.controls.iter().any(|c| c["job_id"] == json!(job) && c["abort"] == json!(true)), "the run was ended on the backend: {:?}", b.controls);
        assert!(b.logs.iter().any(|l| l["event"] == "recovery.clean_shutdown"), "what it had to say was sent before the answer");
    }
    assert!(running.manager.stopped());
    let marker: String = c.query_row("SELECT value FROM settings WHERE key='recovery.clean_shutdown'", [], |r| r.get(0)).unwrap();
    assert!(marker.contains("launch-t"), "{marker}");

    // the requests are no longer read: a later one is not done; and the watchdog's view is no longer sent
    shared.lock().unwrap().requests.push(json!({"id": 3, "op": "set_paused", "paused": true, "wait": true}));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let views = shared.lock().unwrap().watchdog_views.len();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(shared.lock().unwrap().answers.len(), 1);
    assert_eq!(shared.lock().unwrap().watchdog_views.len(), views, "a stopped manager's view is not sent");
    // the front door's own exit after it does not stop the manager a second time
    running.stop().await;
    assert_eq!(shared.lock().unwrap().logs.iter().filter(|l| l["event"] == "recovery.clean_shutdown").count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backend_that_keeps_the_jobs_is_left_to_run_them() {
    let (_dir, path) = database();
    // started without the switch: the engine routes are not there, and that is known at once (not asked again while the backend starts)
    let shared: Shared = Arc::default();
    let proxy = proxy_to(backend(shared.clone()).await);
    let err = proxy.internal_call(hyper::Method::POST, "/internal/engine/claim", None, false).await.unwrap_err();
    assert!(err.contains("404") && err.contains("Not Found"), "{err}");
    let t = std::time::Instant::now();
    assert!(RustJobs::start(proxy, ManagerConfig::default()).await.is_none());
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    // it already runs them: the claim came too late
    shared.lock().unwrap().claim = Some(json!({"claimed": false, "reason": "too late"}));
    let proxy = proxy_to(backend(shared.clone()).await);
    assert!(RustJobs::start(proxy, ManagerConfig::default()).await.is_none());
    assert!(shared.lock().unwrap().released.is_empty(), "nothing to give back");
    // a manager that cannot open the database gives the jobs back
    shared.lock().unwrap().claim = Some(claimed(&path.with_file_name("missing").join("archive.db")));
    let proxy = proxy_to(backend(shared.clone()).await);
    assert!(RustJobs::start(proxy, ManagerConfig::default()).await.is_none());
    let released = shared.lock().unwrap().released.clone();
    assert_eq!(released.len(), 1, "{released:?}");
    assert!(released[0]["reason"].as_str().is_some_and(|r| r.contains("missing")), "{released:?}");
}

/// One request to the front door, its status, headers and body.
async fn send(addr: SocketAddr, method: &str, path: &str, extra: &str, body: &str) -> (u16, HashMap<String, String>, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, rest) = text.split_once("\r\n\r\n").unwrap();
    let mut lines = head.lines();
    let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
    let headers = lines.filter_map(|l| l.split_once(": ")).map(|(k, v)| (k.to_ascii_lowercase(), v.to_string())).collect();
    (status, headers, rest.to_string())
}

const SIGNED_IN: &str = "Cookie: session=tok\r\n";

/// The front door over the fake backend and a database with a session, running the jobs when the backend gives them.
async fn door(shared: Shared, path: &std::path::Path) -> (SocketAddr, tokio::sync::oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let far = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() + 86_400.0;
    Connection::open(path)
        .unwrap()
        .execute("INSERT INTO web_sessions VALUES (?1,'admin',?2)", (ax_db::sessions::token_hash("tok"), far))
        .unwrap();
    let upstream = backend(shared).await;
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let dist = std::env::temp_dir();
    let cfg = Arc::new(Config {
        listen: addr,
        upstream,
        upstream_plain: true,
        dist,
        cert: None,
        key: None,
        proxy_key: KEY.into(),
        print_ready: false,
        limits: Limits::default(),
        db: Some(path.to_path_buf()),
        native_routes: vec!["photos_channels".into()],
        launch_secret: None,
        session_touch_interval: Duration::from_secs(300),
        rust_jobs: true,
    });
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let served = tokio::spawn(async move {
        let _ = ax_server::server::serve(l, cfg, async move {
            let _ = rx.await;
        })
        .await;
    });
    (addr, tx, served)
}

fn row(path: &PathBuf, job_type: &str, status: &str) -> String {
    let c = Connection::open(path).unwrap();
    let id = jobs::create_job(&c, job_type, &NewJob::default()).unwrap();
    c.execute("UPDATE jobs SET status=? WHERE id=?", [status, &id]).unwrap();
    id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_front_door_answers_the_job_controls_from_the_manager_it_runs() {
    let (_dir, path) = database();
    let shared: Shared = Arc::default();
    {
        let mut b = shared.lock().unwrap();
        b.claim = Some(claimed(&path));
        b.runner = json!({"last_job_id": null, "running": false, "error": null, "finished": false, "snapshot": null});
        b.pipelines = json!([{"job_id": "p", "stage": "match"}]);
    }
    let (addr, stop, served) = door(shared.clone(), &path).await;
    // the claim is taken beside the first requests: wait until the routes are answered here
    for _ in 0..200 {
        if send(addr, "GET", "/api/jobs/recovery", SIGNED_IN, "").await.1.get("x-served-by").map(String::as_str) == Some("rust") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // signed out, and a write from another site, are refused as Python refuses them
    let (st, h, body) = send(addr, "POST", "/api/jobs/x/pause", "", "").await;
    assert_eq!((st, h["x-served-by"].as_str(), body.as_str()), (401, "rust", r#"{"detail":"Authentication required"}"#));
    let (st, _, body) = send(addr, "POST", "/api/jobs", &format!("{SIGNED_IN}Origin: http://elsewhere.example\r\n"), "{}").await;
    assert_eq!((st, body.as_str()), (403, r#"{"detail":"Cross-origin mutation rejected"}"#));

    // the recovery state is the manager's launch's, the pipelines the backend's
    let (st, h, body) = send(addr, "GET", "/api/jobs/recovery", SIGNED_IN, "").await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!((st, h["x-served-by"].as_str(), v["recovery"]["launch_id"].as_str()), (200, "rust", Some("launch-t")), "{body}");
    assert!(v["recovery"]["events"].is_array() && v["recovery"]["interrupted"] == json!(0), "{body}");
    let (st, _, body) = send(addr, "GET", "/api/jobs/pipelines", SIGNED_IN, "").await;
    assert_eq!((st, serde_json::from_str::<Value>(&body).unwrap()), (200, json!({"ok": true, "pipelines": [{"job_id": "p", "stage": "match"}]})));

    // a new job is created, submitted to the manager and run
    let (st, _, body) = send(addr, "POST", "/api/jobs", SIGNED_IN, r#"{"job_type": "METADATA_SYNC", "priority": "70", "depends_on": ""}"#).await;
    assert_eq!(st, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"].as_str().unwrap().to_string();
    until("the new job completes", || status(&path, &id) == "COMPLETED").await;
    // an upload folder is asked of the backend, and its refusal is the answer
    shared.lock().unwrap().folder_refusal = Some("This folder overlaps the Content Automation download folder.".into());
    let (st, _, body) = send(addr, "POST", "/api/jobs", SIGNED_IN, r#"{"job_type": "UPLOAD_LOCAL", "detail": "{\"folder\": \" /in \"}"}"#).await;
    assert_eq!((st, body.as_str()), (409, r#"{"detail":"This folder overlaps the Content Automation download folder."}"#));
    assert_eq!(shared.lock().unwrap().folders, vec!["/in".to_string()]);
    // a new job waits for the jobs it names
    let first = row(&path, "BACKUP_CREATE", "COMPLETED");
    let (st, _, body) = send(addr, "POST", "/api/jobs", SIGNED_IN, &format!(r#"{{"job_type": "METADATA_SYNC", "depends_on": "{first}, "}}"#)).await;
    assert_eq!(st, 200, "{body}");
    let after = serde_json::from_str::<Value>(&body).unwrap()["id"].as_str().unwrap().to_string();
    let dep: String = Connection::open(&path).unwrap().query_row("SELECT depends_on_job_id FROM job_dependencies WHERE job_id=?", [&after], |r| r.get(0)).unwrap();
    assert_eq!(dep, first);
    // a backend that cannot say whether a folder may be read is a 500, and no job is made
    let made = || Connection::open(&path).unwrap().query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get::<_, i64>(0)).unwrap();
    let before = made();
    shared.lock().unwrap().failing = vec!["/internal/engine/upload-folder", "/internal/engine/pipelines"];
    let (st, _, _) = send(addr, "POST", "/api/jobs", SIGNED_IN, r#"{"job_type": "UPLOAD_LOCAL", "detail": "{\"folder\": \"/in\"}"}"#).await;
    assert_eq!((st, made()), (500, before));
    let (st, _, body) = send(addr, "GET", "/api/jobs/pipelines", SIGNED_IN, "").await;
    assert_eq!((st, body.as_str()), (500, "Internal Server Error"));
    shared.lock().unwrap().failing.clear();
    // a body that is not JSON is the 500 an exception is
    let (st, h, body) = send(addr, "POST", "/api/jobs", SIGNED_IN, "{").await;
    assert_eq!((st, h["content-type"].as_str(), body.as_str()), (500, "text/plain; charset=utf-8", "Internal Server Error"));

    // a failed job is queued again, run, and its retry is in the journal under this launch
    let failed = row(&path, "METADATA_SYNC", "FAILED");
    let (st, _, body) = send(addr, "POST", &format!("/api/jobs/{failed}/retry"), SIGNED_IN, "").await;
    assert_eq!((st, body.as_str()), (200, r#"{"ok":true,"status":"QUEUED"}"#));
    until("the retried job completes", || status(&path, &failed) == "COMPLETED").await;
    let launch: String = Connection::open(&path)
        .unwrap()
        .query_row("SELECT launch_id FROM job_journal WHERE job_id=? AND event_type='RETRY_QUEUED'", [&failed], |r| r.get(0))
        .unwrap();
    assert_eq!(launch, "launch-t");

    // a retried maintenance job lifts the operator's stop of that kind of maintenance
    let c = Connection::open(&path).unwrap();
    c.execute("INSERT INTO settings(key,value) VALUES('maintenance.operator_suppressed.ASSET_PREFETCH','{\"suppressed\": true}')", []).unwrap();
    let prefetch = row(&path, "ASSET_PREFETCH", "CANCELLED");
    let (st, _, _) = send(addr, "POST", &format!("/api/jobs/{prefetch}/retry"), SIGNED_IN, "").await;
    assert_eq!(st, 200);
    let kept: String = c.query_row("SELECT value FROM settings WHERE key='maintenance.operator_suppressed.ASSET_PREFETCH'", [], |r| r.get(0)).unwrap();
    assert!(kept.contains("\"suppressed\": false") && kept.contains("Operator explicitly retried maintenance"), "{kept}");

    // a paused job is resumed by the manager; a job that is not there is not found; one that cannot pause says why
    let paused = row(&path, "METADATA_SYNC", "PAUSED");
    let (st, _, body) = send(addr, "POST", &format!("/api/jobs/{paused}/resume"), SIGNED_IN, "").await;
    assert_eq!((st, body.as_str()), (200, r#"{"ok":true,"status":"QUEUED"}"#));
    until("the resumed job completes", || status(&path, &paused) == "COMPLETED").await;
    let (st, _, body) = send(addr, "POST", "/api/jobs/nobody/cancel", SIGNED_IN, "").await;
    assert_eq!((st, body.as_str()), (404, r#"{"detail":"Job not found"}"#));
    let other = row(&path, "BACKUP_RESTORE", "QUEUED");
    let (st, _, body) = send(addr, "POST", &format!("/api/jobs/{other}/pause"), SIGNED_IN, "").await;
    assert_eq!((st, body.as_str()), (409, r#"{"detail":"This job type does not support pause/resume controls"}"#));

    // a stop of a job the Media Manager runner is not running leaves it be: on the job, but stopped; or running another
    let idle = row(&path, "MEDIA_MANAGER", "INTERRUPTED");
    shared.lock().unwrap().runner = json!({"last_job_id": idle, "running": false, "error": null, "finished": false, "snapshot": {"job_id": idle, "running": false}});
    let (st, _, _) = send(addr, "POST", &format!("/api/jobs/{idle}/cancel"), SIGNED_IN, "").await;
    assert_eq!(st, 200);
    let earlier = row(&path, "MEDIA_MANAGER", "INTERRUPTED");
    let now_on = row(&path, "MEDIA_MANAGER", "INTERRUPTED");
    shared.lock().unwrap().runner = json!({"last_job_id": earlier, "running": true, "error": null, "finished": false, "snapshot": {"job_id": now_on, "running": true}});
    let (st, _, _) = send(addr, "POST", &format!("/api/jobs/{earlier}/cancel"), SIGNED_IN, "").await;
    assert_eq!(st, 200);
    assert!(!shared.lock().unwrap().runner_actions.iter().any(|a| a["job_id"] == json!(idle) || a["job_id"] == json!(earlier)), "the runner was left be");
    // a stop of the job the Media Manager runner is on stops the runner too
    let managed = now_on;
    let (st, _, body) = send(addr, "POST", &format!("/api/jobs/{managed}/cancel"), SIGNED_IN, "").await;
    assert_eq!((st, body.as_str()), (200, r#"{"ok":true,"status":"CANCELLED","stopping":false}"#));
    assert_eq!(status(&path, &managed), "CANCELLED");
    until("the runner's stop", || shared.lock().unwrap().runner_actions.iter().any(|a| *a == json!({"action": "stop", "job_id": managed}))).await;

    stop.send(()).unwrap();
    served.await.unwrap();
    assert!(shared.lock().unwrap().logs.iter().any(|l| l["event"] == "recovery.clean_shutdown"), "the manager stopped with the front door");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_job_controls_stay_the_backends_while_it_runs_the_jobs() {
    let (_dir, path) = database();
    let shared: Shared = Arc::default(); // started without the switch: no claim
    let (addr, stop, served) = door(shared, &path).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (_, h, _) = send(addr, "POST", "/api/jobs/x/pause", SIGNED_IN, "").await;
    assert_eq!(h["x-served-by"], "python");
    let (_, h, _) = send(addr, "GET", "/api/jobs/recovery", SIGNED_IN, "").await;
    assert_eq!(h["x-served-by"], "python");
    stop.send(()).unwrap();
    served.await.unwrap();
}

/// What the backend knows of the status, in the mode `mode`.
fn status_parts(mode: &str) -> Value {
    json!({
        "content_mode": mode, "governor": {"download_flood_wait_remaining": 0, "download_floodwaits_by_channel": {}},
        "telegram_performance": {"rtt": 1}, "playback_row": null,
        "channel_scans": [{"channel_id": "5", "title": "A channel", "floodwaits": 1}], "dashboard_stats": {"videos": 3},
        "events": [{"ts": "t", "event": "media.found", "component": "scan", "message": "Found a file"}],
        "data_versions": {"videos": 1}, "content_automation": {"items": [{"title": "x"}], "count": 1}, "resource_registry": {"rows": 0},
        "orchestration": {"queue_depth": 99, "running": 99, "lane_drain": true, "expired_leases": 0}, "resource_leases": [],
        "execution_lanes": {"metadata": 1}, "background_priority": {"active_stage": null, "queued_stages": [], "stage_order": {}},
        "enricher": [2, 3, 4], "telethon_available": true, "telegram_connected": false, "telegram_status": "Offline", "app_version": "9.9.9",
    })
}

fn set_mode(path: &PathBuf, mode: &str) {
    Connection::open(path)
        .unwrap()
        .execute("INSERT INTO settings(key,value) VALUES('content_mode',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [format!("\"{mode}\"")])
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_front_door_answers_the_status_from_the_manager_it_runs() {
    let (_dir, path) = database();
    set_mode(&path, "nsfw");
    let shared: Shared = Arc::default();
    {
        let mut b = shared.lock().unwrap();
        b.claim = Some(claimed(&path));
        b.runner = json!({"last_job_id": null, "running": false, "error": null, "finished": false, "snapshot": null});
        b.parts.insert("status".into(), status_parts("nsfw"));
        let mut summary = json!({
            "content_mode": "nsfw", "governor": {}, "telegram_performance": null, "playback_row": null,
            "observability": {"recent": [{"message": "a line"}], "recent_errors": [], "counts": {"errors": 0}},
            "ignored_errors": [{"where": "x", "message": "a path"}], "metadata_assets": {}, "telegram_transfer": {}, "content_automation_area": {},
            "diagnostic_health": {"ok": true},
        });
        b.parts.insert("summary".into(), summary.take());
        let mut boot = status_parts("nsfw");
        let o = boot.as_object_mut().unwrap();
        o.insert("library_channels".into(), json!([{"title": "A channel", "video_count": 3}]));
        o.insert("preflight".into(), json!({"ffmpeg": true}));
        o.insert("telegram_config".into(), json!({"api_id": 12, "api_hash": "hash-for-a-test", "phone": "+1"}));
        o.insert("telegram_has_client".into(), json!(true));
        let settings = json!({
            "stashdb_api_key": null, "tpdb_api_token": null, "tpdb_token": "abcdefghijkl", "ta_autoplay": "0", "ta_autonext": "1",
            "ta_autonext_mode": "context", "ax_theme_mode": "auto-time", "ax_theme_preset": "nord", "ax_grid_density": "dense",
            "ta_live_seek_preview": "1", "ta_hover_trailers": "1", "ta_pages_sfw": "/photos,/nowhere", "ta_pages_nsfw": "",
            "ta_resume_prompt": "1", "ta_partial_cache_prompt": "0", "web_username": "admin",
        });
        o.insert("settings".into(), settings);
        o.insert("send_settings".into(), json!({"mode": "copy"}));
        o.insert("is_default_login".into(), json!(false));
        o.insert("automation_config".into(), json!({"enabled": false}));
        b.parts.insert("bootstrap".into(), boot);
    }
    let queued = row(&path, "METADATA_SYNC", "QUEUED");
    let (addr, stop, served) = door(shared.clone(), &path).await;
    for _ in 0..200 {
        if send(addr, "GET", "/api/watchdogs", SIGNED_IN, "").await.1.get("x-served-by").map(String::as_str) == Some("rust") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // signed out is refused as Python refuses it
    let (st, h, body) = send(addr, "GET", "/api/status", "", "").await;
    assert_eq!((st, h["x-served-by"].as_str(), body.as_str()), (401, "rust", r#"{"detail":"Authentication required"}"#));

    // the watchdogs are the manager's, and ask nothing of the backend
    let (st, h, body) = send(addr, "GET", "/api/watchdogs", SIGNED_IN, "").await;
    let wd: Value = serde_json::from_str(&body).unwrap();
    assert_eq!((st, h["x-served-by"].as_str()), (200, "rust"));
    assert!(wd.get("overall").is_some() && wd["jobs"].is_array(), "{wd}");
    assert!(shared.lock().unwrap().parts_asked.is_empty(), "the watchdogs read nothing of the backend");

    // the status: the jobs, the pause, the queue and the watchdogs here; the rest the backend's
    let (st, h, body) = send(addr, "GET", "/api/status", SIGNED_IN, "").await;
    assert_eq!((st, h["x-served-by"].as_str(), h["cache-control"].as_str()), (200, "rust", "no-store"));
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["paused"], false);
    assert_eq!(v["version"], "9.9.9");
    assert_eq!(v["stats"], json!({"videos": 3}));
    assert_eq!(v["jobs"].as_array().unwrap().iter().map(|j| j["id"].clone()).collect::<Vec<_>>(), vec![json!(queued)]);
    assert_eq!(v["events"][0]["message"], "Found a file", "NSFW shows the events");
    assert_eq!(v["watchdogs"]["overall"], wd["overall"]);
    let orch = &v["job_orchestration"];
    assert_eq!((orch["running"].clone(), orch["lane_drain"].clone(), orch["expired_leases"].clone()), (json!(0), json!(false), json!(0)), "{orch}");
    assert!(orch["queue_depth"].as_u64().unwrap() <= 1, "the manager's queue, not the backend's: {orch}");
    assert_eq!(v["background_pipeline"]["catalogue_pending"], 2);
    assert!(body.starts_with(r#"{"background_pipeline":{"#), "Python's sorted keys: {}", &body[..60]);

    // one answer is shared for a second
    let asked = shared.lock().unwrap().parts_asked.len();
    let (_, _, again) = send(addr, "GET", "/api/status", SIGNED_IN, "").await;
    assert_eq!((again, shared.lock().unwrap().parts_asked.len()), (body.clone(), asked));

    // the mode changed between the two reads: the answer is the SFW one, with none of the free text (the backend's parts are NSFW's)
    set_mode(&path, "sfw");
    let c = Connection::open(&path).unwrap();
    c.execute("INSERT INTO channels(telegram_id, title, content_rating, updated_at) VALUES (1777777777, 'Family', 'sfw', 'now')", []).unwrap();
    let family = jobs::create_job(&c, "METADATA_SYNC", &NewJob { source: "1777777777".into(), ..NewJob::default() }).unwrap();
    {
        let mut b = shared.lock().unwrap();
        b.parts.get_mut("status").unwrap()["playback_row"] = json!({"id": "playback", "item": "Adult.mp4", "playback": {"title": "Adult.mp4", "state": "PLAYING"}});
    }
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let (st, _, body) = send(addr, "GET", "/api/status", SIGNED_IN, "").await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!((st, v["events"].clone(), v["channel_scans"].clone(), v["content_automation"]["items"].clone()), (200, json!([]), json!([]), json!([])));
    assert_eq!((v["jobs"][0]["item"].clone(), v["jobs"][0]["playback"]["title"].clone()), (json!(""), json!("")), "the open video's name is not shown");
    assert!(v["jobs"].as_array().unwrap().iter().any(|j| j["id"] == json!(family)), "a job of an SFW channel is SFW's: {}", v["jobs"]);
    assert!(!body.contains("Adult.mp4"));

    // a part the backend did not send is a 500, not a guess
    shared.lock().unwrap().parts.get_mut("status").unwrap().as_object_mut().unwrap().remove("dashboard_stats");
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(send(addr, "GET", "/api/status", SIGNED_IN, "").await.0, 500);
    shared.lock().unwrap().parts.insert("status".into(), status_parts("nsfw"));

    // a backend that cannot answer is a 500, as an exception in Python; the watchdogs are still answered
    shared.lock().unwrap().failing = vec!["/internal/engine/status-parts"];
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let (st, _, body) = send(addr, "GET", "/api/status", SIGNED_IN, "").await;
    assert_eq!((st, body.as_str()), (500, "Internal Server Error"));
    assert_eq!(send(addr, "GET", "/api/watchdogs", SIGNED_IN, "").await.0, 200);
    shared.lock().unwrap().failing.clear();

    // the bootstrap: the status, and the settings the app starts with
    set_mode(&path, "sfw");
    shared.lock().unwrap().parts.get_mut("bootstrap").unwrap()["content_mode"] = json!("sfw");
    let (st, h, body) = send(addr, "GET", "/api/bootstrap", SIGNED_IN, "").await;
    assert_eq!((st, h["x-served-by"].as_str()), (200, "rust"), "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["channels"], json!([{"title": "A channel", "video_count": 3}]));
    assert_eq!(v["settings"]["telegram"]["api_hash_masked"], "hash…test");
    assert_eq!(v["settings"]["telegram"]["api_verified"], true);
    assert_eq!(v["settings"]["metadata"]["tpdb_token"], "abcd…ijkl");
    let exp = &v["settings"]["experience"];
    assert_eq!(
        (exp["autoplay"].clone(), exp["theme_mode"].clone(), exp["grid_density"].clone(), exp["pages_sfw"].clone()),
        (json!(false), json!("system"), json!("default"), json!(["/photos"]))
    );
    assert_eq!(v["status"]["events"], json!([]), "SFW");

    // a setting the backend did not send is a 500, not a guess
    shared.lock().unwrap().parts.get_mut("bootstrap").unwrap()["settings"].as_object_mut().unwrap().remove("ta_autoplay");
    assert_eq!(send(addr, "GET", "/api/bootstrap", SIGNED_IN, "").await.0, 500);

    // the summary, in SFW (the backend read SFW, this side NSFW): the manager's watchdogs and jobs; the ledger's text is gone
    set_mode(&path, "nsfw");
    shared.lock().unwrap().parts.get_mut("summary").unwrap()["content_mode"] = json!("sfw");
    let (st, h, body) = send(addr, "GET", "/api/diagnostics/summary", SIGNED_IN, "").await;
    assert_eq!((st, h["x-served-by"].as_str()), (200, "rust"), "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!((v["recent"].clone(), v["ignored_errors"][0]["message"].clone(), v["counts"].clone()), (json!([]), json!(""), json!({"errors": 0})));
    assert_eq!(v["watchdogs"]["overall"], wd["overall"]);
    assert!(v["active_jobs"].is_array() && v["diagnostic_health"] == json!({"ok": true}), "{v}");

    // the other diagnostics routes stay the backend's
    let (_, h, _) = send(addr, "GET", "/api/diagnostics/ignored-errors", SIGNED_IN, "").await;
    assert_eq!(h["x-served-by"], "python");

    // the backend is sent the watchdog's view, for what reads its own watchdog (a job's page, the runtime snapshot)
    until("a watchdog view", || shared.lock().unwrap().watchdog_views.len() >= 2).await;
    let sent = shared.lock().unwrap().watchdog_views.last().cloned().unwrap();
    assert!(sent["snapshot"]["jobs"].is_array() && sent["snapshot"].get("overall").is_some(), "{sent}");

    stop.send(()).unwrap();
    served.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_status_stays_the_backends_until_it_gives_the_jobs() {
    let (_dir, path) = database();
    let shared: Shared = Arc::default(); // started without the switch: no claim
    let (addr, stop, served) = door(shared.clone(), &path).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    for p in ["/api/status", "/api/bootstrap", "/api/watchdogs", "/api/diagnostics/summary"] {
        let (_, h, _) = send(addr, "GET", p, SIGNED_IN, "").await;
        assert_eq!(h["x-served-by"], "python", "{p}");
    }
    let (_, h, _) = send(addr, "GET", "/ws", &format!("{SIGNED_IN}{WS_HANDSHAKE}"), "").await;
    assert_eq!(h["x-served-by"], "python", "the live updates are the backend's while it runs the jobs");
    assert!(shared.lock().unwrap().parts_asked.is_empty());
    stop.send(()).unwrap();
    served.await.unwrap();
}

const WS_HANDSHAKE: &str = "Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"; // gitleaks:allow (RFC 6455's example nonce)

/// The live updates, as the page opens them: `/ws` with the session cookie.
async fn live(addr: SocketAddr) -> tokio_tungstenite::WebSocketStream<tokio::net::TcpStream> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut req = format!("ws://{addr}/ws").into_client_request().unwrap();
    req.headers_mut().insert("cookie", "session=tok".parse().unwrap());
    req.headers_mut().insert("origin", format!("http://{addr}").parse().unwrap());
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (ws, resp) = tokio_tungstenite::client_async(req, stream).await.expect("the handshake");
    assert_eq!(resp.headers()["x-served-by"], "rust");
    ws
}

/// The next status the live updates send, within `wait`.
async fn next_status(ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>, wait: Duration) -> Option<Value> {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;
    match tokio::time::timeout(wait, ws.next()).await {
        Ok(Some(Ok(Message::Text(t)))) => Some(serde_json::from_str(t.as_str()).unwrap()),
        Ok(other) => panic!("not a status: {other:?}"),
        Err(_) => None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_front_door_sends_the_live_updates_from_the_manager_it_runs() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;
    let (_dir, path) = database();
    set_mode(&path, "nsfw");
    let shared: Shared = Arc::default();
    {
        let mut b = shared.lock().unwrap();
        b.claim = Some(claimed(&path));
        b.runner = json!({"last_job_id": null, "running": false, "error": null, "finished": false, "snapshot": null});
        b.parts.insert("status".into(), status_parts("nsfw"));
    }
    let (addr, stop, served) = door(shared.clone(), &path).await;
    for _ in 0..200 {
        if send(addr, "GET", "/api/watchdogs", SIGNED_IN, "").await.1.get("x-served-by").map(String::as_str) == Some("rust") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // what Python would refuse goes on to it, to be refused and logged there: signed out, another site, a broken handshake
    for (extra, why) in [
        (WS_HANDSHAKE.to_string(), "signed out"),
        (format!("{SIGNED_IN}Origin: http://evil.test\r\n{WS_HANDSHAKE}"), "another site"),
        (format!("{SIGNED_IN}{}", WS_HANDSHAKE.replace("Version: 13", "Version: 8")), "an old protocol version"),
    ] {
        let (_, h, _) = send(addr, "GET", "/ws", &extra, "").await;
        assert_eq!(h["x-served-by"], "python", "{why}");
    }

    // the first status is what /api/status answers: the manager's pause, queue and runs
    let mut ws = live(addr).await;
    let first = next_status(&mut ws, Duration::from_secs(3)).await.expect("a status at once");
    let (_, _, body) = send(addr, "GET", "/api/status", SIGNED_IN, "").await;
    let route: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(first["paused"], false);
    assert_eq!(first["job_orchestration"]["queue_depth"], json!(0), "the manager's queue, not the backend's 99");
    assert_eq!(first["stats"], route["stats"]);
    assert_eq!(first.as_object().unwrap().keys().collect::<Vec<_>>(), route.as_object().unwrap().keys().collect::<Vec<_>>());
    assert!(!first["events"].as_array().unwrap().is_empty(), "NSFW: the events are shown");

    // nothing changed: nothing is sent until the heartbeat
    assert_eq!(next_status(&mut ws, Duration::from_millis(1200)).await, None, "an unchanged status is not sent again");

    // the backend asks the manager to pause all: the page hears it
    shared.lock().unwrap().requests.push(json!({"id": 1, "op": "set_paused", "paused": true, "wait": false}));
    let paused = next_status(&mut ws, Duration::from_secs(3)).await.expect("the pause sent");
    assert_eq!(paused["paused"], true);

    // the mode switched to SFW (both sides): the next status is SFW's
    set_mode(&path, "sfw");
    shared.lock().unwrap().parts.insert("status".into(), status_parts("sfw"));
    let sfw = next_status(&mut ws, Duration::from_secs(3)).await.expect("the SFW status");
    assert_eq!(sfw["events"], json!([]), "SFW: no event text");
    assert_eq!(sfw["channel_scans"], json!([]));

    // a status that cannot be made (the backend fails its parts) ends the connection as an error, as an exception in Python's loop
    shared.lock().unwrap().failing = vec!["/internal/engine/status-parts"];
    shared.lock().unwrap().requests.push(json!({"id": 9, "op": "set_paused", "paused": false, "wait": false}));
    let end = tokio::time::timeout(Duration::from_secs(3), ws.next()).await.expect("closed");
    match end {
        Some(Ok(Message::Close(Some(f)))) => assert_eq!(u16::from(f.code), 1011),
        other => panic!("{other:?}"),
    }
    shared.lock().unwrap().failing.clear();
    // the unpause may land a few statuses after the new connection's first (a busy machine, the whole workspace testing at once):
    // one of the next few shows it
    let mut ws = live(addr).await;
    let mut again = next_status(&mut ws, Duration::from_secs(3)).await.expect("a status again");
    for _ in 0..5 {
        if again["paused"] == false {
            break;
        }
        again = next_status(&mut ws, Duration::from_secs(3)).await.expect("the unpause sent");
    }
    assert_eq!(again["paused"], false);

    // signed out on another page: the connection ends as Python ends it
    Connection::open(&path).unwrap().execute("DELETE FROM web_sessions", []).unwrap();
    let end = tokio::time::timeout(Duration::from_secs(3), ws.next()).await.expect("closed");
    match end {
        Some(Ok(Message::Close(Some(f)))) => assert_eq!(u16::from(f.code), 4401),
        other => panic!("{other:?}"),
    }

    // the app is stopping: an open connection is closed as a restart, and the page connects again, to the backend
    Connection::open(&path)
        .unwrap()
        .execute("INSERT INTO web_sessions VALUES (?1,'admin',?2)", (ax_db::sessions::token_hash("tok"), 4_000_000_000.0))
        .unwrap();
    let mut ws = live(addr).await;
    assert!(next_status(&mut ws, Duration::from_secs(3)).await.is_some());
    // the backend's exit asks the manager to stop first (`stop_manager`), while the front door still runs
    shared.lock().unwrap().requests.push(json!({"id": 10, "op": "stop", "wait": true}));
    let end = tokio::time::timeout(Duration::from_secs(8), ws.next()).await.expect("closed");
    match end {
        Some(Ok(Message::Close(Some(f)))) => assert_eq!(u16::from(f.code), 1012),
        other => panic!("{other:?}"),
    }
    let (_, h, _) = send(addr, "GET", "/ws", &format!("{SIGNED_IN}{WS_HANDSHAKE}"), "").await;
    assert_eq!(h["x-served-by"], "python", "a stopped manager's live updates are the backend's again");
    stop.send(()).unwrap();
    served.await.unwrap();
}
