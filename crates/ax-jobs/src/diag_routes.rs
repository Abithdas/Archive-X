//! The diagnostics routes of `web/routes_system.py`: `/api/watchdogs`, `/api/diagnostics/ignored-errors`, `/summary`, `/playback`,
//! `/playback-incident`, `/metrics` (with its reset and its download), `/logs` and `/client`. Each mode sees only its own tasks, and SFW
//! sees none of the text that can name an adult file or channel (event and error text, the log tail, what browsers sent), only counts.
//!
//! Like the rest of Phase 3 this is a library the app does not serve yet. What the routes read from the diagnostic ledger, the event
//! stream, the browser telemetry, the ignored errors, the playback engine and the log files is behind [`DiagnosticsHost`]; the host
//! builds those with `ax_diag` (the ledger, the event writer, the browser merge, the redacted tail). The three per-feature areas of the
//! summary (Metadata & Assets, Telegram Transfer, Content Automation) are read by the host too, for now.
//!
//! Recorded from the real routes over a real database by `tools/parity/gen_diag_routes_vectors.py` and replayed by
//! `tests/diag_routes.rs`: the status, the body (as text, where Python's key order is fixed) and what the routes changed, in order.

use crate::job_mode::{modes_of, split_by_mode, watchdogs_for_mode, Jobs};
use crate::job_routes::Reply;
use crate::manager_policy::{py_str, truthy};
use crate::status_routes::{active_jobs_view, jobs_of_this_mode, ServerError, StatusHost, R};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};

/// What the diagnostics routes need besides what the status reads. Each method is one Python call.
pub trait DiagnosticsHost: StatusHost {
    /// `db.active_jobs()`: the jobs still to do or running, by `created_at`.
    fn active_jobs(&mut self) -> Jobs;
    /// `db.get_job(job_id)`.
    fn get_job(&mut self, job_id: &str) -> Option<Map<String, Value>>;
    /// `swallowed.snapshot(limit)`: the errors best-effort code ignored, most frequent first.
    fn ignored_errors(&mut self, limit: usize) -> Vec<Value>;
    /// `observability_snapshot(recent_limit=..., errors_limit=...)`, the ledger's snapshot (`ax_diag::observability::Ledger::snapshot`).
    fn observability_snapshot(&mut self, recent_limit: i64, errors_limit: i64) -> Value;
    /// `observability.diagnostic_health()`.
    fn diagnostic_health(&mut self) -> Value;
    /// `metadata_assets_diagnostics(db, limit=...)`.
    fn metadata_assets(&mut self, limit: i64) -> Value;
    /// `telegram_transfer_diagnostics(db, limit=...)`.
    fn telegram_transfer(&mut self, limit: i64) -> Value;
    /// `content_automation_diagnostics(db, limit=...)`.
    fn content_automation_area(&mut self, limit: i64) -> Value;
    /// `recent_structured_events(limit)`: the ledger's recent events.
    fn structured_events(&mut self, limit: i64) -> Vec<Value>;
    /// The playback engine's `status()`; `None` when there is no engine.
    fn playback_status(&mut self) -> Option<Value>;
    /// `browser_diagnostics_snapshot()` (`ax_diag::diagnostics::BrowserDiagnostics::snapshot`).
    fn browser_snapshot(&mut self) -> Value;
    /// `str(Path(config.PLAYBACK_LOG_PATH).resolve())`.
    fn playback_log_path(&mut self) -> String;
    /// `ai_evidence._tail_lines(playback log, limit)`: its last lines, redacted.
    fn playback_log_tail(&mut self, limit: i64) -> Vec<String>;
    /// `config.now_iso()`.
    fn now_iso(&mut self) -> String;
    /// `record_event(event=..., level=..., message=..., details=...)` (`ax_diag::diagnostics::event_item`, the ledger, the stream).
    fn record_event(&mut self, event: &str, level: &str, message: &str, details: Value);
    /// `http_metrics_snapshot()`.
    fn http_metrics(&mut self) -> Value;
    /// `reset_http_metrics()`.
    fn reset_http_metrics(&mut self) -> Value;
    /// `datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")`.
    fn utc_stamp(&mut self) -> String;
    /// `ingest_browser_diagnostics(...)` (`BrowserDiagnostics::ingest`); `Err` when it raises.
    fn ingest_browser(&mut self, session_id: &str, snapshot: &Map<String, Value>, resources: &[Value], events: &[Value]) -> Result<(), String>;
    /// `time.monotonic()`.
    fn monotonic(&mut self) -> f64;
    /// When the last browser snapshot was written to the event log (`_BROWSER_STATE["last_log_monotonic"]`), 0 for never.
    fn last_browser_log(&mut self) -> f64;
    fn set_last_browser_log(&mut self, at: f64);
}

fn ok(body: Value) -> Reply {
    Reply { status: 200, body }
}

fn error(status: u16, detail: &str) -> Reply {
    Reply { status, body: json!({ "detail": detail }) }
}

fn server_error() -> Reply {
    Reply { status: 500, body: json!("Internal Server Error") }
}

fn reply(out: R<Value>) -> Reply {
    out.map(ok).unwrap_or_else(|_| server_error())
}

/// `str(value)[:n]`, by characters as Python slices.
fn cut(v: &Value, n: usize) -> String {
    py_str(v).chars().take(n).collect()
}

/// `value or fallback`.
fn or(v: Option<&Value>, fallback: Value) -> Value {
    v.filter(|x| truthy(x)).cloned().unwrap_or(fallback)
}

/// `{**row, key: value}`: the key keeps its place when the row has it, and goes last when not.
fn with(row: &Map<String, Value>, key: &str, value: Value) -> Value {
    let mut row = row.clone();
    row.insert(key.into(), value);
    Value::Object(row)
}

/// `x.get(key)` on a row that Python requires to be a dict.
fn field<'a>(x: &'a Value, key: &str) -> R<&'a Value> {
    x.as_object().map(|o| o.get(key).unwrap_or(&Value::Null)).ok_or(ServerError)
}

fn sfw(host: &mut dyn DiagnosticsHost) -> bool {
    host.content_mode() == "sfw"
}

/// The other mode's active jobs: `split_by_mode(db, db.active_jobs(), mode)[1]`.
fn others(host: &mut dyn DiagnosticsHost, mode: &str) -> Jobs {
    let rows = host.active_jobs();
    let modes = modes_of(&rows, |ids| host.channel_ratings(ids));
    split_by_mode(rows, &modes, mode).1
}

/// `GET /api/watchdogs`: the watchdog state of the open mode's tasks.
pub fn watchdogs(host: &mut dyn DiagnosticsHost) -> Reply {
    let Some(snapshot) = host.watchdogs() else { return ok(json!({"overall": "UNKNOWN", "jobs": []})) };
    let mode = host.content_mode();
    let other = others(host, &mode);
    ok(watchdogs_for_mode(snapshot, &other, mode == "sfw"))
}

/// `[{**r, "message": ""} for r in rows]`: a row that is not an object raises.
fn blank_messages(rows: &[Value]) -> R<Vec<Value>> {
    rows.iter().map(|r| r.as_object().map(|o| with(o, "message", json!(""))).ok_or(ServerError)).collect()
}

/// `GET /api/diagnostics/ignored-errors`: in SFW an ignored error keeps where it happened, its type and counts; its text, which can
/// hold a file path, is blank.
pub fn ignored_errors(host: &mut dyn DiagnosticsHost) -> Reply {
    let rows = host.ignored_errors(100);
    let items = if sfw(host) { blank_messages(&rows) } else { Ok(rows) };
    reply(items.map(|items| json!({"ok": true, "items": items})))
}

/// The summary is polled every 5 s by each open Operations page: one answer per mode is kept for 3 s and shared (`SnapshotCache(3.0)`).
#[derive(Debug, Default)]
pub struct SummaryCache {
    kept: HashMap<String, (f64, Value)>,
}

const SUMMARY_TTL: f64 = 3.0;

/// `GET /api/diagnostics/summary`, through the open mode's cache. A summary that fails is not kept: the next call builds it again.
pub fn summary(host: &mut dyn DiagnosticsHost, cache: &mut SummaryCache) -> Reply {
    let mode = host.content_mode();
    let now = host.monotonic();
    if let Some((at, value)) = cache.kept.get(&mode) {
        if now - at < SUMMARY_TTL {
            return ok(value.clone());
        }
    }
    match build_summary(host) {
        Ok(value) => {
            let at = host.monotonic();
            cache.kept.insert(mode, (at, value.clone()));
            ok(value)
        }
        Err(_) => server_error(),
    }
}

/// `_build_diagnostics_summary`: the ledger's snapshot with the ignored errors, the three feature areas, the watchdogs, the active
/// jobs and Telegram's performance; in SFW as [`summary_for_sfw`] leaves it.
pub fn build_summary(host: &mut dyn DiagnosticsHost) -> R<Value> {
    let mut payload = match host.observability_snapshot(60, 30) {
        Value::Object(o) => o,
        _ => return Err(ServerError),
    };
    payload.insert("ignored_errors".into(), Value::Array(host.ignored_errors(20)));
    payload.insert("metadata_assets".into(), host.metadata_assets(8));
    payload.insert("telegram_transfer".into(), host.telegram_transfer(8));
    payload.insert("content_automation".into(), host.content_automation_area(8));
    payload.insert("diagnostic_health".into(), host.diagnostic_health());
    let watchdogs = host.watchdogs();
    payload.insert("watchdogs".into(), watchdogs.clone().unwrap_or_else(|| json!({})));
    // `_active_jobs_view()` with no arguments: the open mode's active jobs, and the watchdogs read again
    let rows = host.active_jobs();
    let (active, _) = jobs_of_this_mode(host, rows);
    let wd = host.watchdogs().unwrap_or(Value::Null);
    payload.insert("active_jobs".into(), Value::Array(active_jobs_view(host, &active, &wd)?));
    payload.insert("telegram".into(), host.telegram_performance().unwrap_or_else(|| json!({})));
    if sfw(host) {
        summary_for_sfw(host, &mut payload)?;
    }
    Ok(Value::Object(payload))
}

/// The text of an area's job row that can name a file or a channel; blank in SFW.
const AREA_TEXT: [&str; 7] = ["current_item", "current_operation", "error", "message", "source", "source_channels", "destination_channel"];
const AREAS: [&str; 3] = ["metadata_assets", "telegram_transfer", "content_automation"];
const AREA_LISTS: [&str; 4] = ["active", "recent", "children", "issues"];

/// The rows of `a.get(k) or []` that are objects. Python iterates what is there: a list's items, a text's characters or an object's
/// keys (none of them an object); a number or `true` cannot be iterated and raises.
fn area_rows(v: Option<&Value>) -> R<Vec<&Map<String, Value>>> {
    match v {
        Some(Value::Array(items)) => Ok(items.iter().filter_map(Value::as_object).collect()),
        Some(x) if truthy(x) && !x.is_string() && !x.is_object() => Err(ServerError),
        _ => Ok(Vec::new()),
    }
}

/// `_diagnostics_for_sfw`: event and error text can name adult files and channels, so it goes (the logs are refused in SFW); of the
/// areas' jobs only the SFW mode's are listed, with their text blank as on the status. Counts stay.
fn summary_for_sfw(host: &mut dyn DiagnosticsHost, payload: &mut Map<String, Value>) -> R<()> {
    for key in ["recent", "recent_errors"] {
        payload.insert(key.into(), json!([]));
    }
    let ignored: Vec<Value> = match payload.get("ignored_errors") {
        Some(Value::Array(rows)) => rows.iter().filter_map(Value::as_object).map(|r| with(r, "message", json!(""))).collect(),
        _ => Vec::new(),
    };
    payload.insert("ignored_errors".into(), Value::Array(ignored));
    payload.insert("error_fingerprints".into(), json!({}));
    if let Some(Value::Object(incidents)) = payload.get_mut("incident_analysis") {
        incidents.insert("first_failure".into(), Value::Null);
        incidents.insert("incidents".into(), json!([]));
    }
    // the jobs the areas name, and the mode of those still saved (a job no longer saved is not shown either)
    let mut ids = BTreeSet::new();
    for area in AREAS {
        if let Some(Value::Object(a)) = payload.get(area) {
            for k in AREA_LISTS {
                for x in area_rows(a.get(k))? {
                    ids.insert(py_str(&or(x.get("job_id"), json!(""))));
                }
            }
        }
    }
    let rows: Jobs = ids.iter().filter(|i| !i.is_empty()).filter_map(|i| host.get_job(i)).collect();
    let modes = modes_of(&rows, |ids| host.channel_ratings(ids));
    let shown: BTreeSet<String> = modes.iter().filter(|(_, m)| m.is_empty() || **m == "sfw").map(|(i, _)| i.clone()).collect();
    for area in AREAS {
        let Some(Value::Object(a)) = payload.get_mut(area) else { continue };
        for k in AREA_LISTS {
            let Some(Value::Array(items)) = a.get(k) else { continue };
            let kept: Vec<Value> = items
                .iter()
                .filter_map(Value::as_object)
                .filter(|x| shown.contains(&py_str(&or(x.get("job_id"), json!("")))) && x.get("source") != Some(&json!("structured_event")))
                .map(|x| Value::Object(x.iter().map(|(f, v)| (f.clone(), if AREA_TEXT.contains(&f.as_str()) { json!("") } else { v.clone() })).collect()))
                .collect();
            a.insert(k.into(), Value::Array(kept));
        }
        if a.contains_key("collection_error") {
            a.insert("collection_error".into(), json!(""));
        }
    }
    let other = others(host, "sfw");
    let watchdogs = payload.get("watchdogs").cloned().unwrap_or(Value::Null);
    payload.insert("watchdogs".into(), watchdogs_for_mode(watchdogs, &other, true));
    Ok(())
}

/// The playback events among the ledger's recent ones (`str(x.get("event") or "").startswith("playback.")`), the last `keep`.
fn playback_events(events: Vec<Value>, keep: usize) -> R<Vec<Value>> {
    let mut found = Vec::new();
    for x in events {
        if py_str(&or(Some(field(&x, "event")?), json!(""))).starts_with("playback.") {
            found.push(x);
        }
    }
    let skip = found.len().saturating_sub(keep);
    Ok(found.split_off(skip))
}

/// `GET /api/diagnostics/playback`: a fast, bounded playback-only report. In SFW the log text goes, as the logs do: events, the log
/// tail and what browsers sent can name adult videos; the open video's title is blank (`engine_status_for_mode`).
pub fn playback(host: &mut dyn DiagnosticsHost) -> Reply {
    reply(playback_report(host))
}

fn playback_report(host: &mut dyn DiagnosticsHost) -> R<Value> {
    let server = match host.playback_status() {
        Some(mut status) => {
            if let Some(Value::Object(current)) = status.get("current_video").cloned() {
                if sfw(host) {
                    status["current_video"] = with(&current, "title", json!(""));
                }
            }
            status
        }
        None => json!({"running": false}),
    };
    let sfw = sfw(host);
    let recent = if sfw { Vec::new() } else { playback_events(host.structured_events(100), 40)? };
    let captured_at = host.now_iso();
    let browser = if sfw { json!({}) } else { host.browser_snapshot() };
    let path = host.playback_log_path();
    let tail = if sfw { Vec::new() } else { host.playback_log_tail(200) };
    let health = match host.observability_snapshot(20, 10) {
        Value::Object(o) => or(o.get("diagnostic_health"), json!({})),
        _ => return Err(ServerError),
    };
    Ok(json!({
        "schema": 1, "kind": "PLAYBACK_DIAGNOSTICS", "captured_at": captured_at,
        "playback": server, "browser": browser,
        "playback_log_path": path, "playback_log_tail": tail,
        "recent_playback_events": recent, "diagnostic_health": health,
    }))
}

/// The parts of the engine's status a playback incident keeps (a set in Python, so their order there changes from run to run).
const PLAYBACK_KEYS: [&str; 20] = [
    "running",
    "transfer_connections",
    "concurrency",
    "adaptive_max_concurrency",
    "queued",
    "active",
    "http_streams",
    "cached_videos",
    "downloaded",
    "served",
    "playback_sessions",
    "playback_generations",
    "speed",
    "flood_premium_waits",
    "flood_premium_wait_until",
    "completed_by_priority",
    "metrics",
    "playback_qos",
    "buffer_controller",
    "range_policy",
];

/// The first `n` items of a list value, or none when it is not a list.
fn first(v: &Value, n: usize) -> Value {
    match v {
        Value::Array(items) => Value::Array(items.iter().take(n).cloned().collect()),
        _ => json!([]),
    }
}

/// `POST /api/diagnostics/playback-incident`: a small, immediate snapshot of a stalled player, recorded as a `playback.incident`
/// event. `body` is the JSON sent, `None` when it was not JSON (read as `{}`). The incident is recorded in either mode; in SFW the
/// log text it is answered with is not shown.
pub fn playback_incident(host: &mut dyn DiagnosticsHost, body: Option<&Value>) -> Reply {
    reply(incident(host, body))
}

fn incident(host: &mut dyn DiagnosticsHost, body: Option<&Value>) -> R<Value> {
    let empty = Map::new();
    let body = body.and_then(Value::as_object).unwrap_or(&empty);
    let at = |k: &str| body.get(k).cloned().unwrap_or(Value::Null);
    let media = body.get("media").and_then(Value::as_object).unwrap_or(&empty);
    let m = |k: &str| media.get(k).cloned().unwrap_or(Value::Null);
    let server = host.playback_status().unwrap_or_else(|| json!({"running": false}));
    let captured_at = host.now_iso();
    let incident = json!({
        "reason": cut(&or(body.get("reason"), json!("unknown")), 40),
        "channel_id": at("channel_id"), "message_id": at("message_id"),
        "position": m("current_time"), "duration": m("duration"), "ready_state": m("ready_state"), "network_state": m("network_state"),
        "paused": m("paused"), "seeking": m("seeking"),
        "buffered": first(&m("buffered"), 12), "seekable": first(&m("seekable"), 12), "error": m("error"),
        "browser_session_id": cut(&or(body.get("session_id"), json!("-")), 80),
        "captured_at": captured_at,
    });
    let server = server.as_object().ok_or(ServerError)?;
    let playback: Map<String, Value> = PLAYBACK_KEYS.iter().filter_map(|k| server.get(*k).map(|v| (k.to_string(), v.clone()))).collect();
    let recent = playback_events(host.structured_events(80), 30)?;
    let message = format!("Playback incident: {}", incident["reason"].as_str().unwrap_or_default());
    let details = json!({"component": "playback", "incident": incident, "server_playback": playback, "recent_playback_events": recent});
    host.record_event("playback.incident", "WARN", &message, details);
    let path = host.playback_log_path();
    let sfw = sfw(host);
    let tail = if sfw { Vec::new() } else { host.playback_log_tail(120) };
    Ok(json!({
        "ok": true, "incident": incident, "playback": playback,
        "playback_log_path": path, "playback_log_tail": tail,
        "recent_playback_events": if sfw { Vec::new() } else { recent },
    }))
}

/// `GET /api/diagnostics/metrics`.
pub fn metrics(host: &mut dyn DiagnosticsHost) -> Reply {
    ok(host.http_metrics())
}

/// `POST /api/diagnostics/metrics/reset`.
pub fn metrics_reset(host: &mut dyn DiagnosticsHost) -> Reply {
    ok(host.reset_http_metrics())
}

/// A file the browser downloads: its media type, its bytes and its headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Download {
    pub content_type: &'static str,
    pub body: String,
    pub headers: Vec<(String, String)>,
}

/// The value with every object's keys sorted, as `json.dumps(sort_keys=True)` writes them (by code point, which is the byte order).
fn sorted(v: &Value) -> Value {
    match v {
        Value::Object(o) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort();
            Value::Object(keys.into_iter().map(|k| (k.clone(), sorted(&o[k]))).collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// `GET /api/diagnostics/metrics/export`: the bounded HTTP telemetry window as a JSON file, not kept anywhere.
pub fn metrics_export(host: &mut dyn DiagnosticsHost) -> Download {
    let payload = host.http_metrics();
    let stamp = host.utc_stamp();
    Download {
        content_type: "application/json",
        body: ax_core::pyjson::dumps_with(&sorted(&payload), false, (",", ":")),
        headers: vec![("Content-Disposition".into(), format!("attachment; filename=\"archive-x-http-telemetry-{stamp}.json\"")), ("Cache-Control".into(), "no-store".into())],
    }
}

/// `GET /api/diagnostics/logs`: the ledger's recent events, refused in SFW. `limit` is the query's integer (`None` when not given);
/// `level`, when not blank, keeps the events of that level.
pub fn logs(host: &mut dyn DiagnosticsHost, limit: Option<i64>, level: &str) -> Reply {
    if sfw(host) {
        return error(403, "Logs can mention adult file and channel names. Switch to NSFW to read them.");
    }
    let limit = match limit {
        Some(n) if n != 0 => n,
        _ => 120,
    };
    let items = host.structured_events(limit.clamp(1, 500));
    let wanted = ax_core::scene_parser::py_strip(level).to_uppercase();
    let items = if wanted.is_empty() {
        items
    } else {
        let mut kept = Vec::new();
        for x in items {
            let Ok(level) = field(&x, "level") else { return server_error() };
            if py_str(&or(Some(level), json!(""))).to_uppercase() == wanted {
                kept.push(x);
            }
        }
        kept
    };
    ok(json!({"count": items.len(), "items": items}))
}

/// The browser event types that are errors when they come with no level.
const ERROR_TYPES: [&str; 4] = ["js.exception", "js.unhandled_rejection", "api.error", "api.network_error"];
const LEVELS: [&str; 5] = ["DEBUG", "INFO", "WARN", "ERROR", "SUCCESS"];
/// How often a browser snapshot is written to the event log when nothing in it is a warning, in seconds.
const BROWSER_LOG_EVERY: f64 = 15.0;

/// `POST /api/diagnostics/client`: a diagnostics report from the browser. Its telemetry is merged; a snapshot of it goes to the event
/// log when it holds a warning or an error, or every 15 s; and each of its first 40 events is recorded. `body` is `None` when the
/// request was not JSON.
pub fn client(host: &mut dyn DiagnosticsHost, body: Option<&Value>) -> Reply {
    let Some(body) = body else { return error(400, "Invalid diagnostics payload") };
    let Some(Value::Array(events)) = body.as_object().and_then(|b| b.get("events")) else { return error(400, "events must be an array") };
    let b = body.as_object().expect("an object: it has events");
    let empty = Map::new();
    let snapshot = b.get("snapshot").and_then(Value::as_object).unwrap_or(&empty);
    let resources: &[Value] = match b.get("resources") {
        Some(Value::Array(r)) => r,
        _ => &[],
    };
    let session_id = cut(&or(b.get("session_id"), or(snapshot.get("session_id"), json!("-"))), 80);
    if host.ingest_browser(&session_id, snapshot, resources, events).is_err() {
        return server_error();
    }
    // the durable log keeps a snapshot at a bounded cadence; the resource samples stay in the report's ledger
    let now = host.monotonic();
    let last = host.last_browser_log();
    let level_of = |x: &Value| x.as_object().map(|o| py_str(&or(o.get("level"), json!(""))).to_uppercase());
    let important = events.iter().take(40).any(|x| matches!(level_of(x).as_deref(), Some("WARN" | "ERROR")));
    if important || now - last >= BROWSER_LOG_EVERY {
        let details = json!({"component": "browser", "session_id": session_id, "browser_snapshot": snapshot});
        host.record_event("browser.telemetry.snapshot", if important { "WARN" } else { "INFO" }, "Browser diagnostic snapshot", details);
        host.set_last_browser_log(now);
    }
    let mut accepted = 0;
    for raw in events.iter().take(40) {
        let Value::Object(raw) = raw else { continue };
        let at = |k: &str| raw.get(k).cloned().unwrap_or(Value::Null);
        let text = |k: &str, n: usize| cut(&or(raw.get(k), json!("")), n);
        let typ = cut(&or(raw.get("type"), json!("client.event")), 80);
        let details = json!({
            "component": "browser", "url": text("url", 500), "page": text("page", 300), "status": at("status"),
            "method": text("method", 16), "duration_ms": at("duration_ms"), "browser": text("browser", 100),
            "data": if at("data").is_object() { at("data") } else { json!({}) },
        });
        let fallback = if ERROR_TYPES.contains(&typ.as_str()) {
            "ERROR"
        } else if typ == "resource.load_error" {
            "WARN"
        } else {
            "INFO"
        };
        let level = py_str(&or(raw.get("level"), json!(fallback))).to_uppercase();
        let level = if LEVELS.contains(&level.as_str()) { level } else { "INFO".into() };
        host.record_event(&typ, &level, &text("message", 1000), details);
        accepted += 1;
    }
    ok(json!({"ok": true, "accepted": accepted}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_sort_by_code_point() {
        let v = json!({"b": 1, "a": {"z": [{"y": 1, "x": 2}], "B": 0}, "ü": 1, "A": 2});
        assert_eq!(ax_core::pyjson::dumps_with(&sorted(&v), false, (",", ":")), r#"{"A":2,"a":{"B":0,"z":[{"x":2,"y":1}]},"b":1,"ü":1}"#);
    }

    #[test]
    fn a_list_where_rows_go_has_none_and_a_number_raises() {
        assert_eq!(area_rows(Some(&json!("text"))).unwrap().len(), 0);
        assert_eq!(area_rows(Some(&json!({"k": 1}))).unwrap().len(), 0);
        assert_eq!(area_rows(Some(&json!(0))).unwrap().len(), 0);
        assert!(area_rows(Some(&json!(5))).is_err());
        assert!(area_rows(Some(&json!(true))).is_err());
        assert_eq!(area_rows(Some(&json!([{"a": 1}, 2]))).unwrap().len(), 1);
    }
}
