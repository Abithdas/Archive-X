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
            shared.lock().unwrap().controls.push(body);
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
