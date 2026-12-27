//! The running manager (`ax_jobs::manager`) end to end, over a real database and a simulated engine host that keeps the host's
//! conversation (`telegram_archive/jobs/engine_host.py`, recorded in `python_engine_cases.json`): a job goes from the queue through
//! its run to its end; what an engine raised is retried or failed; a stop, a pause and a skip reach the engine; a job paused before its
//! engine waits; a lost host leaves the job for recovery; the stop keeps an operator's Stop and writes the clean-shutdown marker.

use ax_db::jobs::{self, NewJob};
use ax_db::rusqlite::Connection;
use ax_jobs::controls::Effect;
use ax_jobs::execution;
use ax_jobs::lifecycle::Runner;
use ax_jobs::manager::{JobManager, LocalClock, ManagerConfig, Sink};
use ax_jobs::python_engine::{DriveConfig, EngineLink, Step};
use ax_jobs::recovery::{LogLine, TempRoots};
use ax_jobs::watchdog_supervisor::Settings;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

/// What a simulated engine does once it is told to go.
#[derive(Clone, Debug)]
enum Plan {
    Returns,
    Raises {
        type_name: &'static str,
        message: &'static str,
        input: bool,
    },
    /// Runs until it is stopped (outcome cancelled), skipped (skip cleared, then outcome skipped) or aborted (shutdown).
    Waits,
    /// Like `Waits`, but a skip only moves it to its next item (skip cleared, and it runs on).
    Items,
    /// Like `Waits`, but it does not hear a stop (only an abort ends it).
    Deaf,
    /// Hears neither a stop nor an abort.
    Stuck,
    Isolated {
        ok: bool,
    },
    /// The host forgets the run after its slots (a backend that restarted).
    Forgets,
}

#[derive(Default)]
struct HostRun {
    events: Vec<Value>,
    go: bool,
    settled: bool,
    ended: bool,
}

#[derive(Default)]
struct HostState {
    plans: BTreeMap<String, Plan>,
    runs: BTreeMap<String, HostRun>,
    /// Every control body, in order.
    controls: Vec<Value>,
    paused_all: bool,
    cancel: BTreeMap<String, bool>,
    pause: BTreeMap<String, bool>,
    /// Engine checkpoints passed by `Waits` runs.
    steps: BTreeMap<String, u32>,
    /// Runs started, per job.
    started: BTreeMap<String, u32>,
    /// The watchdog feed: its events, and the live state beside them.
    feed: Vec<Value>,
    processes: Map<String, Value>,
    missed: bool,
    feed_down: bool,
    watched: u32,
}

#[derive(Clone, Default)]
struct Host {
    state: Arc<Mutex<HostState>>,
    changed: Arc<Notify>,
}

impl Host {
    fn plan(&self, job_id: &str, plan: Plan) {
        self.state.lock().unwrap().plans.insert(job_id.into(), plan);
    }
    fn emit(run: &mut HostRun, event: &str, extra: Value) {
        let mut e = json!({"seq": run.events.len() + 1, "event": event});
        if let Value::Object(m) = extra {
            e.as_object_mut().unwrap().extend(m);
        }
        run.events.push(e);
    }
    fn outcome(run: &mut HostRun, kind: &str, extra: Value) {
        let mut e = json!({"kind": kind});
        e.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
        Self::emit(run, "outcome", e);
    }
    fn finish(run: &mut HostRun) {
        Self::emit(run, "drained", json!({"drained": true}));
        Self::emit(run, "done", json!({}));
        run.ended = true;
    }
    /// The engine's next moves, as the host's run makes them.
    fn tick(&self) {
        let mut s = self.state.lock().unwrap();
        let HostState { plans, runs, cancel, pause, paused_all, steps, .. } = &mut *s;
        for (jid, run) in runs.iter_mut() {
            if !run.go || run.ended {
                continue;
            }
            let has_outcome = run.events.iter().any(|e| e["event"] == "outcome");
            if !has_outcome {
                match plans.get(jid).cloned().unwrap_or(Plan::Returns) {
                    Plan::Returns => Self::outcome(run, "returned", json!({})),
                    Plan::Raises { type_name, message, input } => Self::outcome(
                        run,
                        "raised",
                        json!({"failure": {"type": type_name, "message": message, "is_timeout": false, "is_os_error": false, "is_input_error": input, "traceback": "Traceback"}, "pipeline": {}}),
                    ),
                    Plan::Isolated { ok } => {
                        if !run.events.iter().any(|e| e["event"] == "isolated_started") {
                            Self::emit(run, "isolated_started", json!({"pid": 77}));
                        }
                        let result = if ok { json!({"ok": true}) } else { Value::Null };
                        Self::outcome(run, "isolated", json!({"result": result, "exitcode": if ok { 0 } else { 1 }, "pid": 77}));
                    }
                    plan @ (Plan::Waits | Plan::Items | Plan::Deaf | Plan::Stuck) => {
                        if cancel.get(jid).copied().unwrap_or(false) && !matches!(plan, Plan::Deaf | Plan::Stuck) {
                            Self::outcome(run, "cancelled", json!({}));
                        } else if !*paused_all && !pause.get(jid).copied().unwrap_or(false) {
                            *steps.entry(jid.clone()).or_default() += 1;
                        }
                    }
                    Plan::Forgets => {}
                }
            }
            if run.events.iter().any(|e| e["event"] == "outcome") && run.settled && !run.ended {
                Self::finish(run);
            }
        }
        drop(s);
        self.changed.notify_waiters();
    }
    fn controls(&self) -> Vec<Value> {
        self.state.lock().unwrap().controls.clone()
    }
    fn steps_of(&self, job_id: &str) -> u32 {
        self.state.lock().unwrap().steps.get(job_id).copied().unwrap_or(0)
    }
    /// The backend's engine beats a clock.
    fn feed(&self, op: &str, name: &str, extra: Value) {
        let mut s = self.state.lock().unwrap();
        let mut e = json!({"seq": s.feed.len() + 1, "op": op, "name": name, "age": 0.0});
        e.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
        s.feed.push(e);
    }
    fn set_process(&self, job_id: &str, alive: bool) {
        self.state.lock().unwrap().processes.insert(job_id.into(), json!(alive));
    }
    fn watched(&self) -> u32 {
        self.state.lock().unwrap().watched
    }
    fn runs_of(&self, job_id: &str) -> u32 {
        self.state.lock().unwrap().started.get(job_id).copied().unwrap_or(0)
    }
    /// An abort ends the engine a moment later, as a cancelled task unwinds.
    fn abort_later(&self, job_id: String) {
        let me = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            if let Some(run) = me.state.lock().unwrap().runs.get_mut(&job_id) {
                if run.go && !run.events.iter().any(|e| e["event"] == "outcome") {
                    Host::outcome(run, "shutdown", json!({}));
                    Host::finish(run);
                }
            }
            me.tick();
        });
    }
}

impl EngineLink for Host {
    async fn run(&self, job_id: &str) -> Result<Value, String> {
        let mut s = self.state.lock().unwrap();
        if s.runs.get(job_id).is_some_and(|r| !r.ended) {
            return Ok(json!({"started": false, "reason": "running"}));
        }
        let mut run = HostRun::default();
        Self::emit(&mut run, "slots_taken", json!({"isolated": matches!(s.plans.get(job_id), Some(Plan::Isolated { .. }))}));
        s.runs.insert(job_id.into(), run);
        *s.started.entry(job_id.into()).or_default() += 1;
        Ok(json!({"started": true}))
    }
    async fn advance(&self, job_id: &str, step: Step) -> Result<Value, String> {
        {
            let mut s = self.state.lock().unwrap();
            let Some(run) = s.runs.get_mut(job_id) else { return Ok(json!({"ok": false})) };
            match step {
                Step::Go => run.go = true,
                Step::Settled => run.settled = true,
            }
        }
        self.tick();
        Ok(json!({"ok": true}))
    }
    async fn events(&self, job_id: &str, after: u64, timeout: f64) -> Result<Value, String> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(timeout);
        loop {
            let notified = self.changed.notified();
            {
                let mut s = self.state.lock().unwrap();
                let forgets = matches!(s.plans.get(job_id), Some(Plan::Forgets));
                match s.runs.get(job_id) {
                    None => return Ok(json!({"known": false, "events": []})),
                    Some(run) if forgets && run.go => {
                        s.runs.remove(job_id);
                        return Ok(json!({"known": false, "events": []}));
                    }
                    Some(run) => {
                        let out: Vec<Value> = run.events.iter().filter(|e| e["seq"].as_u64().unwrap() > after).cloned().collect();
                        if !out.is_empty() {
                            if out.last().unwrap()["event"] == "done" {
                                s.runs.remove(job_id);
                            }
                            return Ok(json!({"known": true, "events": out}));
                        }
                    }
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Ok(json!({"known": true, "events": []}));
            }
        }
    }
    async fn control(&self, body: &Value) -> Result<Value, String> {
        let mut aborted = None;
        {
            let mut s = self.state.lock().unwrap();
            s.controls.push(body.clone());
            if let Some(p) = body["paused_all"].as_bool() {
                s.paused_all = p;
            }
            if let Some(jid) = body["job_id"].as_str() {
                let jid = jid.to_string();
                if let Some(c) = body["cancel"].as_bool() {
                    s.cancel.insert(jid.clone(), c);
                }
                if let Some(p) = body["pause"].as_bool() {
                    s.pause.insert(jid.clone(), p);
                }
                let skip = body["skip"].as_bool() == Some(true);
                let abort = body["abort"].as_bool() == Some(true);
                let items = matches!(s.plans.get(&jid), Some(Plan::Items));
                let stuck = matches!(s.plans.get(&jid), Some(Plan::Stuck));
                if let Some(run) = s.runs.get_mut(&jid) {
                    let open = run.go && !run.events.iter().any(|e| e["event"] == "outcome");
                    if open && abort && !stuck {
                        aborted = Some(jid.clone());
                    } else if open && skip {
                        Host::emit(run, "skip_cleared", json!({}));
                        if !items {
                            Host::outcome(run, "skipped", json!({}));
                        }
                    }
                }
            }
        }
        if let Some(jid) = aborted {
            self.abort_later(jid);
        }
        self.tick();
        Ok(json!({"paused_all": false, "running": []}))
    }
    async fn watch(&self, after: u64) -> Result<Value, String> {
        let mut s = self.state.lock().unwrap();
        s.watched += 1;
        if s.feed_down {
            return Err("connection refused".into());
        }
        let events: Vec<Value> = s.feed.iter().filter(|e| e["seq"].as_u64().unwrap() > after).cloned().collect();
        let missed = std::mem::take(&mut s.missed);
        Ok(json!({"events": events, "last": s.feed.len(), "missed": missed, "pipelines": [], "processes": s.processes, "children": {}, "telegram": null}))
    }
}

#[derive(Default)]
struct Logs {
    lines: Mutex<Vec<LogLine>>,
    stopped_runner: Mutex<bool>,
}

impl Sink for Logs {
    fn log(&self, line: LogLine) {
        self.lines.lock().unwrap().push(line);
    }
    fn transfer_runner(&self, _effect: &Effect) {}
    fn runner(&self) -> Runner {
        Runner::default()
    }
    fn stop_transfer_runner(&self) {
        *self.stopped_runner.lock().unwrap() = true;
    }
    fn transfer_runner_snapshot(&self) -> Option<Value> {
        None
    }
}

impl Logs {
    fn events(&self) -> Vec<String> {
        self.lines.lock().unwrap().iter().map(|l| l.event.to_string()).collect()
    }
    fn said(&self, event: &str, message: &str) -> bool {
        self.lines.lock().unwrap().iter().any(|l| l.event == event && l.message == message)
    }
}

struct World {
    _dir: tempfile::TempDir,
    path: std::path::PathBuf,
    manager: JobManager<Host>,
    host: Host,
    logs: Arc<Logs>,
}

fn cfg() -> ManagerConfig {
    ManagerConfig {
        drive: DriveConfig { poll_seconds: 0.2, attempts: 3, retry_delay: Duration::from_millis(5) },
        lifecycle_every: Duration::from_millis(50),
        pause_step: Duration::from_millis(20),
        stop_wait: Duration::from_secs(2),
        watchdog: Settings { supervisor_interval: 0.1, ..Settings::default() },
        monitor_every: Duration::from_millis(50),
        backup_every: Duration::from_millis(50),
        stall_after: 8.0,
        local_clock: clock("2000-01-01", "23:59"),
    }
}

fn clock(date: &'static str, minute: &'static str) -> LocalClock {
    LocalClock(Arc::new(move || (date.to_string(), minute.to_string())))
}

fn world() -> World {
    world_with(cfg())
}

fn world_with(cfg: ManagerConfig) -> World {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let c = Connection::open(&path).unwrap();
    ax_db::schema::create_fresh(&c).unwrap();
    execution::ensure_tables(&c).unwrap();
    drop(c);
    let host = Host::default();
    let logs = Arc::new(Logs::default());
    let manager = JobManager::new(Connection::open(&path).unwrap(), host.clone(), logs.clone(), "launch-test", cfg);
    World { _dir: dir, path, manager, host, logs }
}

impl World {
    fn db(&self) -> Connection {
        Connection::open(&self.path).unwrap()
    }
    fn job(&self, detail: &str) -> String {
        let c = self.db();
        jobs::create_job(&c, "METADATA_SYNC", &NewJob { detail: detail.into(), ..NewJob::default() }).unwrap()
    }
    fn status(&self, job_id: &str) -> (String, String) {
        self.db().query_row("SELECT status, COALESCE(current_operation,'') FROM jobs WHERE id=?", [job_id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
    }
    fn start(&self) {
        let none: [&Path; 0] = [];
        self.manager.start(&TempRoots { roots: &none, older_than_seconds: 3600 }).unwrap();
    }
    async fn until(&self, what: &str, f: impl Fn(&World) -> bool) {
        for _ in 0..200 {
            if f(self) {
                return;
            }
            self.host.tick();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let lines: Vec<String> = self.logs.lines.lock().unwrap().iter().map(|l| format!("{}: {}", l.event, l.message)).collect();
        panic!("{what}: never happened; logs {lines:#?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_runs_from_the_queue_to_its_end() {
    let w = world();
    w.start();
    let jid = w.job("{\"channels\": [1]}");
    w.manager.submit(&jid).unwrap();
    w.until("completed", |w| w.status(&jid).0 == "COMPLETED").await;
    assert_eq!(w.status(&jid), ("COMPLETED".into(), "Completed".into()));
    w.until("the run is over", |w| !w.manager.is_running(&jid)).await;
    let events = w.logs.events();
    assert!(events.contains(&"job.started".to_string()) && events.contains(&"job.completed".to_string()), "{events:?}");
    let c = w.db();
    let journal: Vec<String> = c
        .prepare("SELECT event_type FROM job_journal WHERE job_id=? ORDER BY id")
        .unwrap()
        .query_map([&jid], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let at = |e: &str| journal.iter().position(|j| j == e).unwrap_or_else(|| panic!("{e} in {journal:?}"));
    assert!(at("JOB_CREATED") < at("JOB_STARTED") && at("JOB_STARTED") < at("JOB_COMPLETED"), "{journal:?}");
    let (exec_status, lanes): (String, i64) = c
        .query_row(
            "SELECT status, (SELECT COUNT(*) FROM execution_lane_slots WHERE job_id=?1 AND status='ACTIVE') FROM job_executions WHERE job_id=?1",
            [&jid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((exec_status.as_str(), lanes), ("COMPLETED", 0), "the execution ended and its lanes were given back");
    let record: String = c.query_row("SELECT status FROM idempotency_records WHERE result LIKE '%' || ? || '%'", [&jid], |r| r.get(0)).unwrap();
    assert_eq!(record, "COMPLETED", "the in-process run's idempotency record was completed under its key");
    // the host was told the job's controls before its engine ran
    assert_eq!(w.host.controls()[0], json!({"paused_all": false, "cancel": false, "pause": false, "skip": false, "job_id": jid}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_an_engine_raised_fails_the_job_or_retries_it() {
    let w = world();
    w.start();
    let bad = w.job("{\"channels\": [2]}");
    w.host.plan(&bad, Plan::Raises { type_name: "ValueError", message: "Select at least one source channel", input: true });
    w.manager.submit(&bad).unwrap();
    w.until("failed", |w| w.status(&bad).0 == "FAILED").await;
    let error: String = w.db().query_row("SELECT error FROM jobs WHERE id=?", [&bad], |r| r.get(0)).unwrap();
    assert_eq!(error, "Select at least one source channel");
    // the status is saved before the event is logged: wait for the log rather than read it the moment the row says FAILED
    w.until("job.failed logged", |w| w.logs.events().contains(&"job.failed".to_string())).await;

    let flaky = w.job("{\"channels\": [3]}");
    w.host.plan(&flaky, Plan::Raises { type_name: "RuntimeError", message: "network is unreachable", input: false });
    w.manager.submit(&flaky).unwrap();
    w.until("a retry scheduled", |w| w.logs.events().contains(&"job.retry_scheduled".to_string())).await;
    let (status, _) = w.status(&flaky);
    assert!(status == "QUEUED" || status == "RUNNING" || status == "DELAYED", "{status}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_and_a_skip_reach_the_engine() {
    let w = world();
    w.start();
    let jid = w.job("{\"channels\": [4]}");
    w.host.plan(&jid, Plan::Waits);
    w.manager.submit(&jid).unwrap();
    w.until("the engine runs", |w| w.host.steps_of(&jid) > 2).await;
    w.manager.skip_current(&jid).await;
    w.until("skipped", |w| w.logs.events().contains(&"job.skipped_current".to_string())).await;
    w.until("the skip's run is over", |w| !w.manager.is_running(&jid)).await;

    let other = w.job("{\"channels\": [5]}");
    w.host.plan(&other, Plan::Waits);
    w.manager.submit(&other).unwrap();
    w.until("the engine runs", |w| w.host.steps_of(&other) > 2).await;
    let answer = w.manager.cancel(&other).await.unwrap();
    assert!(!answer.is_empty());
    w.until("stopped", |w| w.status(&other).0 == "CANCELLED").await;
    assert!(w.host.controls().iter().any(|c| c["job_id"] == other && c["cancel"] == true), "the stop was pushed to the host");
    // the settle writes the status first and its line just after
    w.until("the engine's own stop, written by the settle", |w| w.logs.said("job.cancelled", "Metadata & Assets Manager · Metadata Match stopped"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pause_reaches_a_running_engine_and_blocks_new_admissions() {
    let w = world();
    w.start();
    let jid = w.job("{\"channels\": [6]}");
    w.host.plan(&jid, Plan::Items);
    w.manager.submit(&jid).unwrap();
    w.until("the engine runs", |w| w.host.steps_of(&jid) > 2).await;

    // pause all: the engine waits at its checkpoints
    w.manager.set_paused(true).await;
    assert_eq!(w.host.controls().last().unwrap(), &json!({"paused_all": true}));
    let at = w.host.steps_of(&jid);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(w.host.steps_of(&jid), at, "the engine waits while all is paused");
    // as in Python, a job submitted while all is paused is blocked at admission, and Resume does not put it back
    let later = w.job("{\"channels\": [60]}");
    w.manager.submit(&later).unwrap();
    w.until("blocked", |w| w.db().query_row("SELECT admission_state FROM jobs WHERE id=?", [&later], |r| r.get::<_, String>(0)).unwrap() == "BLOCKED")
        .await;
    w.manager.set_paused(false).await;
    w.until("the engine runs again", |w| w.host.steps_of(&jid) > at + 2).await;
    assert_eq!(w.status(&later).0, "QUEUED");

    // a skip moves the engine to its next item, and is then forgotten
    w.manager.skip_current(&jid).await;
    assert_eq!(w.host.controls().last().unwrap()["skip"], true);
    tokio::time::sleep(Duration::from_millis(200)).await; // the driver reads the host's skip_cleared

    // pause one job
    let answer = w.manager.pause_job(&jid).await.unwrap();
    assert!(!answer.is_empty());
    let pushed = w.host.controls().last().unwrap().clone();
    assert_eq!(
        (&pushed["job_id"], &pushed["pause"], &pushed["skip"]),
        (&json!(jid), &json!(true), &json!(false)),
        "the pause was pushed, the skip done with"
    );
    let paused_at = w.host.steps_of(&jid);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(w.host.steps_of(&jid), paused_at, "the engine waits while paused");
    w.manager.cancel(&jid).await.unwrap();
    w.until("stopped", |w| w.status(&jid).0 == "CANCELLED").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_isolated_engine_and_a_lost_host() {
    let w = world();
    w.start();
    let iso = w.job("{\"channels\": [7]}");
    w.host.plan(&iso, Plan::Isolated { ok: true });
    w.manager.submit(&iso).unwrap();
    w.until("completed", |w| w.status(&iso).0 == "COMPLETED").await;

    let died = w.job("{\"channels\": [8]}");
    w.host.plan(&died, Plan::Isolated { ok: false });
    w.manager.submit(&died).unwrap();
    w.until("failed", |w| w.status(&died).0 == "FAILED").await;
    assert_eq!(w.status(&died).1, "Isolated worker failed");

    let lost = w.job("{\"channels\": [9]}");
    w.host.plan(&lost, Plan::Forgets);
    w.manager.submit(&lost).unwrap();
    w.until("lost", |w| w.logs.events().contains(&"job.engine_host_lost".to_string())).await;
    w.until("the run is over", |w| !w.manager.is_running(&lost)).await;
    assert_eq!(w.status(&lost).0, "RUNNING", "left as it is, for recovery");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_stop_keeps_an_operators_stop_ends_the_runs_and_writes_the_marker_last() {
    let w = world();
    w.start();
    let running = w.job("{\"channels\": [10]}");
    w.host.plan(&running, Plan::Waits);
    w.manager.submit(&running).unwrap();
    w.until("the engine runs", |w| w.host.steps_of(&running) > 2).await;
    // an operator's Stop that the engine has not acted on yet (the monitor gives it a grace period)
    let asked = w.job("{\"channels\": [11]}");
    w.host.plan(&asked, Plan::Deaf);
    w.manager.submit(&asked).unwrap();
    w.until("the engine runs", |w| w.host.steps_of(&asked) > 2).await;
    w.manager.cancel(&asked).await.unwrap();
    assert_eq!(w.status(&asked).0, "CANCEL_REQUESTED");
    w.manager.stop().await;
    assert_eq!(w.manager.snapshot()["stopping"], true);
    assert!(*w.logs.stopped_runner.lock().unwrap());
    assert_eq!(w.status(&asked), ("CANCELLED".into(), "Stopped by operator".into()));
    assert_eq!(w.status(&running).0, "RUNNING", "a job that was merely running stays for start-up recovery");
    assert!(!w.manager.is_running(&running), "the stop waited for the run to end");
    assert_eq!(w.logs.events().last().map(String::as_str), Some("recovery.clean_shutdown"));
    let aborted = w.host.controls().iter().any(|c| c["job_id"] == running && c["abort"] == true && c["terminate"] == true);
    assert!(aborted, "every run was ended on the host");
    let marker: String = w.db().query_row("SELECT value FROM settings WHERE key='recovery.clean_shutdown'", [], |r| r.get(0)).unwrap();
    assert!(marker.contains("launch-test"), "{marker}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_lane_holds_a_job_back_until_a_run_ends() {
    let w = world();
    w.start();
    // the metadata lane takes three at once
    let first: Vec<String> = (20..23).map(|n| w.job(&format!("{{\"channels\": [{n}]}}"))).collect();
    for jid in &first {
        w.host.plan(jid, Plan::Waits);
        w.manager.submit(jid).unwrap();
    }
    w.until("three run", |w| first.iter().all(|j| w.host.steps_of(j) > 0)).await;
    let fourth = w.job("{\"channels\": [23]}");
    w.manager.submit(&fourth).unwrap();
    w.until("the fourth waits for the lane", |w| {
        w.db().query_row("SELECT COALESCE(admission_reason,'') FROM jobs WHERE id=?", [&fourth], |r| r.get::<_, String>(0)).unwrap() == "EXECUTION_LANE_CAPACITY"
    })
    .await;
    let stamp = |w: &World| w.db().query_row("SELECT admission_updated_at FROM jobs WHERE id=?", [&fourth], |r| r.get::<_, String>(0)).unwrap();
    let first_try = stamp(&w);
    w.until("it is tried again every half-second", |w| stamp(w) != first_try).await;
    assert_eq!(w.host.runs_of(&fourth), 0, "still held back");
    assert!(w.manager.snapshot()["running"].as_array().unwrap().len() == 3);
    w.manager.cancel(&first[0]).await.unwrap();
    w.until("the fourth runs once a lane is free", |w| w.status(&fourth).0 == "COMPLETED").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovering_a_running_job_ends_its_run_and_runs_it_again() {
    let w = world();
    w.start();
    let jid = w.job("{\"channels\": [30]}");
    w.host.plan(&jid, Plan::Waits);
    w.manager.submit(&jid).unwrap();
    w.until("the engine runs", |w| w.host.steps_of(&jid) > 2).await;
    w.host.plan(&jid, Plan::Returns);
    let answer = w.manager.recover_job(&jid).await.unwrap();
    assert_eq!(answer["ok"], true, "{answer}");
    assert!(w.host.controls().iter().any(|c| c["job_id"] == jid && c["abort"] == true), "the run was ended on the host");
    w.until("run again to its end", |w| w.status(&jid).0 == "COMPLETED").await;
    assert_eq!(w.host.runs_of(&jid), 2);
    assert_eq!(w.manager.snapshot()["queued"], 0, "nothing left waiting");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_lifecycle_monitor_keeps_leases_and_settles_a_stop_with_no_run() {
    let w = world();
    w.start();
    let jid = w.job("{\"channels\": [40]}");
    w.host.plan(&jid, Plan::Waits);
    w.manager.submit(&jid).unwrap();
    w.until("the engine runs", |w| w.host.steps_of(&jid) > 0).await;
    w.until("its lease renewed", |w| {
        w.db()
            .query_row("SELECT COUNT(*) FROM job_executions WHERE job_id=? AND heartbeat_at IS NOT NULL AND heartbeat_at > started_at", [&jid], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
            == 1
    })
    .await;

    // a stop asked of a job that has no run here is settled by the monitor
    let orphan = w.job("{\"channels\": [41]}");
    {
        let c = w.db();
        let fields = |s: &str| [("status".to_string(), json!(s))].into_iter().collect();
        jobs::update_job(&c, &orphan, &fields("RUNNING")).unwrap();
        jobs::update_job(&c, &orphan, &fields("CANCEL_REQUESTED")).unwrap();
    }
    w.until("settled", |w| w.status(&orphan).0 == "CANCELLED").await;
    // the settle writes the status first and its line just after
    w.until("the monitor's line", |w| w.logs.said("job.cancelled", "Job stop reconciled after worker exit")).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_start_recovers_what_a_previous_launch_left_running() {
    let w = world();
    let left = w.job("{\"channels\": [50]}");
    {
        let c = w.db();
        let fields = [("status".to_string(), json!("RUNNING"))].into_iter().collect();
        jobs::update_job(&c, &left, &fields).unwrap();
    }
    w.start();
    assert_ne!(w.status(&left).0, "RUNNING", "the start recovered it");
    assert!(w.logs.events().iter().any(|e| e.starts_with("recovery.")), "the start-up lines were logged: {:?}", w.logs.events());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovering_a_run_that_will_not_end_lets_it_go() {
    let w = world();
    w.start();
    let jid = w.job("{\"channels\": [31]}");
    w.host.plan(&jid, Plan::Stuck);
    w.manager.submit(&jid).unwrap();
    w.until("the engine runs", |w| w.host.steps_of(&jid) > 2).await;
    w.manager.recover_job(&jid).await.unwrap();
    // the wait for the run to end ran out: the manager no longer counts it as running, so the recovered job is taken again, and
    // the execution the stuck run still holds keeps a second run from starting beside it
    let refused = |w: &World| w.logs.lines.lock().unwrap().iter().any(|l| l.event == "job.start_failed" && l.message.contains("already has active execution"));
    w.until("taken again, and refused", refused).await;
    assert_eq!(w.host.runs_of(&jid), 1);
}

fn watched_job<'a>(snapshot: &'a Value, job_id: &str) -> Option<&'a Value> {
    snapshot["jobs"].as_array().unwrap().iter().find(|j| j["name"] == job_id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_watchdog_keeps_a_runs_clock_and_replays_the_engines_beats() {
    let w = world();
    w.start();
    let jid = w.job("{\"channels\": [70]}");
    w.host.plan(&jid, Plan::Waits);
    w.manager.submit(&jid).unwrap();
    w.until("the engine runs", |w| w.host.steps_of(&jid) > 0).await;
    let snap = w.manager.watchdog_snapshot();
    let clock = watched_job(&snap, &jid).expect("the run's clock is watched").clone();
    assert_eq!((clock["kind"].as_str(), clock["metadata"]["job_type"].as_str()), (Some("job"), Some("METADATA_SYNC")));
    assert!(snap["event_loop"]["state"] == "HEALTHY" && snap["monitor"]["enforcement"] == "independent_thread", "{snap}");

    // the engine on the backend beats its clock: the beat reaches the supervisor's registry
    w.host.feed("heartbeat", &jid, json!({"progress": true, "activity": true, "reason": "item done", "metadata": {"item": 3}}));
    w.until("replayed", |w| watched_job(&w.manager.watchdog_snapshot(), &jid).is_some_and(|j| j["progress_count"] == 1)).await;
    let snap = w.manager.watchdog_snapshot();
    let clock = watched_job(&snap, &jid).unwrap();
    assert_eq!((clock["reason"].as_str(), &clock["metadata"]["item"]), (Some("startup_grace"), &json!(3)), "{clock}");
    w.host.feed("fail", &jid, json!({"reason": "engine said so", "metadata": {"why": "test"}}));
    w.until("failed", |w| watched_job(&w.manager.watchdog_snapshot(), &jid).is_some_and(|j| j["state"] == "FAILED")).await;
    let snap = w.manager.watchdog_snapshot();
    let clock = watched_job(&snap, &jid).unwrap();
    assert_eq!((clock["reason"].as_str(), &clock["consecutive_failures"], &clock["metadata"]["why"]), (Some("engine said so"), &json!(1), &json!("test")));
    let passes = w.host.watched();
    w.until("the feed is read again and again", |w| w.host.watched() > passes + 2).await;
    let snap = w.manager.watchdog_snapshot();
    assert_eq!(watched_job(&snap, &jid).unwrap()["progress_count"], 1, "a beat is replayed once");

    w.manager.cancel(&jid).await.unwrap();
    w.until("stopped", |w| w.status(&jid).0 == "CANCELLED").await;
    w.until("the run's clock is let go", |w| watched_job(&w.manager.watchdog_snapshot(), &jid).is_none()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_watchdog_fails_a_job_whose_isolated_worker_exited() {
    let w = world();
    w.start();
    let jid = w.job("{\"channels\": [71]}");
    w.host.plan(&jid, Plan::Waits);
    w.manager.submit(&jid).unwrap();
    w.until("the engine runs", |w| w.host.steps_of(&jid) > 0).await;
    w.host.set_process(&jid, false);
    w.until("failed", |w| w.status(&jid).0 == "FAILED").await;
    assert_eq!(w.status(&jid).1, "Watchdog detected stopped worker");
    let error: String = w.db().query_row("SELECT error FROM jobs WHERE id=?", [&jid], |r| r.get(0)).unwrap();
    assert_eq!(error, "Watchdog: isolated worker exited unexpectedly");
    w.until("logged", |w| w.logs.said("watchdog.failed", "Watchdog detected an unexpected isolated worker exit")).await;
    w.manager.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_feed_unread_is_said_once_and_a_missed_feed_is_said() {
    let w = world();
    w.host.state.lock().unwrap().feed_down = true;
    w.start();
    w.until("tried a few times", |w| w.host.watched() > 3).await;
    let said = w.logs.events().iter().filter(|e| *e == "watchdog.feed_unread").count();
    assert_eq!(said, 1, "{:?}", w.logs.events());
    {
        let mut s = w.host.state.lock().unwrap();
        s.feed_down = false;
        s.missed = true;
    }
    w.until("the gap is said", |w| w.logs.events().contains(&"watchdog.feed_missed".to_string())).await;
    w.host.state.lock().unwrap().feed_down = true;
    w.until("said again after it came back", |w| w.logs.events().iter().filter(|e| *e == "watchdog.feed_unread").count() == 2).await;
    w.manager.stop().await;
    let reads = w.host.watched();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(w.host.watched(), reads, "the evaluation loop ended with the stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_independent_monitor_restarts_an_evaluation_loop_that_stopped() {
    // a pass every hour: after its first the loop looks stuck, and the monitor restarts it once a second
    let w = world_with(ManagerConfig { watchdog: Settings { supervisor_interval: 3600.0, task_recovery: 1.0, ..Settings::default() }, ..cfg() });
    w.start();
    w.until("the first pass", |w| w.host.watched() == 1).await;
    w.until("restarted", |w| w.logs.events().contains(&"watchdog.task_restarted".to_string())).await;
    w.until("the new loop ran its pass", |w| w.host.watched() >= 2).await;
    // again and again, while the loop heartbeat keeps saying the runtime is responsive
    w.until("restarted three times", |w| w.logs.events().iter().filter(|e| *e == "watchdog.task_restarted").count() >= 3).await;
    w.manager.stop().await;
    let restarts = w.logs.events().iter().filter(|e| *e == "watchdog.task_restarted").count();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(w.logs.events().iter().filter(|e| *e == "watchdog.task_restarted").count(), restarts, "nothing restarts once stopped");
}

fn set(w: &World, key: &str, value: &str) {
    w.db().execute("INSERT INTO settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [key, value]).unwrap();
}

fn backups(w: &World) -> Vec<(String, String)> {
    w.db()
        .prepare("SELECT id, detail FROM jobs WHERE job_type='BACKUP_CREATE' ORDER BY created_at")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_backup_schedule_queues_one_backup_a_day_at_its_minute() {
    let w = world_with(ManagerConfig { local_clock: clock("2026-12-17", "02:00"), ..cfg() });
    let mut last = String::new();
    assert_eq!(w.manager.backup_schedule_once(&mut last).unwrap(), None, "backups are off");
    set(&w, "backup_enabled", "true");
    set(&w, "backup_schedule_time", "\"03:30\"");
    assert_eq!(w.manager.backup_schedule_once(&mut last).unwrap(), None, "not its minute");
    set(&w, "backup_schedule_time", "\"\"");
    let jid = w.manager.backup_schedule_once(&mut last).unwrap().expect("an empty time is 02:00");
    assert_eq!(last, "2026-12-17");
    assert_eq!(backups(&w), vec![(jid.clone(), "{\"backup_type\": \"full_application\", \"repository\": null, \"automatic_background\": true}".into())]);
    assert!(w.logs.said("application", "Scheduled Archive X backup queued"));
    let c = w.db();
    jobs::update_job(&c, &jid, &[("status".to_string(), json!("CANCELLED"))].into_iter().collect()).unwrap();
    assert_eq!(w.manager.backup_schedule_once(&mut last).unwrap(), None, "once a day");
    last = "2026-12-16".into();
    let second = w.manager.backup_schedule_once(&mut last).unwrap().expect("a new day");
    assert_eq!(w.manager.backup_schedule_once(&mut "2026-12-15".to_string()).unwrap(), None, "not beside an active backup");
    assert_ne!(second, jid);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_backup_schedule_runs_on_its_own_and_says_its_errors() {
    let w = world_with(ManagerConfig { local_clock: clock("2026-12-17", "02:00"), ..cfg() });
    set(&w, "backup_enabled", "1");
    w.start();
    w.until("queued", |w| backups(w).len() == 1).await;
    let jid = backups(&w)[0].0.clone();
    w.until("and run", |w| w.status(&jid).0 == "COMPLETED").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(backups(&w).len(), 1, "once that day");
    w.manager.stop().await;

    let broken = world_with(ManagerConfig { local_clock: clock("2026-12-17", "02:00"), ..cfg() });
    broken.start();
    broken.db().execute_batch("ALTER TABLE settings RENAME TO settings_gone").unwrap();
    broken
        .until("said", |w| {
            w.logs.lines.lock().unwrap().iter().any(|l| l.level == "ERROR" && l.message.starts_with("Backup scheduler error: OperationalError: "))
        })
        .await;
    broken.manager.stop().await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_frozen_runtime_is_seen_by_the_guard_and_its_end_too() {
    let w = world_with(ManagerConfig { stall_after: 0.4, ..cfg() });
    w.start();
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(w.manager.watchdog_snapshot()["event_loop"]["state"], "HEALTHY", "the loop heartbeat keeps it healthy");
    // hold the runtime's only thread: no heartbeat runs, and the monitor's own thread sees it
    std::thread::sleep(Duration::from_millis(900));
    let frozen = w.manager.watchdog_snapshot()["event_loop"].clone();
    assert_eq!((frozen["state"].as_str(), &frozen["stall_count"]), (Some("STALLED"), &json!(1)), "{frozen}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let after = w.manager.watchdog_snapshot()["event_loop"].clone();
    assert_eq!((after["state"].as_str(), &after["stall_count"]), (Some("HEALTHY"), &json!(1)), "{after}");
    w.manager.stop().await;
}

#[tokio::test(flavor = "current_thread")]
async fn the_watchdogs_clocks_begin_at_the_start() {
    let w = world();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    w.start();
    // nothing has run yet on this thread: the clocks are the start's
    let monitor = w.manager.watchdog_snapshot()["monitor"].clone();
    assert!(monitor["watchdog_task_heartbeat_age"].as_f64().unwrap() < 0.5, "{monitor}");
    w.manager.stop().await;
}
