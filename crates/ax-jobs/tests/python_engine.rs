//! Replays `python_engine_cases.json` (conversations with the real engine host, recorded by `tools/parity/gen_engine_host_vectors.py`)
//! through `ax_jobs::python_engine::drive`: the manager must take each step the host needed, in order, and no other; and a host that
//! goes away, forgets the run or skips an event leaves the run lost.

use ax_jobs::python_engine::{control_body, drive, parse_event, DriveConfig, Ended, EngineLink, HostEvent, HostOutcome, RunSteps, Step};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

fn cases() -> Vec<Value> {
    let all: Value = serde_json::from_str(include_str!("python_engine_cases.json")).unwrap();
    all["cases"].as_array().unwrap().clone()
}

/// A host that answers from a script: its events, handed out a few at a time, and failures where the script says.
struct Scripted {
    started: Value,
    events: Vec<Value>,
    per_ask: usize,
    known: bool,
    /// Requests that fail before they are answered, by kind.
    failing: Mutex<VecDeque<&'static str>>,
    calls: Mutex<Vec<String>>,
}

impl Scripted {
    fn new(events: Vec<Value>) -> Self {
        Scripted { started: json!({"started": true}), events, per_ask: 1, known: true, failing: Mutex::new(VecDeque::new()), calls: Mutex::new(Vec::new()) }
    }
    fn fails(&self, kind: &'static str) -> bool {
        let mut f = self.failing.lock().unwrap();
        if f.front() == Some(&kind) {
            f.pop_front();
            self.calls.lock().unwrap().push(format!("{kind}: failed"));
            true
        } else {
            false
        }
    }
    fn advances(&self) -> Vec<String> {
        self.calls.lock().unwrap().iter().filter_map(|c| c.strip_prefix("advance ").map(String::from)).collect()
    }
}

impl EngineLink for Scripted {
    async fn run(&self, job_id: &str) -> Result<Value, String> {
        self.calls.lock().unwrap().push(format!("run {job_id}"));
        Ok(self.started.clone())
    }
    async fn advance(&self, job_id: &str, step: Step) -> Result<Value, String> {
        if self.fails("advance") {
            return Err("refused".into());
        }
        assert_eq!(job_id, "j1");
        self.calls.lock().unwrap().push(format!("advance {}", step.as_str()));
        Ok(json!({"ok": true}))
    }
    async fn events(&self, _job_id: &str, after: u64, timeout: f64) -> Result<Value, String> {
        if self.fails("events") {
            return Err("reset".into());
        }
        assert_eq!(timeout, 0.5);
        // a repeat of what was handed out last time comes first, as a host answering a retried ask would
        let from = self.events.iter().position(|e| e["seq"].as_u64().unwrap() > after).unwrap_or(self.events.len());
        let start = from.saturating_sub(1);
        let out: Vec<Value> = self.events[start..(from + self.per_ask).min(self.events.len())].to_vec();
        Ok(json!({"known": self.known, "events": out}))
    }
    async fn control(&self, body: &Value) -> Result<Value, String> {
        Ok(body.clone())
    }
    async fn watch(&self, _after: u64) -> Result<Value, String> {
        Ok(json!({"events": [], "last": 0}))
    }
}

#[derive(Default)]
struct Steps {
    log: Vec<String>,
    refuse_start: bool,
}

impl RunSteps for Steps {
    fn slots_taken(&mut self, isolated: bool) -> Result<(), String> {
        self.log.push(format!("slots_taken {isolated}"));
        if self.refuse_start {
            return Err("database is locked".into());
        }
        Ok(())
    }
    fn isolated_started(&mut self, pid: Option<i64>) {
        self.log.push(format!("isolated_started {pid:?}"));
    }
    fn skip_cleared(&mut self) {
        self.log.push("skip_cleared".into());
    }
    fn outcome(&mut self, outcome: &HostOutcome) {
        let kind = match outcome {
            HostOutcome::Returned => "returned".to_string(),
            HostOutcome::Skipped => "skipped".into(),
            HostOutcome::Cancelled => "cancelled".into(),
            HostOutcome::Shutdown => "shutdown".into(),
            HostOutcome::NoEngine => format!("no engine: {}", HostOutcome::no_engine_failure().info().message),
            HostOutcome::Raised { failure, pipeline } => {
                let i = failure.info();
                format!("raised {}: {} {} {} {} {} {}", i.type_name, i.message, i.is_timeout, i.is_os_error, i.is_input_error, failure.traceback, pipeline)
            }
            HostOutcome::Isolated { result, exitcode, pid } => format!("isolated {result:?} {exitcode:?} {pid:?}"),
        };
        self.log.push(format!("outcome {kind}"));
    }
    fn drained(&mut self, drained: bool) {
        self.log.push(format!("drained {drained}"));
    }
}

fn cfg() -> DriveConfig {
    DriveConfig { poll_seconds: 0.5, attempts: 3, retry_delay: Duration::from_millis(1) }
}

fn events(c: &Value) -> Vec<Value> {
    c["events"].as_array().unwrap().clone()
}

#[tokio::test]
async fn each_recorded_run_reaches_its_end_with_the_steps_python_needed() {
    let mut checked = 0;
    for c in cases() {
        let name = c["name"].as_str().unwrap();
        for per_ask in [1, 2, 10] {
            let mut link = Scripted::new(events(&c));
            link.per_ask = per_ask;
            let mut steps = Steps::default();
            assert_eq!(drive(&link, "j1", &mut steps, &cfg()).await, Ended::Done, "{name}");
            assert_eq!(json!(link.advances()), c["steps"], "{name}: the steps the host waited for");
            // every event but the end is told to the manager once, in order
            let told: Vec<String> = steps.log.iter().map(|l| l.split(' ').next().unwrap().to_string()).collect();
            let recorded: Vec<String> = events(&c).iter().map(|e| e["event"].as_str().unwrap().to_string()).filter(|e| e != "done").collect();
            assert_eq!(told, recorded, "{name}");
        }
        checked += 1;
    }
    assert_eq!(checked, 9);
}

#[tokio::test]
async fn what_the_manager_is_told_of_each_outcome() {
    let all = cases();
    let by = |name: &str| all.iter().find(|c| c["name"] == name).unwrap().clone();
    let told = |name: &str| {
        let recorded = events(&by(name));
        async move { told_of(recorded).await }
    };
    async fn told_of(recorded: Vec<Value>) -> Vec<String> {
        let link = Scripted::new(recorded);
        let mut steps = Steps::default();
        drive(&link, "j1", &mut steps, &cfg()).await;
        steps.log
    }
    assert_eq!(told("an engine that returns").await, ["slots_taken false", "outcome returned", "drained true"]);
    assert_eq!(told("an engine that raises").await[1], "outcome raised KeyError: 'missing channel' false false true <traceback> \"<pipeline>\"");
    assert_eq!(told("an engine that times out").await[1], "outcome raised TimeoutError: Telegram did not answer true true false <traceback> \"<pipeline>\"");
    assert_eq!(told("a skip while it runs").await, ["slots_taken false", "skip_cleared", "outcome skipped", "drained true"]);
    assert_eq!(told("the backend shutting down").await, ["slots_taken false", "outcome shutdown", "drained true"]);
    assert_eq!(told("no engine for the job").await, ["outcome no engine: the backend has no engine for this kind of job"]);
    assert_eq!(
        told("an isolated engine that worked").await,
        ["slots_taken true", "isolated_started Some(4242)", "outcome isolated Some({\"ok\": Bool(true)}) Some(0) Some(4242)", "drained true"]
    );
    assert_eq!(told("an isolated engine that died").await[2], "outcome isolated None Some(-9) Some(4242)");
}

#[tokio::test]
async fn a_host_that_goes_away_leaves_the_run_lost() {
    let returns = events(&cases()[0]);

    // a request that fails is asked again; one that keeps failing loses the run
    let link = Scripted::new(returns.clone());
    link.failing.lock().unwrap().extend(["events", "events"]);
    assert_eq!(drive(&link, "j1", &mut Steps::default(), &cfg()).await, Ended::Done);
    let link = Scripted::new(returns.clone());
    link.failing.lock().unwrap().extend(["events", "events", "events"]);
    assert_eq!(
        drive(&link, "j1", &mut Steps::default(), &cfg()).await,
        Ended::Lost { reason: "the engine host did not answer: reset".into(), outcome_seen: false }
    );
    let link = Scripted::new(returns.clone());
    link.failing.lock().unwrap().extend(["advance", "advance", "advance"]);
    let mut steps = Steps::default();
    assert_eq!(drive(&link, "j1", &mut steps, &cfg()).await, Ended::Lost { reason: "the engine host did not answer: refused".into(), outcome_seen: false });
    assert_eq!(steps.log, ["slots_taken false"]);

    // a run the host forgot
    let mut link = Scripted::new(returns.clone());
    link.known = false;
    assert_eq!(
        drive(&link, "j1", &mut Steps::default(), &cfg()).await,
        Ended::Lost { reason: "the engine host no longer knows the run".into(), outcome_seen: false }
    );

    // an event missing from the sequence
    let mut gap = returns.clone();
    gap.remove(1);
    let mut link = Scripted::new(gap);
    link.per_ask = 10;
    let mut steps = Steps::default();
    assert_eq!(
        drive(&link, "j1", &mut steps, &cfg()).await,
        Ended::Lost { reason: "the engine host skipped from event 1 to 3".into(), outcome_seen: false }
    );

    // after the outcome, the job was settled
    let mut link = Scripted::new(returns[..2].to_vec());
    link.per_ask = 10;
    let mut steps = Steps::default();
    let ended = tokio::time::timeout(Duration::from_secs(1), drive(&Truncated(link), "j1", &mut steps, &cfg())).await.unwrap();
    assert_eq!(ended, Ended::Lost { reason: "the engine host no longer knows the run".into(), outcome_seen: true });

    // an event this manager does not know
    let mut odd = returns.clone();
    odd[1]["event"] = json!("teleported");
    let link = Scripted::new(odd);
    assert_eq!(
        drive(&link, "j1", &mut Steps::default(), &cfg()).await,
        Ended::Lost { reason: "an event this manager does not know: Some(\"teleported\")".into(), outcome_seen: false }
    );
}

/// A host that forgets the run once its events run out (as one that restarted would).
struct Truncated(Scripted);

impl EngineLink for Truncated {
    async fn run(&self, job_id: &str) -> Result<Value, String> {
        self.0.run(job_id).await
    }
    async fn advance(&self, job_id: &str, step: Step) -> Result<Value, String> {
        self.0.advance(job_id, step).await
    }
    async fn events(&self, job_id: &str, after: u64, timeout: f64) -> Result<Value, String> {
        if after as usize >= self.0.events.len() {
            return Ok(json!({"known": false, "events": []}));
        }
        self.0.events(job_id, after, timeout).await
    }
    async fn control(&self, body: &Value) -> Result<Value, String> {
        self.0.control(body).await
    }
    async fn watch(&self, after: u64) -> Result<Value, String> {
        self.0.watch(after).await
    }
}

#[tokio::test]
async fn a_run_the_host_will_not_start_and_a_start_the_manager_could_not_write() {
    let mut link = Scripted::new(events(&cases()[0]));
    link.started = json!({"started": false, "reason": "running"});
    assert_eq!(drive(&link, "j1", &mut Steps::default(), &cfg()).await, Ended::AlreadyRunning);

    let link = Scripted::new(events(&cases()[0]));
    let mut steps = Steps { refuse_start: true, ..Steps::default() };
    assert_eq!(
        drive(&link, "j1", &mut steps, &cfg()).await,
        Ended::Lost { reason: "the start could not be written: database is locked".into(), outcome_seen: false }
    );
    assert!(link.advances().is_empty(), "no go without the start");
}

#[test]
fn the_control_body_names_only_what_changed() {
    assert_eq!(control_body(Some(true), None, None, None, None), json!({"paused_all": true}));
    assert_eq!(control_body(None, Some("j"), Some(true), Some(false), None), json!({"cancel": true, "pause": false, "job_id": "j"}));
    assert_eq!(control_body(None, None, None, None, None), json!({}));
}

#[test]
fn an_outcome_of_an_unknown_kind_is_refused() {
    assert_eq!(parse_event(&json!({"event": "outcome", "kind": "vanished"})), Err("an outcome of an unknown kind: Some(\"vanished\")".into()));
    assert_eq!(parse_event(&json!({"event": "drained"})), Ok(HostEvent::Drained(false)));
}

#[tokio::test(start_paused = true)]
async fn a_failed_request_is_asked_again_after_a_wait_that_doubles() {
    let link = Scripted::new(events(&cases()[0]));
    link.failing.lock().unwrap().extend(["events", "events", "events"]);
    let cfg = DriveConfig { poll_seconds: 0.5, attempts: 4, retry_delay: Duration::from_millis(100) };
    let started = tokio::time::Instant::now();
    assert_eq!(drive(&link, "j1", &mut Steps::default(), &cfg).await, Ended::Done);
    // 100 ms, then 200, then 400
    assert_eq!(started.elapsed(), Duration::from_millis(700));
}
