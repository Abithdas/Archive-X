//! The parts of `core/diagnostics.py` that turn evidence into reports: the `<REDACTED>` rules for log lines (`_redact_text`) and for
//! values (`_safe`), the tail of the structured event stream across its rotated files (`_tail_file`, `structured_event_tail`), the
//! correlation index (`correlation_summary`) and the browser telemetry merge (`ingest_browser_diagnostics`,
//! `browser_diagnostics_snapshot`).
//!
//! Python's `re` and `json` are matched, not the `regex` crate's or serde's: a line Python's `json.loads` reads and serde does not (`NaN`,
//! `Infinity`, a lone surrogate, very deep nesting, an integer too large for 64 bits, a float too large) gives [`Unsure`], and the
//! caller asks Python.

use crate::observability::incident_analysis;
use crate::py::{get_or_empty, head, splitlines, str_or, truthy, PyError, Unsure, R};
use ax_core::scene_parser::{ci, S};
use fancy_regex::Regex;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const REDACTED: &str = "<REDACTED>";

fn rules() -> &'static [Regex] {
    static RULES: OnceLock<Vec<Regex>> = OnceLock::new();
    RULES.get_or_init(|| {
        let not_sep = r"[^,\s\x1c-\x1f]+";
        let value = format!("{S}*[=:]{S}*");
        [
            format!("(?i)({}[_-]?{}{value}){not_sep}", ci("api"), ci("hash")),
            format!("(?i)({}[_-]?{}{value}){not_sep}", ci("api"), ci("key")),
            format!("(?i)({}{value}){not_sep}", ci("password")),
            format!("(?i)({}{value}){not_sep}", ci("token")),
            format!(r"(?i)({}{S}*:{S}*{}{S}+)[^\s\x1c-\x1f]+", ci("authorization"), ci("bearer")),
            format!(r"(?i)({}{value})[+\d][\d\s\x1c-\x1f-]+", ci("phone")),
        ]
        .iter()
        .map(|p| Regex::new(p).unwrap_or_else(|e| panic!("pattern {p}: {e}")))
        .collect()
    })
}

/// `_redact_text`: hashes, keys, passwords, tokens, bearer tokens and phone numbers after their name replaced by `<REDACTED>`.
pub fn redact_text(text: &str) -> String {
    rules().iter().fold(text.to_string(), |t, re| re.replace_all(&t, format!("${{1}}{REDACTED}").as_str()).into_owned())
}

/// `_safe`: the value with every field whose name (lower-cased) contains a secret's name replaced by `<REDACTED>`, at any depth.
pub fn safe(value: &Value) -> Value {
    match value {
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, v)| {
                    let key = k.to_lowercase();
                    let secret = ["password", "secret", "token", "api_hash", "api_key", "phone"].iter().any(|x| key.contains(x));
                    (k.clone(), if secret { REDACTED.into() } else { safe(v) })
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(safe).collect()),
        other => other.clone(),
    }
}

/// `max(1, min(limit, 1000))`.
fn bounded(limit: i64) -> usize {
    limit.clamp(1, 1000) as usize
}

fn last<T>(mut list: Vec<T>, n: usize) -> Vec<T> {
    if list.len() > n {
        list.drain(..list.len() - n);
    }
    list
}

/// `_tail_file`: the last `limit` lines (at least one, at most 1,000) of a text file, each through [`redact_text`]; none when there is
/// no such file. A file that cannot be read gives [`Unsure`] (Python answers a line naming the error).
pub fn tail_file(path: &Path, limit: i64) -> Result<Vec<String>, Unsure> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let bytes = std::fs::read(path).map_err(|_| Unsure)?;
    // `read_text(errors="replace")`: each broken sequence becomes U+FFFD as Python's decoder makes it; reading in text mode turns
    // `\r\n` and `\r` into `\n`, which `splitlines` splits the same way
    let text = String::from_utf8_lossy(&bytes);
    Ok(last(splitlines(&text), bounded(limit)).into_iter().map(redact_text).collect())
}

/// Whether the text has a run of digits long enough to be an integer serde does not keep whole (more than 64 bits).
fn has_long_number(line: &str) -> bool {
    let mut run = 0;
    for b in line.bytes() {
        run = if b.is_ascii_digit() { run + 1 } else { 0 };
        if run >= 19 {
            return true;
        }
    }
    false
}

/// Whether the text has a `\u` escape of a surrogate, which Python's `json` reads alone and serde does not.
fn has_surrogate_escape(line: &str) -> bool {
    let b = line.as_bytes();
    b.windows(4)
        .any(|w| w[0] == b'\\' && w[1] == b'u' && matches!(w[2], b'd' | b'D') && matches!(w[3], b'8'..=b'9' | b'a'..=b'f' | b'A'..=b'F'))
}

/// Whether the text has `-0` not followed by more of a number: Python reads the integer `-0` as `0`, serde as the float `-0.0`.
fn has_negative_zero(line: &str) -> bool {
    let b = line.as_bytes();
    (0..b.len().saturating_sub(1)).any(|i| b[i] == b'-' && b[i + 1] == b'0' && !b.get(i + 2).is_some_and(|c| c.is_ascii_digit() || matches!(c, b'.' | b'e' | b'E')))
}

/// `json.loads(line)`: `Ok(None)` when Python raises.
fn loads(line: &str) -> Result<Option<Value>, Unsure> {
    if has_long_number(line) || has_negative_zero(line) {
        return Err(Unsure);
    }
    match serde_json::from_str::<Value>(line) {
        Ok(v) => Ok(Some(v)),
        Err(e) => {
            let msg = e.to_string();
            // serde stops at the first thing it does not take; when that is the end of the text, or text after a whole value, Python
            // fails too (its grammar only adds the cases below)
            let python_reads_more =
                line.contains("NaN") || line.contains("Infinity") || has_surrogate_escape(line) || msg.contains("recursion limit") || msg.contains("number out of range");
            if python_reads_more {
                Err(Unsure)
            } else {
                Ok(None)
            }
        }
    }
}

/// What [`structured_event_tail`] read.
#[derive(Debug, Clone, PartialEq)]
pub struct EventTail {
    /// The events, oldest first (sorted by `str(ts)`).
    pub events: Vec<Value>,
    /// The lines that were not JSON: Python notes each one as an ignored error (`diagnostics.structured_event_tail`).
    pub unreadable: usize,
}

/// `structured_event_tail(limit)` for the event file at `path` and its `backups` rotated copies (`path.1`, `path.2`, …).
pub fn structured_event_tail(path: &Path, backups: i64, limit: i64) -> Result<EventTail, Unsure> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut paths: Vec<PathBuf> = vec![path.to_path_buf()];
    paths.extend((1..=backups).map(|i| path.with_file_name(format!("{name}.{i}"))));
    let each = 20.max(limit.div_euclid(paths.len() as i64));
    let mut lines = Vec::new();
    for p in &paths {
        lines.extend(tail_file(p, each)?);
    }
    let n = bounded(limit);
    let mut events = Vec::new();
    let mut unreadable = 0;
    for line in last(lines, n) {
        match loads(&line)? {
            Some(v @ Value::Object(_)) => events.push(v),
            Some(_) => {}
            None => unreadable += 1,
        }
    }
    events.sort_by_cached_key(|e| str_or(e.get("ts"), ""));
    Ok(EventTail { events: last(events, n), unreadable })
}

/// `item.get(key) or ctx.get(ctx_key)`: the context is read only when the event's own value is not set, and raises then if it is set but
/// not a dict.
fn own_or_context<'a>(item: &'a Map<String, Value>, key: &str, ctx_key: &str) -> R<Option<&'a Value>> {
    match item.get(key) {
        Some(v) if truthy(v) => Ok(Some(v)),
        _ => get_or_empty(item.get("context"), ctx_key),
    }
}

/// Counts in first-seen order.
fn count(map: &mut Map<String, Value>, key: String) {
    let n = map.get(&key).and_then(Value::as_i64).unwrap_or(0);
    map.insert(key, json!(n + 1));
}

/// `correlation_summary(events, cli_lines)`: the launches, requests, traces, operations, jobs and error fingerprints the events share,
/// the errors, a timeline, and the incidents. `health` is the ledger's `diagnostic_health()`; `cli_lines` is how many launcher lines were
/// read.
pub fn correlation_summary(events: &[Value], cli_lines: usize, health: Value, incident_window: f64) -> R<Value> {
    const KEYS: [(&str, &str, &str); 5] = [
        ("launch_id", "launch_id", "launch_id"),
        ("request_id", "request_id", "request_id"),
        ("trace_id", "trace_id", "trace_id"),
        ("operation_id", "operation", "operation_id"),
        ("job_id", "job_id", "job_id"),
    ];
    let items: Vec<Map<String, Value>> = events.iter().map(|e| e.as_object().cloned().ok_or(PyError("AttributeError"))).collect::<R<_>>()?;
    let mut counters: Vec<Map<String, Value>> = vec![Map::new(); 6];
    let (mut errors, mut timeline) = (Vec::new(), Vec::new());
    for item in &items {
        let mut values = Map::new();
        for (i, (name, own, ctx)) in KEYS.iter().enumerate() {
            let v = own_or_context(item, own, ctx)?.cloned().unwrap_or(Value::Null);
            let text = str_or(Some(&v), "-");
            if text != "-" {
                count(&mut counters[i], text);
            }
            values.insert((*name).into(), v);
        }
        let get = |k: &str| item.get(k).cloned().unwrap_or(Value::Null);
        if let Some(Value::Object(err)) = item.get("error") {
            let fp = str_or(err.get("fingerprint"), "-");
            if fp != "-" {
                count(&mut counters[5], fp.clone());
            }
            errors.push(json!({
                "ts": get("ts"), "event": get("event"), "level": get("level"), "message": get("message"),
                "type": err.get("type").cloned().unwrap_or(Value::Null), "fingerprint": fp, "job_id": values["job_id"],
                "operation_id": values["operation_id"], "request_id": values["request_id"], "launch_id": values["launch_id"],
            }));
        }
        if timeline.len() < 80 {
            timeline.push(json!({
                "ts": get("ts"), "level": get("level"), "event": get("event"), "message": get("message"),
                "launch_id": values["launch_id"], "job_id": values["job_id"], "operation_id": values["operation_id"],
                "request_id": values["request_id"],
            }));
        }
    }
    let incidents = incident_analysis(&items, incident_window)?;
    let error_count = errors.len();
    let mut c = counters.into_iter().map(Value::Object);
    let mut out = Map::new();
    out.insert("purpose".into(), "Connect launcher, HTTP, jobs, operations and errors using shared identifiers.".into());
    out.insert("diagnostic_health".into(), health);
    out.insert("incident_analysis".into(), incidents);
    for key in ["launches", "requests", "traces", "operations", "jobs", "error_fingerprints"] {
        out.insert(key.into(), c.next().unwrap_or_default());
    }
    out.insert("error_count".into(), json!(error_count));
    out.insert("errors".into(), Value::Array(last(errors, 50)));
    out.insert("timeline".into(), Value::Array(timeline));
    out.insert("launcher_cli_lines".into(), json!(cli_lines));
    Ok(Value::Object(out))
}

/// The browser telemetry kept in memory (`_BROWSER_STATE`): up to eight sessions, each with its last snapshot and its last hundred
/// resources and events.
#[derive(Debug, Clone)]
pub struct BrowserDiagnostics {
    captured_at: Value,
    sessions: Map<String, Value>,
    events_received: i64,
    resource_samples: i64,
    long_tasks: i64,
}

impl Default for BrowserDiagnostics {
    fn default() -> Self {
        Self { captured_at: Value::Null, sessions: Map::new(), events_received: 0, resource_samples: 0, long_tasks: 0 }
    }
}

/// `(list or [])[-n:]`.
fn tail_of(v: Option<&Value>, n: usize) -> Vec<Value> {
    match v {
        Some(Value::Array(a)) => last(a.clone(), n),
        _ => Vec::new(),
    }
}

impl BrowserDiagnostics {
    /// `ingest_browser_diagnostics(session_id=…, snapshot=…, resources=…, events=…)` at the wall clock `now` (`config.now_iso()`);
    /// `max_resources` is `BROWSER_DIAGNOSTICS_MAX_RESOURCES`. A value left out is `None`.
    pub fn ingest(&mut self, session_id: &Value, snapshot: &Value, resources: &Value, events: &Value, now: &str, max_resources: i64) {
        let sid = head(&str_or(Some(session_id), "-"), 80).to_string();
        if sid == "-" {
            return;
        }
        let or_empty = |v: &Value, empty: Value| safe(if truthy(v) { v } else { &empty });
        let (snap, res, evs) = (or_empty(snapshot, json!({})), or_empty(resources, json!([])), or_empty(events, json!([])));
        let state = self.sessions.entry(sid).or_insert_with(|| json!({"first_seen": now, "events": [], "resources": []}));
        let Value::Object(state) = state else { return };
        state.insert("last_seen".into(), now.into());
        state.insert("snapshot".into(), snap);
        if let Value::Array(res) = &res {
            let cap = max_resources.max(1) as usize;
            let mut kept = tail_of(state.get("resources").filter(|v| truthy(v)), 99);
            kept.extend(res.iter().take(cap).cloned());
            state.insert("resources".into(), Value::Array(last(kept, 100)));
            self.resource_samples += res.len() as i64;
        }
        if let Value::Array(evs) = &evs {
            let mut kept = tail_of(state.get("events").filter(|v| truthy(v)), 99);
            kept.extend(evs.iter().take(40).cloned());
            state.insert("events".into(), Value::Array(last(kept, 100)));
            self.events_received += evs.len() as i64;
            self.long_tasks += evs.iter().filter(|x| x.get("type").is_some_and(|t| t == "browser.longtask")).count() as i64;
        }
        while self.sessions.len() > 8 {
            let oldest = self.sessions.keys().next().cloned().unwrap_or_default();
            self.sessions.shift_remove(&oldest);
        }
        self.captured_at = now.into();
    }

    /// `browser_diagnostics_snapshot()`.
    pub fn snapshot(&self) -> Value {
        safe(&json!({
            "schema": 1,
            "captured_at": self.captured_at,
            "sessions": self.sessions,
            "events_received": self.events_received,
            "resource_samples": self.resource_samples,
            "long_tasks": self.long_tasks,
        }))
    }
}
