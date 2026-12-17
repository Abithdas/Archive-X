//! The canonical diagnostic report: `collect_diagnostics` and `render_diagnostics_html` of `ai/ai_evidence.py`, and the two routes
//! that download it, `GET /api/diagnostics/report` and `/report/html` of `web/routes_tags_logs.py`.
//!
//! The report is one JSON document of the requested items (the playback log, the application logs, the launcher log, the events, the
//! correlation index, the runtime snapshot, the environment, the browser telemetry and the three feature areas), kept within a budget
//! of characters. Over budget, the longest event and log histories lose their oldest entries first, then the other lists, then long
//! strings lose their start, so the JSON stays whole. What it reads is behind [`ReportHost`].
//!
//! One difference from Python: there, an event in both the ledger's recent list and its error list is the same object, so trimming a
//! list inside it trims both copies; here each copy is trimmed on its own. Events rarely hold lists, and the result is still within
//! budget and whole.
//!
//! Recorded from Python by `tools/parity/gen_report_vectors.py` and replayed by `tests/report.rs`.

use crate::diagnostics::{correlation_summary, loads};
use crate::py::{dumps_indent, py_str, truthy, PyError, Unsure};
use ax_core::pyjson::dumps;
use ax_core::scene_parser::py_strip;
use serde_json::{json, Map, Value};

/// What the report reads.
pub trait ReportHost {
    /// `os.getenv("ARCHIVE_X_LAUNCH_ID")`.
    fn launch_id_env(&mut self) -> Option<String>;
    /// `observability_snapshot(recent_limit=..., errors_limit=...)`.
    fn observability_snapshot(&mut self, recent_limit: i64, errors_limit: i64) -> Value;
    /// `str(Path(config.PLAYBACK_LOG_PATH).resolve())`.
    fn playback_log_path(&mut self) -> String;
    /// `_tail_lines(config.PLAYBACK_LOG_PATH, limit)`: the last lines, redacted; none for a missing file, one line naming a read error.
    fn playback_log_tail(&mut self, limit: i64) -> Vec<String>;
    /// `sorted(config.LOG_DIR.glob("*.log"))` without the playback and launcher logs (sorted as Python sorts paths: on Windows without
    /// regard to case), each `(file name, _tail_lines(path, limit))`.
    fn application_logs(&mut self, limit: i64) -> Vec<(String, Vec<String>)>;
    /// `_tail_lines(config.CLI_LOG_PATH, limit)`.
    fn cli_log_tail(&mut self, limit: i64) -> Vec<String>;
    /// `structured_event_tail(limit)` (`crate::diagnostics::structured_event_tail`).
    fn event_tail(&mut self, limit: i64) -> Result<Vec<Value>, Unsure>;
    /// `observability.diagnostic_health()`.
    fn diagnostic_health(&mut self) -> Value;
    /// `config.DIAGNOSTICS_INCIDENT_WINDOW_SECONDS`.
    fn incident_window(&mut self) -> f64;
    /// `db.recent_events(limit)`; `Err` is the exception as `"Type: message"`.
    fn recent_events(&mut self, limit: i64) -> Result<Vec<Value>, String>;
    /// The runtime snapshot file read as Python reads it: its JSON, `{"available": false}` when there is none, or
    /// `{"available": false, "error": "Type: message"}` when it cannot be read.
    fn runtime_snapshot(&mut self) -> Value;
    /// `collect_environment()`.
    fn environment(&mut self) -> Value;
    /// `browser_diagnostics_snapshot()`.
    fn browser_snapshot(&mut self) -> Value;
    /// `metadata_assets_diagnostics(db, limit=...)`.
    fn metadata_assets(&mut self, limit: i64) -> Value;
    /// `telegram_transfer_diagnostics(db, limit=...)` (`crate::areas::telegram_transfer`).
    fn telegram_transfer(&mut self, limit: i64) -> Value;
    /// `content_automation_diagnostics(db, limit=...)` (`crate::areas::content_automation`).
    fn content_automation(&mut self, limit: i64) -> Value;
}

/// Why the report could not be made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failed {
    /// Python raised: the exception's type and message.
    Raised(String, String),
    Unsure,
}

impl From<Unsure> for Failed {
    fn from(_: Unsure) -> Self {
        Failed::Unsure
    }
}

impl From<PyError> for Failed {
    fn from(e: PyError) -> Self {
        Failed::Raised(e.0.into(), String::new())
    }
}

const ALLOWED: [&str; 13] = [
    "PLAYBACK_LOG",
    "PLAYBACK_STATUS",
    "APPLICATION_LOGS",
    "APPLICATION_EVENTS",
    "CLI_LAUNCHER_LOG",
    "RUNTIME_SNAPSHOT",
    "ENVIRONMENT",
    "PROCESS_TOPOLOGY",
    "CORRELATION_INDEX",
    "BROWSER_DIAGNOSTICS",
    "METADATA_ASSETS",
    "TELEGRAM_TRANSFER",
    "CONTENT_AUTOMATION",
];
const DEFAULT_ITEMS: [&str; 9] = [
    "PLAYBACK_LOG",
    "PLAYBACK_STATUS",
    "APPLICATION_EVENTS",
    "RUNTIME_SNAPSHOT",
    "ENVIRONMENT",
    "BROWSER_DIAGNOSTICS",
    "METADATA_ASSETS",
    "TELEGRAM_TRANSFER",
    "CONTENT_AUTOMATION",
];
/// The parts of a field's name that mark it as a secret (`_safe_json`).
const SECRET_NAMES: [&str; 7] = ["password", "secret", "token", "api_hash", "api_key", "phone", "credential"];
/// The parts of a list's path that mark it as a history, trimmed before the other lists.
const HISTORY_NAMES: [&str; 7] = ["event", "log", "timeline", "resource", "history", "trace", "line"];

/// `_safe_json`: every field whose name, lower-cased, holds a secret's name is `<REDACTED>`, at any depth.
pub fn safe_json(value: &Value) -> Value {
    match value {
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, v)| {
                    let lk = k.to_lowercase();
                    let v = if SECRET_NAMES.iter().any(|s| lk.contains(s)) { json!("<REDACTED>") } else { safe_json(v) };
                    (k.clone(), v)
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(safe_json).collect()),
        other => other.clone(),
    }
}

/// What to put in the report: the items asked for, as `collect_diagnostics` takes them.
#[derive(Debug, Clone, Default)]
pub struct Request<'a> {
    pub items: Vec<String>,
    pub max_chars: i64,
    pub launch_id: Option<&'a str>,
    /// The playback engine's status, for `PLAYBACK_STATUS`.
    pub playback_status: Option<Value>,
}

/// The number of characters of a text, as Python's `len` counts them.
fn chars(text: &str) -> usize {
    text.chars().count()
}

/// `str(value)` of a field, where Python's `or` takes `""` for anything falsy.
fn text_or_blank(v: Option<&Value>) -> String {
    match v {
        Some(x) if truthy(x) => py_str(x),
        _ => String::new(),
    }
}

/// `collect_diagnostics(...)`: the report as `{"kind", "items", "text", "summary"}`.
pub fn collect_diagnostics(host: &mut dyn ReportHost, req: &Request) -> Result<Value, Failed> {
    let mut items: Vec<String> = req.items.iter().map(|x| x.to_uppercase()).filter(|x| ALLOWED.contains(&x.as_str())).collect();
    if items.is_empty() {
        items = DEFAULT_ITEMS.iter().map(|s| s.to_string()).collect();
    }
    let has = |name: &str| items.iter().any(|x| x == name);
    let selected = Some(py_strip(req.launch_id.unwrap_or_default()).to_string()).filter(|s| !s.is_empty());
    let current = host.launch_id_env().filter(|s| !s.is_empty()).unwrap_or_else(|| "-".into());
    let mut payload = json!({
        "schema": 6, "items": items, "redaction": "credential/token/key/phone patterns redacted",
        "diagnostic_scope": {"launch_id": selected.clone().unwrap_or_else(|| "all persisted launches".into()), "current_process_launch_id": current},
        "support_readme": {
            "start_here": "correlation_index",
            "correlation_order": ["launch_id", "request_id", "trace_id", "operation_id", "job_id", "error_fingerprint"],
            "launcher_chain": ["Archive X desktop app", "archive-x-backend", "telegram_archive"],
            "note": "Use launch_id to connect Windows startup/control-plane events to application events. Use request/trace IDs for HTTP, operation/job IDs for work execution, and error fingerprints for repeated failures. Browser diagnostics connect media state, Resource Timing, network information, long tasks and browser-side failures to the same report.",
            "diagnosis_order": ["diagnostic_health", "incident_analysis.first_failure", "incident_analysis.incidents", "correlation_index.timeline", "raw evidence"],
            "log_retention": "Structured JSONL is bounded by configured rotation; repeated events are aggregated within the deduplication window.",
        },
    });
    let p = payload.as_object_mut().expect("an object");
    p.insert("observability".into(), host.observability_snapshot(80, 40));
    if has("PLAYBACK_LOG") {
        p.insert("playback_log_path".into(), json!(host.playback_log_path()));
        p.insert("playback_log_tail".into(), json!(host.playback_log_tail(300)));
    }
    if has("PLAYBACK_STATUS") {
        let status = req.playback_status.clone().filter(truthy).unwrap_or_else(|| json!({"available": false}));
        p.insert("playback_status".into(), safe_json(&status));
    }
    if has("APPLICATION_LOGS") {
        let logs: Map<String, Value> = host.application_logs(220).into_iter().map(|(name, lines)| (name, json!(lines))).collect();
        p.insert("application_logs".into(), Value::Object(logs));
    }
    let cli_lines = if has("CLI_LAUNCHER_LOG") || has("CORRELATION_INDEX") { host.cli_log_tail(500) } else { Vec::new() };
    if has("CLI_LAUNCHER_LOG") {
        p.insert("cli_launcher_log".into(), json!(cli_lines));
    }
    if has("CORRELATION_INDEX") {
        let mut events = host.event_tail(500)?;
        if let Some(selected) = &selected {
            let mut kept = Vec::new();
            for e in events {
                let own = e.get("launch_id").filter(|v| truthy(v)).cloned();
                let launch = match own {
                    Some(v) => py_str(&v),
                    None => match e.get("context").filter(|c| truthy(c)) {
                        None => String::new(),
                        Some(Value::Object(ctx)) => text_or_blank(ctx.get("launch_id")),
                        Some(other) => return Err(Failed::Raised("AttributeError".into(), format!("'{}' object has no attribute 'get'", type_name(other)))),
                    },
                };
                if &launch == selected {
                    kept.push(e);
                }
            }
            events = kept;
        }
        let health = host.diagnostic_health();
        let window = host.incident_window();
        p.insert("correlation_index".into(), correlation_summary(&events, cli_lines.len(), health, window)?);
        p.insert("structured_event_tail".into(), Value::Array(events));
    }
    if has("APPLICATION_EVENTS") {
        let events = match host.recent_events(250) {
            Ok(events) => {
                let kept: Vec<Value> = match &selected {
                    Some(s) => events.into_iter().filter(|e| &text_or_blank(e.get("launch_id")) == s).collect(),
                    None => events,
                };
                safe_json(&Value::Array(kept))
            }
            Err(text) => json!([format!("<event read error: {text}>")]),
        };
        p.insert("application_events".into(), events);
    }
    if has("RUNTIME_SNAPSHOT") {
        p.insert("runtime_snapshot".into(), safe_json(&host.runtime_snapshot()));
    }
    if has("ENVIRONMENT") || (has("PROCESS_TOPOLOGY") && !p.contains_key("environment")) {
        p.insert("environment".into(), host.environment());
    }
    if has("BROWSER_DIAGNOSTICS") {
        p.insert("browser_diagnostics".into(), host.browser_snapshot());
    }
    if has("METADATA_ASSETS") {
        p.insert("metadata_assets".into(), host.metadata_assets(12));
    }
    if has("TELEGRAM_TRANSFER") {
        p.insert("telegram_transfer".into(), host.telegram_transfer(12));
    }
    if has("CONTENT_AUTOMATION") {
        p.insert("content_automation".into(), host.content_automation(12));
    }
    let budget = if req.max_chars == 0 { 120_000 } else { req.max_chars }.max(1000) as usize;
    let text = within_budget(&mut payload, budget);
    let length = chars(&text);
    let redactions = text.matches("<REDACTED>").count();
    // the result's lists of items are the payload's own, as trimmed
    let items = payload["items"].clone();
    Ok(json!({
        "kind": "DIAGNOSTICS", "items": items, "text": text,
        "summary": {"items": items, "characters": length, "within_requested_budget": length <= budget, "redacted": true, "redaction_count": redactions},
    }))
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// A step from a value to one inside it.
#[derive(Debug, Clone)]
enum Step {
    Key(String),
    Index(usize),
}

impl Step {
    fn label(&self) -> String {
        match self {
            Step::Key(k) => k.clone(),
            Step::Index(i) => i.to_string(),
        }
    }
}

fn at<'a>(root: &'a mut Value, path: &[Step]) -> &'a mut Value {
    path.iter().fold(root, |v, step| match step {
        Step::Key(k) => &mut v[k.as_str()],
        Step::Index(i) => &mut v[*i],
    })
}

/// A list found in the payload: (whether it is a history, its items' encoded size, its length) and where it is.
struct ListRef {
    rank: (u8, usize, usize),
    path: Vec<Step>,
}

/// `list_refs`: every non-empty list, depth first, a list before what is inside it.
fn list_refs(v: &Value, path: &mut Vec<Step>, found: &mut Vec<ListRef>) {
    match v {
        Value::Object(o) => {
            for (k, child) in o {
                path.push(Step::Key(k.clone()));
                list_refs(child, path, found);
                path.pop();
            }
        }
        Value::Array(items) => {
            if !items.is_empty() {
                let size = items.iter().map(|x| chars(&dumps(x, false))).sum();
                let label = path.iter().map(Step::label).collect::<Vec<_>>().join(".").to_lowercase();
                let history = HISTORY_NAMES.iter().any(|t| label.contains(t));
                found.push(ListRef { rank: (if history { 2 } else { 1 }, size, items.len()), path: path.clone() });
            }
            for (i, child) in items.iter().enumerate() {
                path.push(Step::Index(i));
                list_refs(child, path, found);
                path.pop();
            }
        }
        _ => {}
    }
}

/// `string_refs`: every string longer than 1,000 characters, with its length.
fn string_refs(v: &Value, path: &mut Vec<Step>, found: &mut Vec<(usize, Vec<Step>)>) {
    match v {
        Value::Object(o) => {
            for (k, child) in o {
                path.push(Step::Key(k.clone()));
                string_refs(child, path, found);
                path.pop();
            }
        }
        Value::Array(items) => {
            for (i, child) in items.iter().enumerate() {
                path.push(Step::Index(i));
                string_refs(child, path, found);
                path.pop();
            }
        }
        Value::String(s) => {
            let n = chars(s);
            if n > 1000 {
                found.push((n, path.clone()));
            }
        }
        _ => {}
    }
}

/// The payload as `json.dumps(indent=2, ensure_ascii=False)` writes it, trimmed until it is within `budget` characters (or there is
/// nothing left to trim). Python's `max` keeps the first of equals, as here.
fn within_budget(payload: &mut Value, budget: usize) -> String {
    let mut text = dumps_indent(payload, 2, false);
    loop {
        let length = chars(&text);
        if length <= budget {
            break;
        }
        let excess = length - budget + 256;
        let mut lists = Vec::new();
        list_refs(payload, &mut Vec::new(), &mut lists);
        let mut best: Option<&ListRef> = None;
        for r in &lists {
            if best.is_none_or(|b| r.rank > b.rank) {
                best = Some(r);
            }
        }
        if let Some(best) = best {
            let (_, size, count) = best.rank;
            let average = (size / count.max(1)).max(1);
            let remove = excess.div_ceil(average).clamp(1, count);
            if let Value::Array(items) = at(payload, &best.path) {
                items.drain(..remove);
            }
        } else {
            let mut strings = Vec::new();
            string_refs(payload, &mut Vec::new(), &mut strings);
            let mut longest: Option<&(usize, Vec<Step>)> = None;
            for s in &strings {
                if longest.is_none_or(|b| s.0 > b.0) {
                    longest = Some(s);
                }
            }
            let Some((length, path)) = longest else { break };
            let keep = length.saturating_sub(excess).max(256);
            let target = at(payload, path);
            if let Value::String(s) = target {
                let tail: String = s.chars().skip(length - keep.min(*length)).collect();
                *target = json!(format!("<older text trimmed>\n{tail}"));
            }
        }
        text = dumps_indent(payload, 2, false);
    }
    text
}

/// `html.escape(text)`: `&`, `<`, `>`, `"` and `'`.
pub fn html_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            c => out.push(c),
        }
    }
    out
}

/// `x.get(key)`, which raises unless the value is a dict.
fn get<'a>(v: &'a Value, key: &str) -> Result<&'a Value, Failed> {
    match v {
        Value::Object(o) => Ok(o.get(key).unwrap_or(&Value::Null)),
        other => Err(Failed::Raised("AttributeError".into(), format!("'{}' object has no attribute 'get'", type_name(other)))),
    }
}

/// `x or fallback`.
fn or(v: &Value, fallback: Value) -> Value {
    if truthy(v) {
        v.clone()
    } else {
        fallback
    }
}

/// The rows of `(value or [])[a:b]`: a list's; nothing for what is falsy. Anything else raises in Python: a text's characters are
/// read as rows and have no `.get`, a dict has no slice for a key, and a number cannot be sliced.
fn rows(v: &Value) -> Result<&[Value], Failed> {
    match v {
        Value::Array(a) => Ok(a),
        x if !truthy(x) => Ok(&[]),
        Value::String(_) => Err(Failed::Raised("AttributeError".into(), "'str' object has no attribute 'get'".into())),
        // a slice is a dict's key that is not there (slices can be hashed since Python 3.12)
        Value::Object(_) => Err(Failed::Raised("KeyError".into(), "slice(None, 20, None)".into())),
        _ => Err(Failed::Raised("TypeError".into(), String::new())),
    }
}

/// One table row: each field (`-` when falsy) as text, escaped.
fn cells(item: &Value, keys: &[&str]) -> Result<String, Failed> {
    let mut out = String::from("<tr>");
    for k in keys {
        let v = or(get(item, k)?, json!("-"));
        out.push_str(&format!("<td>{}</td>", html_escape(&py_str(&v))));
    }
    out.push_str("</tr>");
    Ok(out)
}

/// `d.get(key, default)` as an f-string writes it.
fn shown(d: &Value, key: &str, default: Value) -> Result<String, Failed> {
    match d {
        Value::Object(o) => Ok(py_str(o.get(key).unwrap_or(&default))),
        other => Err(Failed::Raised("AttributeError".into(), format!("'{}' object has no attribute 'get'", type_name(other)))),
    }
}

const CSS: &str = "body{font:14px system-ui,sans-serif;background:#f6f6f6;color:#222;margin:32px}main{max-width:1100px;margin:auto;background:white;padding:28px;border-radius:14px}.grid{display:grid;grid-template-columns:repeat(4,1fr);gap:12px}.card{border:1px solid #ddd;border-radius:10px;padding:12px}table{width:100%;border-collapse:collapse;margin:12px 0 28px}th,td{text-align:left;padding:7px;border-bottom:1px solid #eee;vertical-align:top}pre{white-space:pre-wrap;word-break:break-word}.state{font-weight:700}small{color:#666}";

/// `render_diagnostics_html(report_text)`: the report as a page a person reads (health, the first failure, the incidents, the
/// timeline, then the evidence). Text that is not JSON is shown as it is.
pub fn render_html(report_text: &str) -> Result<String, Failed> {
    let Some(payload) = loads(report_text)? else {
        let head: String = report_text.chars().take(180_000).collect();
        return Ok(format!("<html><body><h1>Archive X Diagnostic Report</h1><pre>{}</pre></body></html>", html_escape(&head)));
    };
    let obs = or(get(&payload, "observability")?, json!({}));
    let health = or(get(&obs, "diagnostic_health")?, json!({}));
    let correlation = or(get(&payload, "correlation_index")?, json!({}));
    let incidents = or(get(&correlation, "incident_analysis")?, or(get(&obs, "incident_analysis")?, json!({})));
    let first = or(get(&incidents, "first_failure")?, json!({}));
    let mut table = String::new();
    for item in rows(get(&incidents, "incidents")?)?.iter().take(20) {
        table.push_str(&cells(item, &["severity", "event", "first_seen", "occurrences", "message"])?);
    }
    let timeline_rows = rows(get(&correlation, "timeline")?)?;
    let mut timeline = String::new();
    for item in &timeline_rows[timeline_rows.len().saturating_sub(80)..] {
        timeline.push_str(&cells(item, &["ts", "level", "event", "message"])?);
    }
    let p = payload.as_object().expect("an object: read above");
    let evidence: Map<String, Value> = p.iter().filter(|(k, _)| *k != "correlation_index" && *k != "observability").map(|(k, v)| (k.clone(), v.clone())).collect();
    let evidence_text: String = dumps_indent(&Value::Object(evidence), 2, false).chars().take(120_000).collect();
    let scope = or(get(&or(get(&payload, "diagnostic_scope")?, json!({})), "launch_id")?, json!("current"));
    let schema = shown(&payload, "schema", json!("-"))?;
    let state = py_str(&or(get(&health, "state")?, json!("UNKNOWN")));
    let incidents_html = if table.is_empty() { "<tr><td colspan=\"5\">No incidents detected.</td></tr>".to_string() } else { table };
    let timeline_html = if timeline.is_empty() { "<tr><td colspan=\"4\">No timeline entries.</td></tr>".to_string() } else { timeline };
    Ok(format!(
        "<!doctype html><html><head><meta charset='utf-8'><title>Archive X Diagnostic Report</title><style>{CSS}</style></head><body><main>\n\
<h1>Archive X Diagnostic Report</h1><p><small>Schema {schema} · Scope: {scope}</small></p>\n\
<div class='grid'><div class='card'><small>Health</small><div class='state'>{state}</div></div><div class='card'><small>Recent failures</small><div class='state'>{failures}</div></div><div class='card'><small>Incidents</small><div class='state'>{count}</div></div><div class='card'><small>Duplicate events</small><div class='state'>{duplicates}</div></div></div>\n\
<h2>First failure</h2><pre>{first}</pre>\n\
<h2>Incident summary</h2><table><thead><tr><th>Severity</th><th>Event</th><th>First seen</th><th>Count</th><th>Message</th></tr></thead><tbody>{incidents_html}</tbody></table>\n\
<h2>Timeline</h2><table><thead><tr><th>Time</th><th>Level</th><th>Event</th><th>Message</th></tr></thead><tbody>{timeline_html}</tbody></table>\n\
<h2>Evidence</h2><pre>{evidence}</pre>\n\
</main></body></html>",
        scope = html_escape(&py_str(&scope)),
        state = html_escape(&state),
        failures = shown(&health, "recent_failures", json!(0))?,
        count = shown(&incidents, "active_incident_count", json!(0))?,
        duplicates = shown(&obs, "duplicate_events", json!(0))?,
        first = html_escape(&dumps_indent(&first, 2, false)),
        evidence = html_escape(&evidence_text),
    ))
}

/// A report to download: its media type, its text and its headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Download {
    pub status: u16,
    pub content_type: &'static str,
    pub body: String,
    pub headers: Vec<(String, String)>,
}

/// What became of making the report within the route's deadline.
#[derive(Debug, Clone, PartialEq)]
pub enum Collected {
    Done(Value),
    /// It took longer than the 15 s the route waits.
    TimedOut,
    /// It raised: the exception's type and message.
    Raised(String, String),
}

/// What the report routes need besides the report.
pub trait ReportRoutes {
    /// `content_mode.get_mode(db) == "sfw"`.
    fn is_sfw(&mut self) -> bool;
    /// `flush_diagnostics()`: the event stream written out before it is read.
    fn flush(&mut self);
    /// `os.getenv("ARCHIVE_X_LAUNCH_ID")`.
    fn launch_id_env(&mut self) -> Option<String>;
    /// `db.log(message, "WARN", event=...)`; an error there is ignored.
    fn log_warning(&mut self, message: &str, event: &str);
    /// `datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")`.
    fn utc_stamp(&mut self) -> String;
}

/// The items the JSON report holds.
pub const REPORT_ITEMS: [&str; 11] = [
    "PLAYBACK_LOG",
    "PLAYBACK_STATUS",
    "APPLICATION_LOGS",
    "CLI_LAUNCHER_LOG",
    "APPLICATION_EVENTS",
    "RUNTIME_SNAPSHOT",
    "ENVIRONMENT",
    "CORRELATION_INDEX",
    "PROCESS_TOPOLOGY",
    "BROWSER_DIAGNOSTICS",
    "METADATA_ASSETS",
];
/// The items the HTML report holds.
pub const HTML_ITEMS: [&str; 12] = [
    "PLAYBACK_LOG",
    "APPLICATION_LOGS",
    "CLI_LAUNCHER_LOG",
    "APPLICATION_EVENTS",
    "RUNTIME_SNAPSHOT",
    "ENVIRONMENT",
    "CORRELATION_INDEX",
    "PROCESS_TOPOLOGY",
    "BROWSER_DIAGNOSTICS",
    "METADATA_ASSETS",
    "TELEGRAM_TRANSFER",
    "CONTENT_AUTOMATION",
];
pub const REPORT_MAX_CHARS: i64 = 180_000;

const SFW_REFUSAL: &str = "Logs can mention adult file and channel names. Switch to NSFW to export them.";

fn refused() -> Download {
    Download { status: 403, content_type: "application/json", body: ax_core::pyjson::dumps_with(&json!({"detail": SFW_REFUSAL}), false, (",", ":")), headers: Vec::new() }
}

/// The launch the report is about: this run's unless `scope` is `all` (any case).
fn scope_launch(host: &mut dyn ReportRoutes, scope: &str) -> Option<String> {
    if scope.to_lowercase() == "all" {
        None
    } else {
        host.launch_id_env()
    }
}

/// `GET /api/diagnostics/report?scope=...`: the report as a JSON file. Refused in SFW, as the logs are. The host flushes the event
/// stream ([`ReportRoutes::flush`]), works out the launch ([`report_launch`]), makes the report with [`collect_diagnostics`] for
/// [`REPORT_ITEMS`] within 15 s, and hands over what became of it; a report that failed is answered with a short record of why.
pub fn report_download(host: &mut dyn ReportRoutes, scope: &str, collected: Collected) -> Download {
    let launch = scope_launch(host, scope);
    let body = match collected {
        Collected::Done(report) => py_str(&report["text"]),
        failed => {
            let (kind, message, log, event) = match &failed {
                Collected::TimedOut => (
                    "DiagnosticCollectionTimeout".to_string(),
                    "Full diagnostic collection exceeded the 15 second support-download deadline. The application remained responsive; the report contains a bounded failure record instead of hanging the download.".to_string(),
                    "Diagnostic report collection exceeded 15s; returned bounded fallback report".to_string(),
                    "diagnostics.report.timeout",
                ),
                Collected::Raised(t, m) => (
                    t.clone(),
                    m.chars().take(1000).collect(),
                    format!("Diagnostic report collection failed: {t}: {m}"),
                    "diagnostics.report.error",
                ),
                Collected::Done(_) => unreachable!(),
            };
            let current = host.launch_id_env().filter(|s| !s.is_empty()).unwrap_or_else(|| "-".into());
            let body = json!({
                "schema": 6, "kind": "DIAGNOSTICS", "partial": true,
                "diagnostic_scope": {"launch_id": launch.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| "all persisted launches".into()), "current_process_launch_id": current},
                "error": {"type": kind, "message": message},
            });
            host.log_warning(&log, event);
            dumps_indent(&body, 2, true)
        }
    };
    let stamp = host.utc_stamp();
    let length = body.len();
    Download {
        status: 200,
        content_type: "application/json",
        body,
        headers: vec![
            ("Content-Disposition".into(), format!("attachment; filename=\"archive-x-diagnostic-report-{stamp}.json\"")),
            ("Content-Length".into(), length.to_string()),
            ("Cache-Control".into(), "no-store, no-cache, must-revalidate".into()),
            ("Pragma".into(), "no-cache".into()),
            ("X-Archive-X-Diagnostic-Report".into(), "1".into()),
        ],
    }
}

/// The launch a report route asks [`collect_diagnostics`] for: this run's unless `scope` is `all`. `None` from a route refused in
/// SFW, after which no report is to be made ([`report_refused`] answers).
pub fn report_launch(host: &mut dyn ReportRoutes, scope: &str) -> Option<Option<String>> {
    if host.is_sfw() {
        return None;
    }
    host.flush();
    Some(scope_launch(host, scope))
}

/// The answer of a report route in SFW.
pub fn report_refused() -> Download {
    refused()
}

/// `GET /api/diagnostics/report/html?scope=...`: the same evidence ([`HTML_ITEMS`]) as a page. `collected` is what became of the
/// report; a report that failed, or a page that cannot be made of it, is a short page naming the error's type.
pub fn report_html(host: &mut dyn ReportRoutes, collected: Collected) -> Download {
    let page = match &collected {
        Collected::Done(report) => render_html(&py_str(&report["text"])).map_err(|e| match e {
            Failed::Raised(t, _) => t,
            Failed::Unsure => "Unsure".into(),
        }),
        Collected::TimedOut => Err("TimeoutError".into()),
        Collected::Raised(t, _) => Err(t.clone()),
    };
    let body = page.unwrap_or_else(|kind| {
        format!(
            "<html><body><h1>Archive X Diagnostic Report</h1><pre>{}</pre></body></html>",
            dumps_indent(&json!({"partial": true, "error": kind}), 2, true)
        )
    });
    let stamp = host.utc_stamp();
    Download {
        status: 200,
        content_type: "text/html; charset=utf-8",
        body,
        headers: vec![
            ("Content-Disposition".into(), format!("attachment; filename=\"archive-x-diagnostic-report-{stamp}.html\"")),
            ("Cache-Control".into(), "no-store, no-cache, must-revalidate".into()),
            ("Pragma".into(), "no-cache".into()),
            ("X-Archive-X-Diagnostic-Report".into(), "1".into()),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_as_python_does() {
        assert_eq!(html_escape("<a href=\"x\">'&'</a>"), "&lt;a href=&quot;x&quot;&gt;&#x27;&amp;&#x27;&lt;/a&gt;");
    }

    #[test]
    fn secrets_are_hidden_at_any_depth() {
        let v = json!({"API_KEY": 1, "a": [{"user_phone": "x", "ok": 2}], "Password2": {"b": 1}});
        assert_eq!(safe_json(&v), json!({"API_KEY": "<REDACTED>", "a": [{"user_phone": "<REDACTED>", "ok": 2}], "Password2": "<REDACTED>"}));
    }
}
