//! The job watchdog's clocks and what it reads off a job (`core/watchdogs.py`: `WatchdogPolicy`, `DEFAULT_POLICIES`,
//! `WatchdogRegistry`, and the observation helpers of `WatchdogManager`).
//!
//! A watched item keeps three clocks: its heartbeat (it is still servicing its loop), its progress (useful work moved) and its
//! activity (it did something, not necessarily useful). `Registry::evaluate` turns their ages into a health state, with the
//! per-job-type thresholds of `policy_for`. Times are the caller's monotonic clock, passed in, so the Rust manager can run the
//! same rules on its own timer. `tests/watchdog.rs` replays what Python did (`tools/parity/gen_watchdog_vectors.py`).

use serde_json::{json, Map, Value};

use crate::manager_policy::{py_str, truthy};
use crate::orchestrator::parse_iso;

pub const HEALTHY: &str = "HEALTHY";
pub const DEGRADED: &str = "DEGRADED";
pub const SUSPECTED: &str = "SUSPECTED";
pub const STALLED: &str = "STALLED";
pub const WAITING: &str = "WAITING";
pub const FAILED: &str = "FAILED";
pub const RECOVERING: &str = "RECOVERING";
pub const UNKNOWN: &str = "UNKNOWN";

/// `DEFAULT_UNRECOVERED_GRACE_SECONDS`: how long an active job may stay unhealthy before the watchdog stops it.
pub const DEFAULT_UNRECOVERED_GRACE_SECONDS: f64 = 60.0;

/// `_unrecovered_grace_seconds`: the configured grace (`WATCHDOG_UNRECOVERED_GRACE_SECONDS`), at least a second, the same
/// for every kind of job.
pub fn unrecovered_grace_seconds(configured: f64) -> f64 {
    // Python's max(1.0, x) keeps 1.0 for a NaN
    if configured > 1.0 {
        configured
    } else {
        1.0
    }
}

/// `WatchdogPolicy`: the timing thresholds of one watchdog, in seconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Policy {
    pub heartbeat_warn: f64,
    pub heartbeat_timeout: f64,
    pub progress_warn: f64,
    pub progress_timeout: f64,
    pub suspect_after: f64,
    pub recovery_timeout: f64,
    pub startup_grace: f64,
}

impl Default for Policy {
    fn default() -> Self {
        Policy { heartbeat_warn: 15.0, heartbeat_timeout: 45.0, progress_warn: 90.0, progress_timeout: 180.0, suspect_after: 120.0, recovery_timeout: 600.0, startup_grace: 15.0 }
    }
}

const fn policy(hw: f64, ht: f64, pw: f64, pt: f64, rt: f64) -> Policy {
    Policy { heartbeat_warn: hw, heartbeat_timeout: ht, progress_warn: pw, progress_timeout: pt, suspect_after: 120.0, recovery_timeout: rt, startup_grace: 15.0 }
}

/// `DEFAULT_POLICIES[job_type]`, or the default policy for any other name.
pub fn policy_for(job_type: &str) -> Policy {
    match job_type {
        // backups spend a long time copying and verifying: strict heartbeats, long progress
        "BACKUP_CREATE" => Policy { suspect_after: 300.0, startup_grace: 20.0, ..policy(30.0, 120.0, 300.0, 1800.0, 3600.0) },
        "TELEGRAM_TRANSFER" | "MEDIA_MANAGER" => policy(20.0, 60.0, 120.0, 300.0, 900.0),
        "UPLOAD_LOCAL" | "ASSET_PREFETCH" => policy(20.0, 90.0, 180.0, 600.0, 1200.0),
        "CONTENT_AUTOMATION" | "METADATA_ASSETS" | "METADATA_SYNC" | "SUGGESTION_SCAN" | "ENTITY_IMAGE_SYNC" => policy(30.0, 120.0, 300.0, 900.0, 1800.0),
        "THUMBNAIL_INDEXER" => policy(20.0, 90.0, 180.0, 900.0, 1500.0),
        "METADATA_CHANNEL_PIPELINE" => policy(30.0, 120.0, 300.0, 1800.0, 2400.0),
        "PREVIEW_PREFETCH" => policy(30.0, 120.0, 300.0, 1200.0, 1800.0),
        _ => Policy::default(),
    }
}

/// The policy of the Telegram connection's watchdog (`dependency:telegram`, registered by the supervisor's tick).
pub const TELEGRAM_DEPENDENCY_POLICY: Policy =
    Policy { heartbeat_warn: 10.0, heartbeat_timeout: 30.0, progress_warn: 30.0, progress_timeout: 60.0, suspect_after: 120.0, recovery_timeout: 120.0, startup_grace: 5.0 };

/// `WatchdogEntry`: the record of one watched item.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub name: String,
    pub kind: String,
    pub policy: Policy,
    pub started_at: f64,
    pub last_heartbeat: f64,
    pub last_progress: f64,
    pub last_activity: f64,
    pub heartbeat_count: i64,
    pub progress_count: i64,
    pub consecutive_failures: i64,
    pub state: &'static str,
    pub last_reason: String,
    pub last_action: String,
    /// `0.0` until an action is marked (Python tests it for truth).
    pub last_action_at: f64,
    pub recovery_generation: i64,
    pub metadata: Map<String, Value>,
}

impl Entry {
    fn new(name: &str, kind: &str, policy: Policy, metadata: Map<String, Value>, now: f64) -> Self {
        Entry {
            name: name.into(),
            kind: kind.into(),
            policy,
            started_at: now,
            last_heartbeat: now,
            last_progress: now,
            last_activity: now,
            heartbeat_count: 0,
            progress_count: 0,
            consecutive_failures: 0,
            state: UNKNOWN,
            last_reason: "starting".into(),
            last_action: String::new(),
            last_action_at: 0.0,
            recovery_generation: 0,
            metadata,
        }
    }
}

/// Python's `round(x, 2)`.
pub(crate) fn round2(x: f64) -> f64 {
    format!("{x:.2}").parse().unwrap_or(x)
}

/// Python's `max(0.0, x)`.
pub(crate) fn at_least_zero(x: f64) -> f64 {
    if x > 0.0 {
        x
    } else {
        0.0
    }
}

pub(crate) fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// `WatchdogRegistry`: the clocks of every watched item, in the order they were first registered.
#[derive(Debug, Default, Clone)]
pub struct Registry {
    items: Vec<Entry>,
}

impl Registry {
    pub fn entries(&self) -> &[Entry] {
        &self.items
    }

    /// `register`: a fresh record (all clocks at `now`), replacing one of that name in its place.
    pub fn register(&mut self, name: &str, kind: &str, policy: Option<Policy>, metadata: Map<String, Value>, now: f64) -> &mut Entry {
        let entry = Entry::new(name, kind, policy.unwrap_or_default(), metadata, now);
        let at = match self.items.iter().position(|e| e.name == name) {
            Some(i) => {
                self.items[i] = entry;
                i
            }
            None => {
                self.items.push(entry);
                self.items.len() - 1
            }
        };
        &mut self.items[at]
    }

    pub fn unregister(&mut self, name: &str) {
        self.items.retain(|e| e.name != name);
    }

    pub fn get(&self, name: &str) -> Option<&Entry> {
        self.items.iter().find(|e| e.name == name)
    }

    fn get_or_register(&mut self, name: &str, now: f64) -> &mut Entry {
        match self.items.iter().position(|e| e.name == name) {
            Some(i) => &mut self.items[i],
            None => self.register(name, "component", None, Map::new(), now),
        }
    }

    /// `heartbeat`: the item is alive; with `progress` it also moved (which is activity too), with `activity` it did something.
    /// An unknown name is registered as a component first. A degraded, stalled or unknown item becomes healthy, and a
    /// recovering one does only when the metadata says the recovery was verified.
    pub fn heartbeat(&mut self, name: &str, progress: bool, activity: bool, reason: &str, metadata: Option<&Map<String, Value>>, now: f64) {
        let item = self.get_or_register(name, now);
        item.last_heartbeat = now;
        item.heartbeat_count += 1;
        item.last_reason = reason.into();
        item.consecutive_failures = 0;
        if progress {
            item.last_progress = now;
            item.last_activity = now;
            item.progress_count += 1;
        } else if activity {
            item.last_activity = now;
        }
        if let Some(m) = metadata {
            item.metadata.extend(m.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        let recovery_verified = metadata.and_then(|m| m.get("recovery_verified")).is_some_and(truthy);
        if [DEGRADED, STALLED, UNKNOWN].contains(&item.state) || (item.state == RECOVERING && recovery_verified) {
            item.state = HEALTHY;
        }
    }

    /// `progress`: a heartbeat with progress.
    pub fn progress(&mut self, name: &str, reason: &str, metadata: Option<&Map<String, Value>>, now: f64) {
        self.heartbeat(name, true, true, reason, metadata, now);
    }

    /// `fail`: the item failed (an unknown name is registered first, at `now`).
    pub fn fail(&mut self, name: &str, reason: &str, metadata: Option<&Map<String, Value>>, now: f64) {
        let item = self.get_or_register(name, now);
        item.consecutive_failures += 1;
        item.last_reason = cut(reason, 300);
        item.state = FAILED;
        if let Some(m) = metadata {
            item.metadata.extend(m.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
    }

    /// `mark_action`: the watchdog acted on a known item, which is now recovering.
    pub fn mark_action(&mut self, name: &str, action: &str, now: f64) {
        if let Some(item) = self.items.iter_mut().find(|e| e.name == name) {
            item.last_action = cut(action, 200);
            item.last_action_at = now;
            item.recovery_generation += 1;
            item.state = RECOVERING;
        }
    }

    /// `evaluate`: classify an item from the ages of its clocks, and keep the state and reason it was given. A failed or
    /// recovering item keeps its state. `active_blocking_age` is the age of a blocking call the job's worker is executing
    /// now, `waiting` says the job waits for something legitimate.
    pub fn evaluate(&mut self, name: &str, now: f64, active_blocking_age: Option<f64>, waiting: bool) -> Value {
        let Some(item) = self.items.iter_mut().find(|e| e.name == name) else {
            return json!({"name": name, "state": UNKNOWN, "reason": "not_registered"});
        };
        let age_hb = at_least_zero(now - item.last_heartbeat);
        let age_prog = at_least_zero(now - item.last_progress);
        let age_activity = at_least_zero(now - item.last_activity);
        let since_start = at_least_zero(now - item.started_at);
        let p = item.policy;
        if item.state != FAILED && item.state != RECOVERING {
            let (state, reason) = if since_start < p.startup_grace {
                (UNKNOWN, "startup_grace")
            } else if waiting {
                if age_hb <= p.heartbeat_timeout {
                    (WAITING, "waiting")
                } else {
                    (STALLED, "heartbeat_timeout_while_waiting")
                }
            } else if active_blocking_age.is_some_and(|a| (0.0..p.recovery_timeout).contains(&a)) {
                // a worker inside a bounded blocking call is alive, up to the job's hard deadline
                (HEALTHY, "blocking_worker_alive_within_deadline")
            } else if age_hb >= p.heartbeat_timeout {
                (STALLED, "heartbeat_timeout")
            } else if age_activity >= p.suspect_after || age_prog >= p.progress_timeout {
                if age_prog >= p.progress_timeout {
                    (STALLED, "progress_timeout")
                } else if age_activity >= p.recovery_timeout {
                    (STALLED, "activity_timeout")
                } else {
                    (SUSPECTED, "no_activity")
                }
            } else if age_hb >= p.heartbeat_warn {
                (DEGRADED, "heartbeat_lag")
            } else if age_activity >= p.progress_warn {
                (DEGRADED, "activity_lag")
            } else {
                (HEALTHY, "ok")
            };
            item.state = state;
            item.last_reason = reason.into();
        }
        json!({
            "name": item.name,
            "kind": item.kind,
            "state": item.state,
            "reason": item.last_reason,
            "heartbeat_age": round2(age_hb),
            "progress_age": round2(age_prog),
            "activity_age": round2(age_activity),
            "heartbeat_count": item.heartbeat_count,
            "progress_count": item.progress_count,
            "consecutive_failures": item.consecutive_failures,
            "last_action": item.last_action,
            "last_action_age": if item.last_action_at != 0.0 { json!(round2(at_least_zero(now - item.last_action_at))) } else { Value::Null },
            "recovery_generation": item.recovery_generation,
            "metadata": item.metadata,
        })
    }

    /// `snapshot`: every item evaluated, with nothing known about blocking calls or waits.
    pub fn snapshot(&mut self, now: f64) -> Vec<Value> {
        let names: Vec<String> = self.items.iter().map(|e| e.name.clone()).collect();
        names.iter().map(|n| self.evaluate(n, now, None, false)).collect()
    }

    /// `WatchdogManager.register_job`: a job's clock with its kind's policy. A job already watched keeps its clocks and policy
    /// unless `replace` (only the manager starts a fresh clock; parts of a running job must not reset it).
    pub fn register_job(&mut self, job_id: &str, job_type: &Value, replace: bool, now: f64) {
        if !replace && self.get(job_id).is_some() {
            return;
        }
        let raw = if truthy(job_type) { py_str(job_type) } else { "DEFAULT".into() };
        let mut normalized = raw.trim().to_uppercase();
        if normalized.is_empty() {
            normalized = "DEFAULT".into();
        }
        let policy = policy_for(&normalized);
        let metadata = Map::from_iter([("job_type".to_string(), json!(normalized))]);
        self.register(job_id, "job", Some(policy), metadata, now);
    }
}

// ---- what the watchdog reads off a job ------------------------------------------------------------------------------------------

/// `str(value or "")`.
pub(crate) fn text(v: Option<&Value>) -> String {
    match v {
        Some(v) if truthy(v) => py_str(v),
        _ => String::new(),
    }
}

/// Python's `int(value)` where `None` stands for the `TypeError` or `ValueError` it raises.
fn py_int(v: &Value) -> Option<i128> {
    match v {
        Value::Bool(b) => Some(i128::from(*b)),
        Value::Number(n) => match n.as_i64() {
            Some(i) => Some(i128::from(i)),
            None => n.as_u64().map(i128::from).or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i128)),
        },
        Value::String(s) => {
            let t = s.trim();
            let (sign, digits) = match t.strip_prefix('-') {
                Some(rest) => (-1, rest),
                None => (1, t.strip_prefix('+').unwrap_or(t)),
            };
            if digits.starts_with('_') || digits.ends_with('_') || digits.contains("__") {
                return None;
            }
            let plain: String = digits.chars().filter(|c| *c != '_').collect();
            if !plain.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            plain.parse::<i128>().ok().map(|n| sign * n)
        }
        _ => None,
    }
}

/// Python's `float(value)` where `None` stands for the `TypeError` or `ValueError` it raises.
pub(crate) fn py_float(v: &Value) -> Option<f64> {
    match v {
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let t = s.trim();
            let body = t.strip_prefix(['-', '+']).unwrap_or(t).to_ascii_lowercase();
            let negative = t.starts_with('-');
            let special = match body.as_str() {
                "inf" | "infinity" => Some(f64::INFINITY),
                "nan" => Some(f64::NAN),
                _ => None,
            };
            if let Some(x) = special {
                return Some(if negative { -x } else { x });
            }
            // underscores only between digits
            let chars: Vec<char> = t.chars().collect();
            for (i, c) in chars.iter().enumerate() {
                if *c == '_' && !(i > 0 && chars[i - 1].is_ascii_digit() && chars.get(i + 1).is_some_and(|n| n.is_ascii_digit())) {
                    return None;
                }
            }
            let plain: String = t.chars().filter(|c| *c != '_').collect();
            if plain.chars().any(|c| c.is_ascii_alphabetic() && c != 'e' && c != 'E') {
                return None;
            }
            plain.parse().ok()
        }
        _ => None,
    }
}

/// `_pipeline_for`: the first worker pipeline of this job in `pipeline_snapshot()`.
pub fn pipeline_for<'a>(pipelines: &'a [Value], job_id: &str) -> Option<&'a Map<String, Value>> {
    pipelines.iter().filter_map(Value::as_object).find(|p| p.get("job_id").and_then(Value::as_str) == Some(job_id))
}

/// `_active_blocking_age`: the age of the blocking call the job's worker is executing now, or `None` when none is (an idle
/// pipeline's zero age is not a live call) or the observation cannot be read.
pub fn active_blocking_age(observation: Option<&Map<String, Value>>) -> Option<f64> {
    let get = |k: &str| observation.and_then(|o| o.get(k)).filter(|v| truthy(v));
    let active = match get("active_blocking") {
        Some(v) => py_int(v)?,
        None => 0,
    };
    let age = match get("active_blocking_age") {
        Some(v) => py_float(v)?,
        None => 0.0,
    };
    let age = at_least_zero(age);
    (active > 0).then_some(age)
}

/// `_job_detail`: the job's detail as an object, `{}` for anything else.
pub fn job_detail(job: &Map<String, Value>) -> Map<String, Value> {
    match job.get("detail").filter(|v| truthy(v)) {
        None => Map::new(),
        Some(Value::String(s)) => match serde_json::from_str(s) {
            Ok(Value::Object(o)) => o,
            _ => Map::new(),
        },
        Some(Value::Object(o)) => o.clone(),
        // the column is text; a list or a number (never stored) gives {} here, as a number does in Python
        Some(_) => Map::new(),
    }
}

/// `_parent_job_id`: the parent named in the job's detail (`parent_job_id`, or the older `parent_transfer_job_id`), or else
/// the parent of the live supervision record (`supervised` is the manager's `supervised_child(job_id)`).
pub fn parent_job_id(job: &Map<String, Value>, supervised: &dyn Fn(&str) -> Option<Value>) -> String {
    let detail = job_detail(job);
    let named = detail.get("parent_job_id").filter(|v| truthy(v)).or_else(|| detail.get("parent_transfer_job_id"));
    let parent = text(named).trim().to_string();
    if !parent.is_empty() {
        return parent;
    }
    let id = job.get("id").filter(|v| truthy(v)).or_else(|| job.get("job_id"));
    let job_id = text(id).trim().to_string();
    if job_id.is_empty() {
        return String::new();
    }
    match supervised(&job_id) {
        Some(Value::Object(record)) => text(record.get("parent_job_id")).trim().to_string(),
        _ => String::new(),
    }
}

/// `_execution_is_live`: the job is RUNNING or PAUSING, its task or isolated process is alive, the manager's execution for it
/// has the row's execution id, and its lease (the row's, or else the execution's) has not expired. A lease Python cannot read
/// is ignored. `now_us` is the UTC clock in microseconds.
pub fn execution_is_live(job: &Map<String, Value>, task_alive: bool, process_alive: bool, execution: Option<&Value>, now_us: i128) -> bool {
    let status = text(job.get("status")).to_uppercase();
    if status != "RUNNING" && status != "PAUSING" {
        return false;
    }
    if !(task_alive || process_alive) {
        return false;
    }
    let execution = execution.and_then(Value::as_object);
    let row_execution_id = text(job.get("execution_id")).trim().to_string();
    let live_execution_id = text(execution.and_then(|e| e.get("execution_id"))).trim().to_string();
    if row_execution_id.is_empty() || live_execution_id != row_execution_id {
        return false;
    }
    let lease = job.get("lease_expires_at").filter(|v| truthy(v)).or_else(|| execution.and_then(|e| e.get("lease_expires_at")));
    let lease = text(lease).trim().to_string();
    if !lease.is_empty() {
        if let Some(expiry) = parse_iso(&lease) {
            if expiry <= now_us {
                return false;
            }
        }
    }
    true
}

/// `_waiting_operation`: the job waits for something legitimate (paused, stopping, an operation that says it waits, a waiting
/// admission, dependency, worker or current state, or Content Automation polling qBittorrent), so heartbeat lag is not a stall.
pub fn waiting_operation(job: &Map<String, Value>) -> bool {
    let status = text(job.get("status")).to_uppercase();
    let op = text(job.get("current_operation")).to_lowercase();
    if ["PAUSED", "PAUSING", "CANCEL_REQUESTED"].contains(&status.as_str()) || op.starts_with("waiting") || op.contains("waiting for") {
        return true;
    }
    let job_type = text(job.get("job_type")).to_uppercase();
    for field in ["admission_state", "dependency_state", "worker_state", "current_state"] {
        let state = text(job.get(field)).trim().to_lowercase();
        if ["waiting", "queued", "idle", "polling", "metadata_wait", "waiting_dependency"].contains(&state.as_str()) {
            return true;
        }
    }
    job_type == "CONTENT_AUTOMATION" && op.contains("qbittorrent") && ["wait", "queue", "poll", "metadata", "checking", "idle", "paused", "stalled"].iter().any(|t| op.contains(t))
}

/// `_idle_for_operator`: a PAUSED, INTERRUPTED or RECOVERING job with no live isolated process and no running transfer runner
/// of its own waits for the operator, not for a worker. `runner` is the transfer runner's snapshot.
pub fn idle_for_operator(job_id: &str, job: &Map<String, Value>, process_alive: Option<bool>, runner: Option<&Value>) -> bool {
    let status = text(job.get("status"));
    if !["PAUSED", "INTERRUPTED", "RECOVERING"].contains(&status.as_str()) {
        return false;
    }
    // a process whose liveness cannot be read counts as not alive
    if process_alive == Some(true) {
        return false;
    }
    if let Some(Value::Object(r)) = runner.filter(|r| truthy(r)) {
        if text(r.get("job_id")) == job_id && r.get("running").is_some_and(truthy) {
            return false;
        }
    }
    true
}
