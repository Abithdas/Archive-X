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

/// The patterns of `_redact_text`, as Python's `re` reads them; each replaces what follows its first group.
pub(crate) fn redaction_patterns() -> Vec<String> {
    let not_sep = r"[^,\s\x1c-\x1f]+";
    let value = format!("{S}*[=:]{S}*");
    vec![
        format!("(?i)({}[_-]?{}{value}){not_sep}", ci("api"), ci("hash")),
        format!("(?i)({}[_-]?{}{value}){not_sep}", ci("api"), ci("key")),
        format!("(?i)({}{value}){not_sep}", ci("password")),
        format!("(?i)({}{value}){not_sep}", ci("token")),
        format!(r"(?i)({}{S}*:{S}*{}{S}+)[^\s\x1c-\x1f]+", ci("authorization"), ci("bearer")),
        format!(r"(?i)({}{value})[+\d][\d\s\x1c-\x1f-]+", ci("phone")),
    ]
}

pub(crate) fn compile(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|e| panic!("pattern {pattern}: {e}"))
}

fn rules() -> &'static [Regex] {
    static RULES: OnceLock<Vec<Regex>> = OnceLock::new();
    RULES.get_or_init(|| redaction_patterns().iter().map(|p| compile(p)).collect())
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
pub(crate) fn loads(line: &str) -> Result<Option<Value>, Unsure> {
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

/// An error a structured event carries: the exception's type, `str(exc)`, and its formatted traceback.
#[derive(Debug, Clone, Copy)]
pub struct EventError<'a> {
    pub type_name: &'a str,
    pub message: &'a str,
    pub traceback: &'a str,
}

/// What `record_event(event=…, level=…, message=…, job_id=…, pipeline=…, operation=…, error=…, details=…)` is given; a value left
/// out is `None`.
#[derive(Debug, Clone, Copy, Default)]
pub struct EventInput<'a> {
    pub event: &'a str,
    pub level: &'a str,
    pub message: &'a str,
    pub job_id: Option<&'a str>,
    pub pipeline: Option<&'a Value>,
    pub operation: Option<&'a str>,
    pub error: Option<EventError<'a>>,
    pub details: Option<&'a Map<String, Value>>,
}

/// Where and when an event is recorded: `config.now_iso()`, `os.getpid()`, `threading.get_ident()` and `ARCHIVE_X_LAUNCH_ID`.
#[derive(Debug, Clone, Copy)]
pub struct Origin<'a> {
    pub now_iso: &'a str,
    pub pid: u32,
    pub tid: u64,
    pub launch_env: Option<&'a str>,
}

/// The structured event `record_event` hands the ledger (`observability.ingest(_safe(item))`), for the request context `ctx`
/// (`correlation_snapshot()`; empty outside a request).
pub fn event_item(input: &EventInput, ctx: &Map<String, Value>, origin: &Origin) -> Map<String, Value> {
    let has_ctx = !ctx.is_empty();
    let from_ctx = |key: &str| if has_ctx { ctx.get(key).cloned().unwrap_or(Value::Null) } else { Value::Null };
    let or_ctx = |own: Option<&str>, key: &str| match own {
        Some(v) if !v.is_empty() => Value::from(v),
        _ => from_ctx(key),
    };
    let ctx_or_dash = |key: &str| if has_ctx { from_ctx(key) } else { "-".into() };
    let detail = |key: &str| input.details.and_then(|d| d.get(key)).filter(|v| truthy(v)).cloned();
    let launch_env = || origin.launch_env.filter(|v| !v.is_empty()).unwrap_or("-").into();
    let or_empty = |v: Option<&Value>| safe(v.filter(|v| truthy(v)).unwrap_or(&json!({})));
    let mut item = Map::new();
    item.insert("ts".into(), origin.now_iso.into());
    item.insert("pid".into(), origin.pid.into());
    item.insert("tid".into(), origin.tid.into());
    item.insert("level".into(), input.level.to_uppercase().into());
    item.insert("event".into(), input.event.into());
    item.insert("message".into(), input.message.into());
    item.insert("job_id".into(), or_ctx(input.job_id, "job_id"));
    item.insert("operation".into(), or_ctx(input.operation, "operation_id"));
    item.insert("request_id".into(), ctx_or_dash("request_id"));
    item.insert("trace_id".into(), ctx_or_dash("trace_id"));
    item.insert("span_id".into(), ctx_or_dash("span_id"));
    item.insert("component".into(), detail("component").unwrap_or_else(|| ctx_or_dash("component")));
    item.insert("launch_id".into(), detail("launch_id").unwrap_or_else(|| if has_ctx { from_ctx("launch_id") } else { launch_env() }));
    item.insert("pipeline".into(), or_empty(input.pipeline));
    let details = input.details.map(|d| Value::Object(d.clone()));
    item.insert("details".into(), or_empty(details.as_ref()));
    item.insert("context".into(), safe(&Value::Object(ctx.clone())));
    if let Some(e) = input.error {
        let chars = e.traceback.chars().count();
        let tb: String = e.traceback.chars().skip(chars.saturating_sub(12_000)).collect();
        let fp = crate::observability::error_fingerprint(input.event, e.type_name, e.message, &tb);
        item.insert("error".into(), json!({"type": e.type_name, "message": e.message, "fingerprint": fp, "traceback": tb}));
    }
    item
}

/// The line `record_event` appends for an event the ledger answered (its `_persist` flag removed), or `None` when the ledger folded it
/// into an earlier one and it is not one to keep on disk.
pub fn event_line(mut event: Map<String, Value>) -> Option<String> {
    let persist = event.shift_remove("_persist").is_none_or(|v| truthy(&v));
    persist.then(|| ax_core::pyjson::dumps_with(&safe(&Value::Object(event)), false, (",", ":")) + "\n")
}

/// The structured event file (`system_events.jsonl`), appended one line at a time and moved aside when it reaches its size limit
/// (`DIAGNOSTICS_EVENT_MAX_BYTES`), keeping `DIAGNOSTICS_EVENT_BACKUPS` older copies as `.1`, `.2`, ….
#[derive(Debug)]
pub struct EventStream {
    path: PathBuf,
    max_bytes: u64,
    backups: i64,
    newline: &'static str,
    file: Option<std::fs::File>,
}

/// What [`EventStream::append`] did besides writing: Python notes a failed rotation as an ignored error
/// (`diagnostics._rotate_event_file_locked`) and writes the line anyway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Appended {
    pub rotation_failed: bool,
}

impl EventStream {
    /// The stream at `path`. Lines end as Python's text-mode file ends them on this system: `\r\n` on Windows, `\n` elsewhere.
    pub fn new(path: impl Into<PathBuf>, max_bytes: u64, backups: i64) -> Self {
        Self::with_newline(path, max_bytes, backups, if cfg!(windows) { "\r\n" } else { "\n" })
    }

    /// The stream with its line ending given (the recorded cases were made where it is `\n`).
    pub fn with_newline(path: impl Into<PathBuf>, max_bytes: u64, backups: i64, newline: &'static str) -> Self {
        Self { path: path.into(), max_bytes, backups, newline, file: None }
    }

    fn copy(&self, n: i64) -> PathBuf {
        let name = self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.path.with_file_name(format!("{name}.{n}"))
    }

    /// `_rotate_event_file_locked`: when the file is at its limit, the oldest copy goes, each other moves up one, and the file becomes
    /// `.1` (even with no copies kept).
    fn rotate(&mut self) -> std::io::Result<()> {
        match std::fs::metadata(&self.path) {
            Ok(m) if m.len() >= self.max_bytes => {}
            _ => return Ok(()),
        }
        self.file = None;
        for idx in (1..=self.backups).rev() {
            let src = self.copy(idx);
            if src.exists() {
                if idx >= self.backups {
                    match std::fs::remove_file(&src) {
                        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                        _ => {}
                    }
                } else {
                    std::fs::rename(&src, self.copy(idx + 1))?;
                }
            }
        }
        std::fs::rename(&self.path, self.copy(1))
    }

    /// Appends one line (ending in `\n`), moving the file aside first when it is full. Python's file is line-buffered, so each line
    /// reaches the file at once, as here.
    pub fn append(&mut self, line: &str) -> std::io::Result<Appended> {
        use std::io::Write;
        let rotation_failed = self.rotate().is_err();
        if self.file.is_none() {
            if let Some(dir) = self.path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            self.file = Some(std::fs::OpenOptions::new().create(true).append(true).open(&self.path)?);
        }
        if let Some(f) = self.file.as_mut() {
            // Python's text mode turns each `\n` of the line into the system's line ending
            let text = if self.newline == "\n" { std::borrow::Cow::Borrowed(line) } else { std::borrow::Cow::Owned(line.replace('\n', self.newline)) };
            f.write_all(text.as_bytes())?;
        }
        Ok(Appended { rotation_failed })
    }
}
