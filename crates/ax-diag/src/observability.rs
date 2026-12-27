//! `core/observability.py`: the bounded in-memory diagnostic ledger.
//!
//! The ledger keeps the recent structured events (with repeats folded together), the recent errors, counters by level, event,
//! component and error fingerprint, and the HTTP telemetry window. Python keeps all of this in module globals; here it is one
//! [`Ledger`] value, and the clock, the request context and the caller are passed in by the host.
//!
//! The request context itself (`set_context`, `operation_context`, `span`) stays with the host: it is task-local state, not ledger
//! state.

use crate::py::{get, get_in, get_or_empty, head, isdigit, or, py_round, py_round_int, py_str, splitlines, str_or, strip, truthy, PyError, R};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};

/// `config.DIAGNOSTICS_RECENT_EVENT_LIMIT`'s default.
pub const DEFAULT_MAX_RECENT: usize = 600;
/// `_MAX_ERRORS`.
pub const DEFAULT_MAX_ERRORS: usize = 100;
/// `_HTTP_SAMPLE_CAPACITY`: the latency samples kept.
pub const HTTP_SAMPLE_CAPACITY: usize = 1000;

/// The ledger's limits, from `config`.
#[derive(Debug, Clone, PartialEq)]
pub struct LedgerConfig {
    pub max_recent: usize,
    pub max_errors: usize,
    /// `DIAGNOSTICS_DEDUP_WINDOW_SECONDS`: a repeat of an event within this many seconds of the last one is folded into it.
    pub dedup_window: f64,
    /// `DIAGNOSTICS_INCIDENT_WINDOW_SECONDS`, reported in the incident analysis.
    pub incident_window: f64,
}

impl Default for LedgerConfig {
    fn default() -> Self {
        Self { max_recent: DEFAULT_MAX_RECENT, max_errors: DEFAULT_MAX_ERRORS, dedup_window: 60.0, incident_window: 15.0 }
    }
}

/// A `collections.Counter`: counts by key, in the order keys were first counted.
#[derive(Debug, Clone, Default)]
struct Counter {
    keys: Vec<String>,
    counts: HashMap<String, i64>,
}

impl Counter {
    fn add(&mut self, key: &str) {
        match self.counts.get_mut(key) {
            Some(n) => *n += 1,
            None => {
                self.keys.push(key.to_string());
                self.counts.insert(key.to_string(), 1);
            }
        }
    }

    fn items(&self) -> Vec<(&str, i64)> {
        self.keys.iter().map(|k| (k.as_str(), self.counts[k])).collect()
    }

    /// `dict(counter)`.
    fn to_map(&self) -> Map<String, Value> {
        self.items().into_iter().map(|(k, n)| (k.to_string(), json!(n))).collect()
    }

    /// `dict(counter.most_common(n))`: the highest counts first, ties in the order they were first counted.
    fn most_common(&self, n: usize) -> Map<String, Value> {
        let mut items = self.items();
        items.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
        items.into_iter().take(n).map(|(k, count)| (k.to_string(), json!(count))).collect()
    }

    fn total(&self) -> i64 {
        self.counts.values().sum()
    }
}

/// A `deque(maxlen=...)`.
fn push_bounded<T>(deque: &mut VecDeque<T>, cap: usize, item: T) {
    if cap == 0 {
        return;
    }
    if deque.len() == cap {
        deque.pop_front();
    }
    deque.push_back(item);
}

/// `list(deque)[-max(1, min(limit, cap)):]`.
fn tail<T: Clone>(deque: &VecDeque<T>, limit: i64, cap: usize) -> Vec<T> {
    let keep = limit.min(cap as i64).max(1) as usize;
    deque.iter().skip(deque.len().saturating_sub(keep)).cloned().collect()
}

/// The ledger: Python's module globals, minus the request context.
#[derive(Debug, Clone)]
pub struct Ledger {
    config: LedgerConfig,
    started: f64,
    recent: VecDeque<Map<String, Value>>,
    error_recent: VecDeque<Value>,
    levels: Counter,
    events: Counter,
    components: Counter,
    error_fingerprints: Counter,
    duplicates: Counter,
    last_event: HashMap<String, (f64, i64)>,
    http_total: i64,
    http_errors: i64,
    http_by_method: Counter,
    http_by_status: Counter,
    http_by_path: Counter,
    http_latency_ms: VecDeque<f64>,
    http_started_at: String,
}

/// `parse_traceparent`: the trace and span ids of a W3C `traceparent` header, or `None` when it is not a valid version-00 one.
pub fn parse_traceparent(value: Option<&str>) -> Option<(String, String)> {
    let raw = strip(value.unwrap_or(""));
    let parts: Vec<&str> = raw.split('-').collect();
    if parts.len() != 4 || parts[0] != "00" {
        return None;
    }
    let (trace_id, span_id) = (parts[1], parts[2]);
    if trace_id.chars().count() != 32 || span_id.chars().count() != 16 {
        return None;
    }
    if trace_id == "0".repeat(32) || span_id == "0".repeat(16) {
        return None;
    }
    if !crate::py::parses_as_hex(trace_id) || !crate::py::parses_as_hex(span_id) {
        return None;
    }
    Some((trace_id.to_string(), span_id.to_string()))
}

/// `_normalize_http_path`: the path without its query or fragment, with ids folded to `:id` so the path counters stay bounded.
pub fn normalize_http_path(path: &str) -> String {
    let raw = if path.is_empty() { "/" } else { path };
    let raw = raw.split('?').next().unwrap_or("");
    let raw = raw.split('#').next().unwrap_or("");
    let normalized: Vec<&str> = raw
        .split('/')
        .filter(|p| !p.is_empty())
        .map(|part| {
            let id_like = part.chars().count() >= 16 && part.chars().all(|c| "0123456789abcdefABCDEF-".contains(c));
            if isdigit(part) || id_like {
                ":id"
            } else {
                head(part, 80)
            }
        })
        .collect();
    if normalized.is_empty() {
        "/".into()
    } else {
        format!("/{}", normalized.join("/"))
    }
}

/// `error_fingerprint`: a short stable id for an error, from the event, the error type, the last eight traceback lines and the start
/// of the message.
pub fn error_fingerprint(event: &str, error_type: &str, message: &str, traceback_text: &str) -> String {
    let lines: Vec<&str> = splitlines(traceback_text).into_iter().map(strip).filter(|x| !x.is_empty()).collect();
    let tail = lines[lines.len().saturating_sub(8)..].join("\n");
    let seed = format!("{event}|{error_type}|{tail}|{}", head(message, 240));
    let digest = Sha256::digest(seed.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect::<String>()[..16].to_string()
}

/// `_classify`: `(outcome, severity)` for an event, without changing its level.
pub fn classify(level: &str, event: &str, message: &str) -> (String, String) {
    let lv = level.to_uppercase();
    let name = event.to_lowercase();
    let msg = message.to_lowercase();
    let mentions = |words: &[&str]| words.iter().any(|x| name.contains(x) || msg.contains(x));
    let pair = |outcome: &str, severity: &str| (outcome.to_string(), severity.to_string());
    match lv.as_str() {
        "CRITICAL" | "FATAL" => pair("FATAL", "CRITICAL"),
        "ERROR" => pair("FAILURE", "ERROR"),
        "WARN" if mentions(&["timeout", "retry", "reconnect", "floodwait", "waiting", "degraded"]) => pair("TRANSIENT", "WARN"),
        "WARN" => pair("DEGRADED", "WARN"),
        "SUCCESS" => pair("SUCCESS", "INFO"),
        _ if mentions(&["cancelled", "canceled", "no_match", "not_authorized", "login_required"]) => pair("EXPECTED", "INFO"),
        _ if [".completed", ".success", ".ready"].iter().any(|end| name.ends_with(end)) => ("SUCCESS".into(), lv),
        _ => ("INFO".into(), lv),
    }
}

/// `_event_key`: what makes two events repeats of each other.
fn event_key(event: &Map<String, Value>) -> R<String> {
    let fp = str_or(get_or_empty(event.get("error"), "fingerprint")?, "");
    if !fp.is_empty() {
        return Ok(format!("error:{fp}"));
    }
    let job = match event.get("job_id") {
        Some(v) if truthy(v) => py_str(v),
        _ => str_or(get_or_empty(event.get("context"), "job_id")?, "-"),
    };
    Ok(format!(
        "event:{}|{}|{}|{job}",
        str_or(event.get("event"), "application"),
        str_or(event.get("level"), "INFO"),
        head(&str_or(event.get("message"), ""), 240),
    ))
}

fn value_of(v: Option<&Value>) -> Value {
    v.cloned().unwrap_or(Value::Null)
}

fn upper_str(v: Option<&Value>) -> String {
    str_or(v, "").to_uppercase()
}

/// `_incident_analysis`: incidents grouped by fingerprint (or event), from the events at hand. Raises `AttributeError` where Python
/// does: an error-class event whose `error` is set but not a dict, or an incident's first event with no `launch_id` and a context that
/// is set but not a dict (the ledger can hold one: `ingest` keeps the event before its context is read).
pub fn incident_analysis(events: &[Map<String, Value>], window: f64) -> R<Value> {
    let mut errors: Vec<&Map<String, Value>> = events
        .iter()
        .filter(|e| {
            matches!(upper_str(e.get("outcome")).as_str(), "FAILURE" | "FATAL" | "DEGRADED" | "TRANSIENT") || matches!(upper_str(e.get("level")).as_str(), "ERROR" | "CRITICAL")
        })
        .collect();
    errors.sort_by_key(|e| str_or(e.get("ts"), ""));
    // every error-class event's key is read (the first loop and the grouping), so one that cannot be read raises
    let keys: Vec<String> = errors.iter().map(|e| Ok(str_or(or(get_or_empty(e.get("error"), "fingerprint")?, e.get("event")), "unknown"))).collect::<R<_>>()?;
    let mut incidents = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for key in &keys {
        if !seen.insert(key.clone()) {
            continue;
        }
        let group: Vec<&Map<String, Value>> = errors.iter().zip(&keys).filter(|(_, k)| *k == key).map(|(e, _)| *e).collect();
        let (first, last) = (group[0], group[group.len() - 1]);
        let launch = match first.get("launch_id") {
            Some(v) if truthy(v) => Some(v),
            _ => get_or_empty(first.get("context"), "launch_id")?,
        };
        let mut row = Map::new();
        row.insert("fingerprint".into(), json!(key));
        row.insert("event".into(), value_of(first.get("event")));
        row.insert("severity".into(), value_of(or(first.get("severity"), first.get("level"))));
        row.insert("outcome".into(), value_of(first.get("outcome")));
        row.insert("first_seen".into(), value_of(first.get("ts")));
        row.insert("last_seen".into(), value_of(last.get("ts")));
        row.insert("occurrences".into(), json!(group.len()));
        row.insert("message".into(), value_of(first.get("message")));
        row.insert("launch_id".into(), value_of(launch));
        incidents.push(Value::Object(row));
    }
    let first_failure = errors.first().map_or(Value::Null, |f| {
        let mut row = Map::new();
        for key in ["ts", "event", "message", "severity", "outcome"] {
            row.insert(key.into(), value_of(f.get(key)));
        }
        Value::Object(row)
    });
    let count = incidents.len();
    incidents.truncate(20);
    let mut out = Map::new();
    out.insert("first_failure".into(), first_failure);
    out.insert("incident_window_seconds".into(), json!(window));
    out.insert("incidents".into(), Value::Array(incidents));
    out.insert("active_incident_count".into(), json!(count));
    Ok(Value::Object(out))
}

impl Ledger {
    /// An empty ledger. `started` is the monotonic clock at start; `http_started_at` is the wall clock then, as `isoformat()` text.
    pub fn new(config: LedgerConfig, started: f64, http_started_at: impl Into<String>) -> Self {
        Self {
            config,
            started,
            recent: VecDeque::new(),
            error_recent: VecDeque::new(),
            levels: Counter::default(),
            events: Counter::default(),
            components: Counter::default(),
            error_fingerprints: Counter::default(),
            duplicates: Counter::default(),
            last_event: HashMap::new(),
            http_total: 0,
            http_errors: 0,
            http_by_method: Counter::default(),
            http_by_status: Counter::default(),
            http_by_path: Counter::default(),
            http_latency_ms: VecDeque::new(),
            http_started_at: http_started_at.into(),
        }
    }

    /// `ingest`: classify an event, fold it into the last one when it repeats within the window, and count it.
    ///
    /// `context` is the current request context (`context_snapshot()`), `caller` the code that logged it, `now` the monotonic clock.
    /// An event whose `error`, `context` or `details` is not an object raises, as in Python; with an unreadable context the raise can
    /// come after the event was counted, which Python does too.
    pub fn ingest(&mut self, item: &Map<String, Value>, context: &Map<String, Value>, caller: &Map<String, Value>, now: f64) -> R<Map<String, Value>> {
        let mut event = item.clone();
        event.entry("context").or_insert_with(|| Value::Object(context.clone()));
        event.entry("caller").or_insert_with(|| Value::Object(caller.clone()));
        event.entry("mono_age_ms").or_insert_with(|| json!(py_round((now - self.started) * 1000.0, 1)));
        let level = str_or(event.get("level"), "INFO").to_uppercase();
        let name = str_or(event.get("event"), "application");
        let (outcome, severity) = classify(&level, &name, &str_or(event.get("message"), ""));
        event.insert("schema_version".into(), json!(2));
        event.insert("severity".into(), json!(severity));
        event.insert("outcome".into(), json!(outcome));
        let key = event_key(&event)?;
        event.insert("event_key".into(), json!(key));
        let component = str_or(or(get_or_empty(event.get("details"), "component")?, context.get("component")), "-");

        let previous = self.last_event.get(&key).copied();
        match previous.filter(|(at, _)| now - at <= self.config.dedup_window) {
            Some((_, count)) => {
                let count = count + 1;
                self.last_event.insert(key.clone(), (now, count));
                self.duplicates.add(&key);
                event.insert("deduplicated".into(), json!(true));
                event.insert("repeat_count".into(), json!(count));
                event.insert("_persist".into(), json!(count % 10 == 0));
            }
            None => {
                self.last_event.insert(key.clone(), (now, 1));
                event.insert("deduplicated".into(), json!(false));
                event.insert("repeat_count".into(), json!(1));
                event.insert("_persist".into(), json!(true));
                push_bounded(&mut self.recent, self.config.max_recent, event.clone());
            }
        }
        self.levels.add(&level);
        self.events.add(&name);
        self.components.add(&component);
        if let Some(err) = event.get("error").filter(|e| truthy(e)) {
            let fp = str_or(get(err, "fingerprint")?, "");
            if !fp.is_empty() {
                self.error_fingerprints.add(&fp);
                let job = match event.get("job_id") {
                    Some(v) if truthy(v) => Some(v),
                    _ => get_in(&event, "context", "job_id")?,
                };
                let request = get_in(&event, "context", "request_id")?;
                let trace = get_in(&event, "context", "trace_id")?;
                let launch = match event.get("launch_id") {
                    Some(v) if truthy(v) => Some(v),
                    _ => get_in(&event, "context", "launch_id")?,
                };
                let mut row = Map::new();
                row.insert("ts".into(), value_of(event.get("ts")));
                row.insert("level".into(), json!(level));
                row.insert("event".into(), json!(name));
                row.insert("fingerprint".into(), json!(fp));
                row.insert("error_type".into(), value_of(get(err, "type")?));
                row.insert("message".into(), value_of(get(err, "message")?));
                row.insert("outcome".into(), json!(outcome));
                row.insert("job_id".into(), value_of(job));
                row.insert("request_id".into(), value_of(request));
                row.insert("trace_id".into(), value_of(trace));
                row.insert("launch_id".into(), value_of(launch));
                push_bounded(&mut self.error_recent, self.config.max_errors, Value::Object(row));
            }
        }
        Ok(event)
    }

    /// `record_http_request`: count one request, without its query string.
    pub fn record_http_request(&mut self, method: &str, path: &str, status: i64, duration_ms: f64) {
        self.http_total += 1;
        if status >= 500 {
            self.http_errors += 1;
        }
        self.http_by_method.add(&(if method.is_empty() { "GET" } else { method }).to_uppercase());
        self.http_by_status.add(&status.to_string());
        self.http_by_path.add(&normalize_http_path(path));
        push_bounded(&mut self.http_latency_ms, HTTP_SAMPLE_CAPACITY, if duration_ms > 0.0 { duration_ms } else { 0.0 });
    }

    /// `http_metrics_snapshot` (schema 2).
    pub fn http_metrics_snapshot(&self, now: f64) -> Value {
        let mut values: Vec<f64> = self.http_latency_ms.iter().copied().collect();
        values.sort_by(f64::total_cmp);
        let pct = |p: f64| -> f64 {
            if values.is_empty() {
                return 0.0;
            }
            let idx = py_round_int((values.len() - 1) as f64 * p).max(0).min(values.len() as i64 - 1);
            py_round(values[idx as usize], 2)
        };
        let error_rate = if self.http_total != 0 { py_round(self.http_errors as f64 / self.http_total as f64 * 100.0, 3) } else { 0.0 };
        let mut latency = Map::new();
        latency.insert("p50".into(), json!(pct(0.50)));
        latency.insert("p95".into(), json!(pct(0.95)));
        latency.insert("max".into(), json!(values.last().map_or(0.0, |&v| py_round(v, 2))));
        let mut out = Map::new();
        out.insert("schema".into(), json!(2));
        out.insert("requests_total".into(), json!(self.http_total));
        out.insert("server_errors".into(), json!(self.http_errors));
        out.insert("error_rate_percent".into(), json!(error_rate));
        out.insert("latency_ms".into(), Value::Object(latency));
        out.insert("by_method".into(), Value::Object(self.http_by_method.to_map()));
        out.insert("by_status".into(), Value::Object(self.http_by_status.to_map()));
        out.insert("top_paths".into(), Value::Object(self.http_by_path.most_common(20)));
        out.insert("sample_size".into(), json!(values.len()));
        out.insert("sample_capacity".into(), json!(HTTP_SAMPLE_CAPACITY));
        out.insert("sample_fill_percent".into(), json!(py_round(values.len() as f64 / HTTP_SAMPLE_CAPACITY as f64 * 100.0, 1)));
        out.insert("window_started_at".into(), json!(self.http_started_at));
        out.insert("uptime_seconds".into(), json!(py_round(now - self.started, 2)));
        Value::Object(out)
    }

    /// `reset_http_metrics`: a fresh HTTP window starting at `started_at` (`isoformat()` text); the events are kept.
    pub fn reset_http_metrics(&mut self, started_at: impl Into<String>, now: f64) -> Value {
        self.http_total = 0;
        self.http_errors = 0;
        self.http_by_method = Counter::default();
        self.http_by_status = Counter::default();
        self.http_by_path = Counter::default();
        self.http_latency_ms.clear();
        self.http_started_at = started_at.into();
        self.http_metrics_snapshot(now)
    }

    /// `diagnostic_health`: the worst outcome among the recent events.
    pub fn diagnostic_health(&self) -> Value {
        let outcome_is = |want: &[&str]| self.recent.iter().filter(|e| want.contains(&py_str(&value_of(e.get("outcome"))).as_str())).count();
        let fatal = outcome_is(&["FATAL"]);
        let failures = outcome_is(&["FAILURE"]);
        let degraded = outcome_is(&["DEGRADED", "TRANSIENT"]);
        let state = if fatal > 0 {
            "CRITICAL"
        } else if failures > 0 {
            "DEGRADED"
        } else if degraded > 0 {
            "ATTENTION"
        } else {
            "HEALTHY"
        };
        json!({"state": state, "recent_failures": failures, "recent_degraded": degraded, "recent_fatal": fatal})
    }

    /// `snapshot` (schema 1): the recent events and errors, the counters, the health, the incidents and the HTTP window.
    /// `snapshot`: raises where `_incident_analysis` does.
    pub fn snapshot(&self, recent_limit: i64, errors_limit: i64, now: f64) -> R<Value> {
        let recent: Vec<Value> = tail(&self.recent, recent_limit, self.config.max_recent).into_iter().map(Value::Object).collect();
        let all: Vec<Map<String, Value>> = self.recent.iter().cloned().collect();
        let mut out = Map::new();
        out.insert("schema".into(), json!(1));
        out.insert("uptime_seconds".into(), json!(py_round(now - self.started, 2)));
        out.insert("recent".into(), Value::Array(recent));
        out.insert("recent_errors".into(), Value::Array(tail(&self.error_recent, errors_limit, self.config.max_errors)));
        out.insert("levels".into(), Value::Object(self.levels.to_map()));
        out.insert("events".into(), Value::Object(self.events.most_common(80)));
        out.insert("components".into(), Value::Object(self.components.most_common(50)));
        out.insert("error_fingerprints".into(), Value::Object(self.error_fingerprints.most_common(50)));
        out.insert("duplicate_events".into(), json!(self.duplicates.total()));
        out.insert("diagnostic_health".into(), self.diagnostic_health());
        out.insert("incident_analysis".into(), incident_analysis(&all, self.config.incident_window)?);
        out.insert("http".into(), self.http_metrics_snapshot(now));
        Ok(Value::Object(out))
    }

    /// `recent`: the last `limit` events (at least one, at most the ledger's size).
    pub fn recent(&self, limit: i64) -> Vec<Value> {
        tail(&self.recent, limit, self.config.max_recent).into_iter().map(Value::Object).collect()
    }
}

impl PyError {
    /// The Python exception's type name.
    pub fn type_name(&self) -> &'static str {
        self.0
    }
}
