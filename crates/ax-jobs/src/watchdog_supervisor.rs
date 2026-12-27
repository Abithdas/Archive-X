//! The job watchdog's supervisor (`core/watchdogs.py` `WatchdogManager`): one pass of its evaluation loop (`_run` around
//! `_tick`), one pass of the independent monitor (`_independent_monitor_loop` around `_enforce_jobs_independently`), the
//! supervision of parent jobs through their live children (`_pulse_live_parent_jobs`), the grace before an unhealthy job is
//! stopped (`_enforce_unrecovered_grace`), the restart of a stuck evaluation loop and `snapshot`.
//!
//! What the supervisor looks at and what it asks for (logs, a stop, a cancel, a failed row) go through [`Manager`], so the Rust
//! manager can supply its own state. Times are passed in: `mono` is the monotonic clock, `wall` the Unix time. The event loop's
//! own stall guard (`EventLoopGuard`, a thread watching asyncio) is not ported: the Rust runtime brings its own, and answers
//! [`Manager::loop_stalled_since`] and the snapshot's `event_loop`. `tests/watchdog_supervisor.rs` replays what Python did
//! (`tools/parity/gen_watchdog_supervisor_vectors.py`).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::manager_policy::{py_str, truthy};
use crate::recovery::LogLine;
use crate::watchdog::{
    active_blocking_age, at_least_zero, cut, execution_is_live, idle_for_operator, parent_job_id, pipeline_for, policy_for, py_float, round2, text, unrecovered_grace_seconds,
    waiting_operation, Registry, DEGRADED, FAILED, HEALTHY, RECOVERING, STALLED, SUSPECTED, TELEGRAM_DEPENDENCY_POLICY, UNKNOWN, WAITING,
};

type Row = Map<String, Value>;

/// The Telegram service as the tick sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct Telegram {
    /// `tg.connected`.
    pub connected: bool,
    /// The client answers that it is connected (`False` for no client, or a check that raised).
    pub client_connected: bool,
    /// `tg.status_text`.
    pub status_text: Value,
}

/// What the supervisor reads from the job manager, and what it asks of it.
pub trait Manager {
    /// `db.active_jobs()`, in its order.
    fn active_jobs(&mut self) -> Vec<Row>;
    /// `db.get_job(job_id)`.
    fn get_job(&mut self, job_id: &str) -> Option<Row>;
    /// `db.latest_job_activity_id(job_id)`, `None` where it raised.
    fn latest_activity_id(&mut self, job_id: &str) -> Option<Value>;
    /// `pipeline_snapshot()`.
    fn pipelines(&self) -> Vec<Value>;
    /// The job's asyncio task is alive (`running[job_id]` not done; a task whose state cannot be read is not).
    fn task_alive(&self, job_id: &str) -> bool;
    /// `None` without an isolated process; else whether it is alive (one whose state cannot be read is not).
    fn process_alive(&self, job_id: &str) -> Option<bool>;
    /// `_execution_context[job_id]`.
    fn execution(&self, job_id: &str) -> Option<Value>;
    /// `supervised_child(job_id)`, `None` where it raised.
    fn supervised_child(&self, job_id: &str) -> Option<Value>;
    /// The dedicated transfer runner's snapshot.
    fn runner(&self) -> Option<Value>;
    /// The Telegram service, `None` when the manager has none.
    fn telegram(&self) -> Option<Telegram>;
    /// The UTC clock in microseconds (execution leases).
    fn now_us(&self) -> i128;
    /// The event loop was frozen at some moment since monotonic time `t`, or is now.
    fn loop_stalled_since(&self, t: f64) -> bool;
    /// `watchdog_stop_unrecovered(job_id, reason=...)`: `Err` holds `"<type>: <message>"`.
    fn stop_unrecovered(&mut self, job_id: &str, reason: &str) -> Result<bool, String>;
    /// `cancel(job_id)`.
    fn cancel(&mut self, job_id: &str) -> Result<(), String>;
    /// `db.update_job(job_id, **fields)`.
    fn update_job(&mut self, job_id: &str, fields: Row);
    /// `db.log(...)`.
    fn log(&mut self, line: LogLine);
}

/// The settings the supervisor reads (`config.WATCHDOG_*`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settings {
    pub unrecovered_grace: f64,
    pub event_loop_stale: f64,
    pub task_recovery: f64,
    pub task_enforcer: f64,
    pub publisher_stale: f64,
    pub supervisor_interval: f64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { unrecovered_grace: 60.0, event_loop_stale: 6.0, task_recovery: 5.0, task_enforcer: 12.0, publisher_stale: 8.0, supervisor_interval: 1.0 }
    }
}

const UNHEALTHY: [&str; 4] = [DEGRADED, SUSPECTED, STALLED, RECOVERING];
const ACTIVE: [&str; 3] = ["RUNNING", "PAUSING", "CANCEL_REQUESTED"];
const DEPENDENCY_TELEGRAM: &str = "dependency:telegram";

fn line(message: String, level: &'static str, event: &'static str, job_id: Option<&str>, details: Option<Value>) -> LogLine {
    LogLine { message, level, event, job_id: job_id.map(str::to_string), details, ..Default::default() }
}

/// Python's `==` between two values from a row: numbers and booleans compare by value (`1 == 1.0 == True`).
fn py_eq(a: &Value, b: &Value) -> bool {
    let num = |v: &Value| match v {
        Value::Bool(x) => Some(f64::from(u8::from(*x))),
        Value::Number(n) => n.as_f64(),
        _ => None,
    };
    match (a, b) {
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| py_eq(p, q)),
        (Value::Object(x), Value::Object(y)) => x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| py_eq(v, w))),
        _ => match (num(a), num(b)) {
            (Some(x), Some(y)) => x == y,
            _ => a == b,
        },
    }
}

/// Python's `int(x)` of an activity id, `None` where it raises.
fn activity_int(v: &Value) -> Option<i128> {
    match v {
        Value::Bool(b) => Some(i128::from(*b)),
        Value::Number(n) => n.as_i64().map(i128::from).or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i128)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn runner_for<'a>(runner: Option<&'a Value>, job_id: &str) -> Option<&'a Map<String, Value>> {
    let r = runner.filter(|r| truthy(r))?.as_object()?;
    (text(r.get("job_id")) == job_id && r.get("running").is_some_and(truthy)).then_some(r)
}

/// `float(runner.get("last_heartbeat_age") or 0.0)`; an `Err` is the error Python raises out of the tick.
fn runner_age(r: &Map<String, Value>) -> Result<f64, String> {
    match r.get("last_heartbeat_age").filter(|v| truthy(v)) {
        None => Ok(0.0),
        Some(v) => py_float(v).ok_or_else(|| format!("ValueError: could not convert {} to float", py_str(v))),
    }
}

/// What one pass of the independent monitor asks the event loop to do.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MonitorPass {
    /// `_independent_stop_job_on_loop(job_id, reason)` for each, in order.
    pub stops: Vec<(String, String)>,
    /// `_begin_watchdog_task_recovery()`: the evaluation loop stopped servicing checks.
    pub recover_task: bool,
}

/// `WatchdogManager`'s state.
#[derive(Debug, Clone)]
pub struct Supervisor {
    pub registry: Registry,
    pub settings: Settings,
    pub stopping: bool,
    pub last_recovery: BTreeMap<String, f64>,
    pub last_alert: BTreeMap<String, f64>,
    pub unhealthy_since: BTreeMap<String, f64>,
    pub independent_unhealthy_since: BTreeMap<String, f64>,
    pub independent_stop_requested: BTreeSet<String>,
    pub active_jobs_cache: Vec<(String, Row)>,
    /// The last look at each live child: its status, operation, item, progress, completed, total, admission, activity id.
    pub parent_child_observations: BTreeMap<String, Vec<Value>>,
    pub restart_pending: bool,
    pub last_task_recovery_mono: f64,
    pub last_loop_heartbeat_mono: f64,
    pub last_loop_heartbeat_wall: f64,
    pub last_supervisor_heartbeat_mono: f64,
    pub last_supervisor_heartbeat_wall: f64,
    pub last_supervisor_success_mono: f64,
    pub last_supervisor_success_wall: f64,
    pub supervisor_error_count: i64,
    pub last_supervisor_error: String,
    pub independent_monitor_error_count: i64,
    pub independent_monitor_last_error: String,
}

impl Supervisor {
    /// `WatchdogManager.__init__` and `start`'s reset of the clocks and errors.
    pub fn new(settings: Settings, mono: f64, wall: f64) -> Self {
        Supervisor {
            registry: Registry::default(),
            settings,
            stopping: false,
            last_recovery: BTreeMap::new(),
            last_alert: BTreeMap::new(),
            unhealthy_since: BTreeMap::new(),
            independent_unhealthy_since: BTreeMap::new(),
            independent_stop_requested: BTreeSet::new(),
            active_jobs_cache: Vec::new(),
            parent_child_observations: BTreeMap::new(),
            restart_pending: false,
            last_task_recovery_mono: 0.0,
            last_loop_heartbeat_mono: mono,
            last_loop_heartbeat_wall: wall,
            last_supervisor_heartbeat_mono: mono,
            last_supervisor_heartbeat_wall: wall,
            last_supervisor_success_mono: mono,
            last_supervisor_success_wall: wall,
            supervisor_error_count: 0,
            last_supervisor_error: String::new(),
            independent_monitor_error_count: 0,
            independent_monitor_last_error: String::new(),
        }
    }

    fn grace(&self) -> f64 {
        unrecovered_grace_seconds(self.settings.unrecovered_grace)
    }

    /// `unregister_job`: the job's clock and every timer of it.
    pub fn unregister_job(&mut self, job_id: &str) {
        self.registry.unregister(job_id);
        self.last_recovery.remove(job_id);
        self.last_alert.remove(job_id);
        self.unhealthy_since.remove(job_id);
        self.independent_unhealthy_since.remove(job_id);
        self.independent_stop_requested.remove(job_id);
    }

    /// `beat_loop`: the event loop is servicing callbacks.
    pub fn beat_loop(&mut self, mono: f64, wall: f64) {
        self.last_loop_heartbeat_mono = mono;
        self.last_loop_heartbeat_wall = wall;
    }

    fn blocking_age(m: &dyn Manager, job_id: &str) -> Option<f64> {
        let pipes = m.pipelines();
        active_blocking_age(pipeline_for(&pipes, job_id))
    }

    fn live(m: &dyn Manager, job_id: &str, job: &Row) -> bool {
        execution_is_live(job, m.task_alive(job_id), m.process_alive(job_id) == Some(true), m.execution(job_id).as_ref(), m.now_us())
    }

    /// `_pulse_live_parent_jobs`: a parent whose live child is running keeps its clocks; it moved when a child changed (or, with
    /// `check_activity`, logged newer activity) or is inside a bounded blocking call.
    pub fn pulse_live_parent_jobs(&mut self, m: &mut dyn Manager, active: &[(String, Row)], check_activity: bool, now: f64) {
        struct Seen {
            id: String,
            operation: String,
            blocking_age: Option<f64>,
            blocking_live: bool,
            changed: bool,
        }
        let mut by_parent: Vec<(String, Vec<Seen>)> = Vec::new();
        let mut seen_children = BTreeSet::new();
        let find = |id: &str| active.iter().find(|(j, _)| j == id).map(|(_, r)| r);
        for (child_id, child) in active {
            let parent_id = parent_job_id(child, &|j| m.supervised_child(j));
            let Some(parent) = (!parent_id.is_empty() && &parent_id != child_id).then(|| find(&parent_id)).flatten() else {
                continue;
            };
            if !Self::live(m, child_id, child) || !Self::live(m, &parent_id, parent) {
                continue;
            }
            let policy = match self.registry.get(child_id) {
                Some(e) => e.policy,
                None => {
                    let t = child.get("job_type").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| "DEFAULT".into());
                    policy_for(&t.to_uppercase())
                }
            };
            let blocking_age = Self::blocking_age(m, child_id);
            let bounded = blocking_age.is_some_and(|a| a < policy.recovery_timeout);
            let signature: Vec<Value> = vec![
                json!(text(child.get("status")).to_uppercase()),
                json!(text(child.get("current_operation"))),
                json!(text(child.get("current_item"))),
                child.get("progress").cloned().unwrap_or(Value::Null),
                child.get("completed").cloned().unwrap_or(Value::Null),
                child.get("total").cloned().unwrap_or(Value::Null),
                json!(text(child.get("admission_state")).to_uppercase()),
            ];
            let activity_id = if check_activity { m.latest_activity_id(child_id) } else { None };
            let previous = self.parent_child_observations.get(child_id);
            let previous_activity = previous.and_then(|p| p.get(signature.len())).filter(|v| !v.is_null());
            let mut changed = previous.is_none_or(|p| !py_eq(&Value::Array(p[..signature.len()].to_vec()), &Value::Array(signature.clone())));
            if let (true, Some(now_id)) = (check_activity, activity_id.as_ref().filter(|v| !v.is_null())) {
                if let Some(prev) = previous_activity {
                    if let (Some(a), Some(b)) = (activity_int(now_id), activity_int(prev)) {
                        changed = changed || a > b;
                    }
                }
            }
            let retained = if check_activity { activity_id.unwrap_or(Value::Null) } else { previous_activity.cloned().unwrap_or(Value::Null) };
            let mut record = signature;
            record.push(retained);
            self.parent_child_observations.insert(child_id.clone(), record);
            seen_children.insert(child_id.clone());
            let seen = Seen { id: child_id.clone(), operation: cut(&text(child.get("current_operation")), 160), blocking_age, blocking_live: bounded, changed };
            match by_parent.iter_mut().find(|(p, _)| *p == parent_id) {
                Some((_, list)) => list.push(seen),
                None => by_parent.push((parent_id, vec![seen])),
            }
        }
        self.parent_child_observations.retain(|k, _| seen_children.contains(k));
        for (parent_id, children) in by_parent {
            if self.registry.get(&parent_id).is_none() {
                continue;
            }
            let progress = children.iter().any(|c| c.changed || c.blocking_live);
            // blocking ages are never NaN (they are at least zero)
            let bounded_age = children.iter().filter(|c| c.blocking_live).map(|c| c.blocking_age.unwrap_or(0.0)).fold(0.0, f64::max);
            let metadata = Map::from_iter([
                ("recovery_verified".to_string(), json!(true)),
                ("active_child_count".to_string(), json!(children.len())),
                ("active_child_job_ids".to_string(), json!(children.iter().take(20).map(|c| c.id.clone()).collect::<Vec<_>>())),
                ("active_child_operations".to_string(), json!(children.iter().take(5).map(|c| c.operation.clone()).collect::<Vec<_>>())),
                ("child_supervision_source".to_string(), json!("watchdog_supervisor")),
                ("bounded_child_blocking_age_seconds".to_string(), json!(bounded_age)),
            ]);
            let reason = if progress { "live_child_progress" } else { "live_child_execution" };
            self.registry.heartbeat(&parent_id, progress, true, reason, Some(&metadata), now);
        }
    }

    /// `_evaluate_job`.
    fn evaluate_job(&mut self, m: &dyn Manager, job_id: &str, job: &Row, now: f64) -> Value {
        let blocking = Self::blocking_age(m, job_id);
        self.registry.evaluate(job_id, now, blocking, waiting_operation(job))
    }

    /// `_enforce_unrecovered_grace`: stop an active job that stayed unhealthy for the whole grace. WAITING, the startup grace
    /// and a paused job are not stuck; a healthy look, a progress since the unhealthy time began, or a frozen event loop start
    /// the grace again. Returns whether it acted.
    fn enforce_unrecovered_grace(&mut self, m: &mut dyn Manager, job_id: &str, job: &Row, state: &str, now: f64) -> bool {
        let status = text(job.get("status")).to_uppercase();
        if !ACTIVE.contains(&status.as_str()) || !UNHEALTHY.contains(&state) {
            self.unhealthy_since.remove(job_id);
            return false;
        }
        // read the row and the watchdog again before acting
        let latest_job = m.get_job(job_id).filter(|r| !r.is_empty()).unwrap_or_else(|| job.clone());
        let latest_status = text(latest_job.get("status")).to_uppercase();
        if !ACTIVE.contains(&latest_status.as_str()) {
            self.unhealthy_since.remove(job_id);
            return false;
        }
        let blocking = Self::blocking_age(m, job_id);
        let entry_policy = self.registry.get(job_id).map(|e| e.policy);
        if let (true, Some(p), Some(age)) = (latest_status == "RUNNING" || latest_status == "PAUSING", entry_policy, blocking) {
            if age < p.recovery_timeout {
                // a worker still inside its bounded operation is not stopped
                let metadata = Map::from_iter([
                    ("recovery_verified".to_string(), json!(true)),
                    ("active_blocking_age".to_string(), json!(round2(age))),
                    ("recovery_deadline_seconds".to_string(), json!(p.recovery_timeout)),
                ]);
                self.registry.heartbeat(job_id, false, false, "blocking_worker_within_hard_deadline", Some(&metadata), now);
                self.unhealthy_since.remove(job_id);
                return false;
            }
        }
        let latest = match entry_policy {
            Some(_) => self.registry.evaluate(job_id, now, blocking, waiting_operation(&latest_job)),
            None => json!({"state": state, "reason": state}),
        };
        let latest_state = latest.get("state").and_then(Value::as_str).unwrap_or("").to_string();
        if !UNHEALTHY.contains(&latest_state.as_str()) {
            self.unhealthy_since.remove(job_id);
            return false;
        }
        let state = latest_state;
        let started = *self.unhealthy_since.entry(job_id.into()).or_insert(now);
        if state == RECOVERING && self.registry.get(job_id).is_some_and(|e| e.last_progress > started) {
            self.unhealthy_since.insert(job_id.into(), now);
            return false;
        }
        // a job that looks late because the whole application was frozen is not stuck
        if m.loop_stalled_since(started) {
            self.unhealthy_since.insert(job_id.into(), now);
            return false;
        }
        let elapsed = at_least_zero(now - started);
        if elapsed < self.grace() {
            return false;
        }
        // set before acting: a failing stop must not be retried every tick
        self.unhealthy_since.insert(job_id.into(), now + 10_000_000_000.0);
        let reason = latest.get("reason").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| state.clone());
        let message = format!("Watchdog remained {state} for {elapsed:.1}s without recovery ({reason})");
        if let Err(e) = m.stop_unrecovered(job_id, &message) {
            m.log(line(
                format!("Watchdog force-stop failed for {job_id}: {e}"),
                "ERROR",
                "watchdog.force_stop_failed",
                Some(job_id),
                Some(json!({"state": state, "elapsed_seconds": round2(elapsed)})),
            ));
        }
        true
    }

    /// `_tick`: one evaluation pass over the active jobs. An `Err` is the error Python raises out of it.
    pub fn tick(&mut self, m: &mut dyn Manager, now: f64) -> Result<(), String> {
        let active: Vec<(String, Row)> = m.active_jobs().into_iter().map(|j| (py_str(j.get("id").unwrap_or(&Value::Null)), j)).fold(Vec::new(), |mut acc, (id, j)| {
            // a dict keyed by id: a later row of the same id replaces the earlier one in its place
            match acc.iter_mut().find(|(k, _): &&mut (String, Row)| *k == id) {
                Some(slot) => slot.1 = j,
                None => acc.push((id, j)),
            }
            acc
        });
        self.active_jobs_cache = active.clone();

        // the Telegram connection matters only while transfer work depends on it
        let transfer_needed = active.iter().any(|(_, j)| {
            ["TELEGRAM_TRANSFER", "MEDIA_MANAGER", "UPLOAD_LOCAL"].contains(&text(j.get("job_type")).as_str())
                && ["RUNNING", "QUEUED", "PAUSING", "CANCEL_REQUESTED"].contains(&text(j.get("status")).as_str())
        });
        if self.registry.get(DEPENDENCY_TELEGRAM).is_none() {
            let metadata = Map::from_iter([("dependency".to_string(), json!("telegram"))]);
            self.registry.register(DEPENDENCY_TELEGRAM, "dependency", Some(TELEGRAM_DEPENDENCY_POLICY), metadata, now);
        }
        match m.telegram() {
            Some(tg) if tg.connected => {
                if tg.client_connected {
                    self.registry.heartbeat(DEPENDENCY_TELEGRAM, false, false, "telegram_connection_check", None, now);
                } else if transfer_needed {
                    let metadata = Map::from_iter([("status".to_string(), tg.status_text)]);
                    self.registry.fail(DEPENDENCY_TELEGRAM, "telegram_client_disconnected", Some(&metadata), now);
                }
            }
            tg if transfer_needed => {
                let status = tg.map(|t| t.status_text).unwrap_or_else(|| json!("unavailable"));
                let metadata = Map::from_iter([("status".to_string(), status)]);
                self.registry.fail(DEPENDENCY_TELEGRAM, "telegram_service_not_connected", Some(&metadata), now);
            }
            _ => self.registry.heartbeat(DEPENDENCY_TELEGRAM, false, false, "telegram_not_required", None, now),
        }

        // jobs created before the supervisor started
        for (jid, job) in &active {
            if self.registry.get(jid).is_none() {
                let job_type = job.get("job_type").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| "DEFAULT".into());
                self.registry.register_job(jid, &json!(job_type), false, now);
            }
        }
        self.pulse_live_parent_jobs(m, &active, true, now);

        // a job that reached a terminal state (and the Telegram dependency, which is never an active job) is let go
        for item in self.registry.snapshot(now) {
            let name = text(item.get("name"));
            if !name.is_empty() && !active.iter().any(|(j, _)| *j == name) {
                self.unregister_job(&name);
            }
        }

        let runner = m.runner();
        for (jid, job) in &active {
            let Some(policy) = self.registry.get(jid).map(|e| e.policy) else {
                continue;
            };
            let pipes = m.pipelines();
            let pipe = pipeline_for(&pipes, jid).cloned();
            let blocking = active_blocking_age(pipe.as_ref());
            let waiting = waiting_operation(job);
            if let Some(age) = blocking.filter(|a| *a < policy.recovery_timeout) {
                // a worker inside a native call cannot beat itself; its live call stands in for it
                let operation = cut(&text(pipe.as_ref().and_then(|p| p.get("last_operation"))), 120);
                let metadata = Map::from_iter([
                    ("recovery_verified".to_string(), json!(true)),
                    ("active_blocking_age".to_string(), json!(round2(age))),
                    ("active_blocking_operation".to_string(), json!(operation)),
                ]);
                self.registry.heartbeat(jid, false, false, "blocking_worker_heartbeat", Some(&metadata), now);
            }
            if idle_for_operator(jid, job, m.process_alive(jid), runner.as_ref()) {
                // paused with nothing executing: waiting for the operator, not stalled
                self.unhealthy_since.remove(jid);
                self.registry.heartbeat(jid, true, false, "paused_awaiting_operator", None, now);
                self.registry.evaluate(jid, now, None, true);
                continue;
            }
            self.registry.evaluate(jid, now, blocking, waiting);
            if let Some(r) = runner_for(runner.as_ref(), jid) {
                let age = runner_age(r)?;
                if age < policy.heartbeat_timeout {
                    let seq = r.get("seq").cloned().unwrap_or(json!(0));
                    let metadata = Map::from_iter([("runner_heartbeat_age".to_string(), json!(age)), ("runner_seq".to_string(), seq)]);
                    self.registry.heartbeat(jid, false, false, "transfer_runner_heartbeat", Some(&metadata), now);
                    self.registry.evaluate(jid, now, blocking, waiting);
                }
                // Python marks its local answer STALLED otherwise, then evaluates again below: nothing of it is kept
            }
            if let Some(alive) = m.process_alive(jid) {
                let status = text(job.get("status"));
                if !alive && ["RUNNING", "CANCEL_REQUESTED", "PAUSING"].contains(&status.as_str()) {
                    self.registry.fail(jid, "isolated_worker_exited", None, now);
                    m.update_job(
                        jid,
                        Map::from_iter([
                            ("status".to_string(), json!("FAILED")),
                            ("error".to_string(), json!("Watchdog: isolated worker exited unexpectedly")),
                            ("current_operation".to_string(), json!("Watchdog detected stopped worker")),
                        ]),
                    );
                    let details = json!({"job_type": job.get("job_type").cloned().unwrap_or(Value::Null)});
                    m.log(line("Watchdog detected an unexpected isolated worker exit".into(), "ERROR", "watchdog.failed", Some(jid), Some(details)));
                    continue;
                }
            }
            let result = self.registry.evaluate(jid, now, blocking, waiting);
            let state = result.get("state").and_then(Value::as_str).unwrap_or(UNKNOWN).to_string();
            if [DEGRADED, SUSPECTED, STALLED].contains(&state.as_str()) {
                let last_alert = self.last_alert.get(jid).copied().unwrap_or(0.0);
                if now - last_alert >= 30.0 {
                    self.last_alert.insert(jid.clone(), now);
                    let job_type = py_str(job.get("job_type").unwrap_or(&Value::Null));
                    let reason = py_str(&result["reason"]);
                    let details = json!({"watchdog": result, "pipeline": pipe.clone().unwrap_or_default()});
                    m.log(line(format!("Watchdog {}: {job_type} {jid} — {reason}", state.to_lowercase()), "WARN", "watchdog.alert", Some(jid), Some(details)));
                }
                // only a transfer runner that has visibly stopped beating is stopped; nothing is resumed automatically
                if state == STALLED {
                    if let Some(r) = runner_for(runner.as_ref(), jid) {
                        let hb_age = runner_age(r)?;
                        if hb_age >= policy.recovery_timeout {
                            let last = self.last_recovery.get(jid).copied().unwrap_or(0.0);
                            if now - last >= policy.recovery_timeout {
                                self.last_recovery.insert(jid.clone(), now);
                                self.registry.mark_action(jid, "safe_stop_transfer_runner", now);
                                if m.cancel(jid).is_ok() {
                                    let details = json!({"heartbeat_age": hb_age, "reason": result["reason"]});
                                    m.log(line("Watchdog safely stopped an unresponsive Telegram transfer runner".into(), "ERROR", "watchdog.recovery", Some(jid), Some(details)));
                                }
                            }
                        }
                    }
                }
            }
            self.enforce_unrecovered_grace(m, jid, job, &state, now);
        }
        Ok(())
    }

    /// One turn of `_run`: the tick between the supervisor's heartbeats; an error counts and the loop goes on.
    pub fn run_once(&mut self, m: &mut dyn Manager, mono: f64, wall: f64) {
        self.last_supervisor_heartbeat_mono = mono;
        self.last_supervisor_heartbeat_wall = wall;
        match self.tick(m, mono) {
            Ok(()) => {
                self.last_supervisor_heartbeat_mono = mono;
                self.last_supervisor_heartbeat_wall = wall;
                self.last_supervisor_success_mono = mono;
                self.last_supervisor_success_wall = wall;
                self.last_supervisor_error.clear();
            }
            Err(_) => {
                self.last_supervisor_heartbeat_mono = mono;
                self.last_supervisor_heartbeat_wall = wall;
                self.supervisor_error_count += 1;
                self.last_supervisor_error = "Watchdog cycle raised an exception; see application diagnostics".into();
            }
        }
    }

    /// `_enforce_jobs_independently`: the same grace, from a clock the event loop does not drive. Returns the stops to run on
    /// the loop.
    fn enforce_jobs_independently(&mut self, m: &mut dyn Manager, now: f64) -> Vec<(String, String)> {
        let active = self.active_jobs_cache.clone();
        self.pulse_live_parent_jobs(m, &active, false, now);
        let mut stops = Vec::new();
        for (jid, job) in &active {
            let status = text(job.get("status")).to_uppercase();
            if !ACTIVE.contains(&status.as_str()) {
                self.independent_unhealthy_since.remove(jid);
                self.independent_stop_requested.remove(jid);
                continue;
            }
            let blocking = Self::blocking_age(m, jid);
            if let (Some(policy), Some(age)) = (self.registry.get(jid).map(|e| e.policy), blocking) {
                if age < policy.recovery_timeout {
                    let pipes = m.pipelines();
                    let operation = cut(&text(pipeline_for(&pipes, jid).and_then(|p| p.get("last_operation"))), 120);
                    let metadata = Map::from_iter([
                        ("recovery_verified".to_string(), json!(true)),
                        ("active_blocking_age".to_string(), json!(round2(age))),
                        ("active_blocking_operation".to_string(), json!(operation)),
                    ]);
                    self.registry.heartbeat(jid, false, false, "independent_blocking_worker_alive", Some(&metadata), now);
                    let failed = self.registry.get(jid).is_some_and(|e| e.state == FAILED);
                    if (status == "RUNNING" || status == "PAUSING") && !failed {
                        self.independent_unhealthy_since.remove(jid);
                        self.independent_stop_requested.remove(jid);
                        continue;
                    }
                }
            }
            let result = self.registry.evaluate(jid, now, blocking, waiting_operation(job));
            let state = result.get("state").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(UNKNOWN).to_string();
            if !UNHEALTHY.contains(&state.as_str()) {
                self.independent_unhealthy_since.remove(jid);
                self.independent_stop_requested.remove(jid);
                continue;
            }
            let started = *self.independent_unhealthy_since.entry(jid.clone()).or_insert(now);
            if state == RECOVERING && self.registry.get(jid).is_some_and(|e| e.last_progress > started) {
                self.independent_unhealthy_since.insert(jid.clone(), now);
                continue;
            }
            let elapsed = at_least_zero(now - started);
            if elapsed < self.grace() || self.independent_stop_requested.contains(jid) {
                continue;
            }
            self.independent_stop_requested.insert(jid.clone());
            let why = result.get("reason").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| state.clone());
            stops.push((jid.clone(), format!("Independent watchdog observed {state} for {elapsed:.1}s without recovery ({why})")));
        }
        stops
    }

    /// One turn of `_independent_monitor_loop`: enforce the grace, and ask for the evaluation loop to be restarted when the
    /// event loop is responsive but the loop has not finished a pass for `task_recovery` seconds (at most once per that time).
    pub fn monitor_once(&mut self, m: &mut dyn Manager, mono: f64) -> MonitorPass {
        let task_timeout = self.settings.task_recovery.max(1.0);
        let loop_timeout = self.settings.event_loop_stale.max(1.0);
        let stops = self.enforce_jobs_independently(m, mono);
        let loop_age = at_least_zero(mono - self.last_loop_heartbeat_mono);
        let task_age = at_least_zero(mono - self.last_supervisor_success_mono);
        let cooldown_elapsed = self.last_task_recovery_mono == 0.0 || mono - self.last_task_recovery_mono >= task_timeout;
        let mut recover_task = false;
        if loop_age < (loop_timeout / 2.0).min(2.5) && task_age >= task_timeout && cooldown_elapsed && !self.restart_pending && !self.stopping {
            self.restart_pending = true;
            self.last_task_recovery_mono = mono;
            recover_task = true;
        }
        MonitorPass { stops, recover_task }
    }

    /// `_independent_stop_job_on_loop`: run one stop the monitor asked for.
    pub fn independent_stop(&mut self, m: &mut dyn Manager, job_id: &str, reason: &str) {
        let stopped = match m.stop_unrecovered(job_id, reason) {
            Ok(stopped) => {
                if stopped {
                    m.log(line(
                        "Independent watchdog stopped an unrecovered job".into(),
                        "ERROR",
                        "watchdog.independent_force_stop",
                        Some(job_id),
                        Some(json!({"reason": reason})),
                    ));
                }
                stopped
            }
            Err(e) => {
                m.log(line(format!("Independent watchdog stop failed: {e}"), "ERROR", "watchdog.independent_force_stop_failed", Some(job_id), None));
                false
            }
        };
        if !stopped {
            self.independent_stop_requested.remove(job_id);
        }
    }

    /// `_begin_watchdog_task_recovery` and `_recover_watchdog_task`: the old evaluation loop is cancelled and a new one started
    /// (unless the app is stopping).
    pub fn recover_task(&mut self, m: &mut dyn Manager, mono: f64, wall: f64) {
        if !self.stopping {
            self.last_supervisor_heartbeat_mono = mono;
            self.last_supervisor_heartbeat_wall = wall;
            m.log(line("Watchdog task restarted by independent monitor".into(), "ERROR", "watchdog.task_restarted", None, None));
        }
        self.restart_pending = false;
    }

    /// `snapshot`: the health of every watched item (active jobs evaluated with their blocking calls and waits), the counts,
    /// the monitor's clocks and settings. `event_loop` is the stall guard's own snapshot.
    pub fn snapshot(&mut self, m: &dyn Manager, mono: f64, wall: f64, event_loop: Value) -> Value {
        let raw = self.registry.snapshot(mono);
        let cache = self.active_jobs_cache.clone();
        let jobs: Vec<Value> = raw
            .into_iter()
            .map(|item| {
                let name = text(item.get("name"));
                match cache.iter().find(|(j, _)| *j == name) {
                    Some((_, row)) if item.get("kind").and_then(Value::as_str) == Some("job") => self.evaluate_job(m, &name, row, mono),
                    _ => item,
                }
            })
            .collect();
        let order = [HEALTHY, WAITING, DEGRADED, SUSPECTED, STALLED, FAILED, RECOVERING, UNKNOWN];
        let mut counts: Map<String, Value> = order.iter().map(|s| (s.to_string(), json!(0))).collect();
        for item in &jobs {
            let state = py_str(&item["state"]);
            let n = counts.get(&state).and_then(Value::as_i64).unwrap_or(0);
            counts.insert(state, json!(n + 1));
        }
        let count = |s: &str| counts.get(s).and_then(Value::as_i64).unwrap_or(0);
        let overall = [FAILED, STALLED, SUSPECTED, DEGRADED].into_iter().find(|s| count(s) > 0).unwrap_or(HEALTHY);
        let grace = self.grace();
        let kinds = [
            "ASSET_PREFETCH",
            "BACKUP_CREATE",
            "CONTENT_AUTOMATION",
            "DEFAULT",
            "ENTITY_IMAGE_SYNC",
            "MEDIA_MANAGER",
            "METADATA_ASSETS",
            "METADATA_CHANNEL_PIPELINE",
            "METADATA_SYNC",
            "PREVIEW_PREFETCH",
            "SUGGESTION_SCAN",
            "TELEGRAM_TRANSFER",
            "THUMBNAIL_INDEXER",
            "UPLOAD_LOCAL",
        ];
        let s = self.settings;
        json!({
            "overall": overall,
            "counts": counts,
            "jobs": jobs,
            "event_loop": event_loop,
            "monitor": {
                "loop_heartbeat_age": round2(at_least_zero(wall - self.last_loop_heartbeat_wall)),
                "watchdog_task_heartbeat_age": round2(at_least_zero(mono - self.last_supervisor_heartbeat_mono)),
                "watchdog_success_age": round2(at_least_zero(mono - self.last_supervisor_success_mono)),
                "watchdog_error_count": self.supervisor_error_count,
                "watchdog_last_error": cut(&self.last_supervisor_error, 240),
                "independent_monitor_error_count": self.independent_monitor_error_count,
                "independent_monitor_last_error": cut(&self.independent_monitor_last_error, 240),
                "enforcement": "independent_thread",
                "event_loop_stale_after_seconds": s.event_loop_stale,
                "watchdog_task_recovery_after_seconds": s.task_recovery,
                "watchdog_task_restart_after_seconds": s.task_enforcer,
                "publisher_stale_after_seconds": s.publisher_stale,
                "job_unhealthy_grace_seconds": grace,
                "job_unhealthy_grace_seconds_by_type": kinds.iter().map(|k| (k.to_string(), json!(grace))).collect::<Map<_, _>>(),
            },
            "interval_seconds": s.supervisor_interval,
        })
    }
}
