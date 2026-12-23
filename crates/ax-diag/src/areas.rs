//! The diagnostics summary's feature areas, `metadata_assets_diagnostics`, `telegram_transfer_diagnostics` and
//! `content_automation_diagnostics` of `core/diagnostics.py`: bounded evidence for Metadata & Assets, the Telegram Transfer Manager and
//! Content Automation, joined from the durable job rows, a few counts and the recent structured events.
//!
//! What they read from the database and the event stream is behind [`AreaHost`]. Python collects inside one `try`: when something
//! raises, what was gathered so far is kept and `collection_error` says so ([`COLLECTION_ERROR`]; for Metadata & Assets,
//! `{"type": "error", "message": ...}`), the exception itself going to the log, not to the page; the same happens here when the port
//! meets what makes Python raise. A job detail Python's
//! `json` reads and serde does not, or a number `int()` reads that this port does not, gives [`Unsure`].
//!
//! Recorded from Python over a real database by `tools/parity/gen_areas_vectors.py` and replayed by `tests/areas.rs`; Metadata & Assets
//! by `tools/parity/gen_metadata_area_vectors.py` and `tests/metadata_area.rs`.

use crate::diagnostics::{loads, safe};
use crate::metadata_progress::progress_snapshot;
use crate::py::{py_repr, py_str, truthy, Unsure};
use ax_core::scene_parser::py_strip;
use ax_core::text::casefold;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

/// What the areas read. An `Err` is the exception the read raised, as `"Type: message"`.
pub trait AreaHost {
    /// `db.jobs(limit=...)`: the latest jobs, newest first.
    fn jobs(&mut self, limit: i64) -> Result<Vec<Map<String, Value>>, String>;
    /// `db.active_jobs(job_type)`.
    fn active_jobs(&mut self, job_type: &str) -> Result<Vec<Map<String, Value>>, String>;
    /// `db.get_job(job_id)`.
    fn get_job(&mut self, job_id: &str) -> Result<Option<Map<String, Value>>, String>;
    /// `SELECT COUNT(*) n FROM transfer_locations WHERE status='VERIFIED'`: the `n` of its row, `None` when there is no row.
    fn verified_transfers(&mut self) -> Result<Option<Value>, String>;
    /// `content_automation._ensure_schema(db)`.
    fn ensure_automation_schema(&mut self) -> Result<(), String>;
    /// `SELECT status,COUNT(*) c FROM automation_items GROUP BY status`: (status, c) of each row.
    fn automation_counts(&mut self) -> Result<Vec<(Value, Value)>, String>;
    /// The `c` of the three counts the area shows: `"prepared"`, `"published"` and `"cleaned"` (see `content_automation_diagnostics`).
    fn automation_count(&mut self, which: &str) -> Result<Value, String>;
    /// `structured_event_tail(limit)` (`crate::diagnostics::structured_event_tail`).
    fn event_tail(&mut self, limit: i64) -> Result<Vec<Value>, Unsure>;
    /// `resource_registry.media_readiness_stats(db)`: the publication counts of every video.
    fn media_readiness(&mut self) -> Result<Value, String>;
    /// `time.time()`, for the progress of a job whose checkpoint has no clock yet.
    fn now(&mut self) -> f64;
    /// `swallowed.note(where)`: an error the area recovered from (a checkpoint the progress snapshot could not read).
    fn note_ignored(&mut self, place: &str);
}

/// Why collecting stopped.
enum Stop {
    /// Python raised: `"Type: message"`. The page is told only [`COLLECTION_ERROR`] (Python logs the exception); the text stays so the
    /// tests can check the port stops where, and as, Python raises.
    Raised(#[cfg_attr(not(test), allow(dead_code))] String),
    Unsure,
}

impl From<String> for Stop {
    fn from(text: String) -> Self {
        Stop::Raised(text)
    }
}

impl From<Unsure> for Stop {
    fn from(_: Unsure) -> Self {
        Stop::Unsure
    }
}

/// Python's name for a value's type.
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

/// `value.get(key)`, which raises unless the value is a dict.
fn get<'a>(v: &'a Value, key: &str) -> Result<&'a Value, Stop> {
    match v {
        Value::Object(o) => Ok(o.get(key).unwrap_or(&Value::Null)),
        other => Err(Stop::Raised(format!("AttributeError: '{}' object has no attribute 'get'", type_name(other)))),
    }
}

/// `value or fallback`.
fn or(v: &Value, fallback: Value) -> Value {
    if truthy(v) {
        v.clone()
    } else {
        fallback
    }
}

/// `int(value or 0)`.
fn int_or_zero(v: &Value) -> Result<i64, Stop> {
    let v = or(v, json!(0));
    match &v {
        Value::Bool(b) => Ok(*b as i64),
        Value::Number(n) => match n.as_i64() {
            Some(i) => Ok(i),
            // `int(2.9)` is 2: towards zero
            None => n.as_f64().filter(|f| f.is_finite() && f.abs() < 9.0e18).map(|f| f.trunc() as i64).ok_or(Stop::Unsure),
        },
        Value::String(s) => {
            let t = py_strip(s);
            let digits = t.strip_prefix(['+', '-']).unwrap_or(t);
            // ASCII digits with single `_` between them; any other digit Python reads is left to Python
            if !digits.is_ascii() {
                return Err(Stop::Unsure);
            }
            let ok = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit() || b == b'_') && !digits.starts_with('_') && !digits.ends_with('_') && !digits.contains("__");
            if !ok {
                return Err(Stop::Raised(format!("ValueError: invalid literal for int() with base 10: {}", py_repr(&v))));
            }
            t.replace('_', "").parse::<i64>().map_err(|_| Stop::Unsure)
        }
        other => Err(Stop::Raised(format!("TypeError: int() argument must be a string, a bytes-like object or a real number, not '{}'", type_name(other)))),
    }
}

/// `json.loads(job.get("detail") or "{}")`, where an error leaves `{}`: text that is not JSON, or a detail that is not text.
fn detail_of(job: &Map<String, Value>) -> Result<Value, Stop> {
    match job.get("detail").filter(|d| truthy(d)) {
        None => Ok(json!({})),
        Some(Value::String(s)) => Ok(loads(s)?.unwrap_or_else(|| json!({}))),
        Some(_) => Ok(json!({})),
    }
}

/// `text[:n]` by characters.
fn head(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

fn field(job: &Map<String, Value>, key: &str) -> Value {
    job.get(key).cloned().unwrap_or(Value::Null)
}

/// `job.get(key) or ""`.
fn text_or_blank(job: &Map<String, Value>, key: &str) -> Value {
    or(&field(job, key), json!(""))
}

/// `COLLECTION_ERROR`: what an area says when its collection stopped; the reason goes to Python's log, not to the page.
pub const COLLECTION_ERROR: &str = "Recent events could not be gathered: the reason is in the logs";

const TRANSFER_TYPES: [&str; 3] = ["TELEGRAM_TRANSFER", "UPLOAD_LOCAL", "MEDIA_MANAGER"];
const ISSUE_LEVELS: [&str; 3] = ["WARN", "ERROR", "CRITICAL"];

/// An area's lists cut to their limits, and the error that stopped the collection, if any.
fn finish(mut result: Map<String, Value>, stopped: Option<Stop>, cuts: &[(&str, usize)]) -> Result<Value, Unsure> {
    match stopped {
        Some(Stop::Unsure) => return Err(Unsure),
        Some(Stop::Raised(_)) => {
            result.insert("collection_error".into(), json!(COLLECTION_ERROR));
        }
        None => {}
    }
    for (key, n) in cuts {
        if let Some(Value::Array(items)) = result.get_mut(*key) {
            items.truncate(*n);
        }
    }
    Ok(Value::Object(result))
}

fn push(result: &mut Map<String, Value>, key: &str, item: Value) {
    if let Some(Value::Array(items)) = result.get_mut(key) {
        items.push(item);
    }
}

const METADATA: &str = "METADATA_CHANNEL_PIPELINE";

/// `metadata_assets_diagnostics(db, limit=...)`: the Metadata & Assets jobs among the latest 1 to 25 jobs, each with its progress
/// ([`progress_snapshot`]), the errors of the jobs, of their channels and of their failed phases, the publication counts, and the
/// warnings among the recent events of those jobs (the last 100 issues). The whole result is redacted (`_safe`; Python also redacts each
/// event's error and details on their own, which the whole result's redaction covers).
pub fn metadata_assets(host: &mut dyn AreaHost, limit: i64) -> Result<Value, Unsure> {
    let mut result = json!({"job_type": METADATA, "active": [], "recent": [], "issues": [], "publication": {}}).as_object().cloned().expect("an object");
    match collect_metadata(host, limit, &mut result) {
        Ok(()) => {}
        Err(Stop::Unsure) => return Err(Unsure),
        Err(Stop::Raised(_)) => {
            result.insert("collection_error".into(), json!({"type": "error", "message": COLLECTION_ERROR}));
        }
    }
    Ok(safe(&Value::Object(result)))
}

fn collect_metadata(host: &mut dyn AreaHost, limit: i64, result: &mut Map<String, Value>) -> Result<(), Stop> {
    let rows: Vec<Map<String, Value>> = host.jobs(limit.clamp(1, 25))?.into_iter().filter(|j| py_str(&or(&field(j, "job_type"), json!(""))) == METADATA).collect();
    let active_ids: BTreeSet<String> = host.active_jobs(METADATA)?.iter().map(|j| py_str(&field(j, "id"))).collect();
    for job in &rows {
        let jid = py_str(&or(&field(job, "id"), json!("")));
        // `job.get("detail") or "{}"`: whatever is falsy reads as an empty checkpoint either way
        let snapshot = progress_snapshot(&field(job, "detail"), host.now())?;
        if snapshot.fell_back {
            host.note_ignored("metadata_channel_pipeline.progress_snapshot");
        }
        let progress = snapshot.value;
        // the snapshot has no readiness of its own: Python reads one that is never there
        let readiness = match progress.get("readiness") {
            Some(Value::Object(m)) => Value::Object(m.clone()),
            _ => json!({}),
        };
        let error = text_or_blank(job, "error");
        let item = json!({
            "job_id": jid, "status": text_or_blank(job, "status"), "created_at": text_or_blank(job, "created_at"),
            "updated_at": text_or_blank(job, "updated_at"), "completed": int_or_zero(&field(job, "completed"))?,
            "total": int_or_zero(&field(job, "total"))?, "current_operation": text_or_blank(job, "current_operation"),
            "current_item": text_or_blank(job, "current_item"), "error": error, "progress": progress, "readiness": readiness,
        });
        push(result, if active_ids.contains(&jid) { "active" } else { "recent" }, item.clone());
        if truthy(&error) {
            push(result, "issues", json!({"job_id": jid, "source": "job", "level": "ERROR", "message": head(&py_str(&error), 1000)}));
        }
        for channel in item["progress"]["channels"].as_array().into_iter().flatten() {
            let channel_error = &channel["error"];
            if truthy(channel_error) {
                push(
                    result,
                    "issues",
                    json!({"job_id": jid, "source": "channel", "channel_id": channel["channel_id"], "level": "ERROR", "message": head(&py_str(channel_error), 1000)}),
                );
            }
            for phase in channel["phases"].as_array().into_iter().flatten() {
                if phase["state"] == "FAILED" {
                    let message = if truthy(channel_error) { py_str(channel_error) } else { "Phase failed".into() };
                    push(
                        result,
                        "issues",
                        json!({"job_id": jid, "source": "phase", "channel_id": channel["channel_id"], "phase": phase["phase"], "level": "ERROR", "message": head(&message, 1000)}),
                    );
                }
            }
        }
    }
    result.insert("publication".into(), host.media_readiness()?);
    let job_ids: BTreeSet<String> = ["active", "recent"].iter().flat_map(|k| result[*k].as_array().cloned().unwrap_or_default()).map(|x| py_str(&x["job_id"])).collect();
    for event in host.event_tail(300)? {
        let job_id = or(get(&event, "job_id")?, json!(""));
        if !job_ids.contains(&py_str(&job_id)) {
            continue;
        }
        let level = py_str(&or(get(&event, "level")?, json!("")));
        if !level.is_ascii() {
            return Err(Stop::Unsure);
        }
        if ISSUE_LEVELS.contains(&level.to_ascii_uppercase().as_str()) {
            push(
                result,
                "issues",
                json!({
                    "job_id": event["job_id"], "source": "event", "timestamp": event["ts"], "level": event["level"], "event": event["event"],
                    "operation": event["operation"], "message": head(&py_str(&or(&event["message"], json!(""))), 1000),
                    "error": or(&event["error"], json!({})), "details": or(&event["details"], json!({})),
                }),
            );
        }
    }
    if let Some(Value::Array(issues)) = result.get_mut("issues") {
        if issues.len() > 100 {
            issues.drain(..issues.len() - 100);
        }
    }
    Ok(())
}

/// `telegram_transfer_diagnostics(db, limit=...)`: the transfer, upload and Media Manager jobs among the latest, with the jobs they
/// prepared, the verified transfer count, and the warnings among the recent transfer events. The durable job row is what the lifecycle
/// is read from; `transfer_locations` is what a verified pair is read from.
pub fn telegram_transfer(host: &mut dyn AreaHost, limit: i64) -> Result<Value, Unsure> {
    let mut result = json!({"job_type": "TELEGRAM_TRANSFER", "active": [], "recent": [], "verified_transfers": 0, "issues": []})
        .as_object()
        .cloned()
        .unwrap_or_default();
    let cap = limit.clamp(1, 25) as usize;
    let stopped = collect_transfer(host, cap as i64, &mut result).err();
    finish(result, stopped, &[("active", cap), ("recent", cap), ("issues", (limit * 2).clamp(1, 50) as usize)])
}

fn collect_transfer(host: &mut dyn AreaHost, cap: i64, result: &mut Map<String, Value>) -> Result<(), Stop> {
    let rows: Vec<Map<String, Value>> = host.jobs(cap)?.into_iter().filter(|j| TRANSFER_TYPES.contains(&py_str(&text_or_blank(j, "job_type")).as_str())).collect();
    let mut active_ids = BTreeSet::new();
    for t in TRANSFER_TYPES {
        for j in host.active_jobs(t)? {
            active_ids.insert(py_str(&field(&j, "id")));
        }
    }
    for job in &rows {
        let detail = detail_of(job)?;
        let mut child_states = Map::new();
        if let Value::Object(prep) = get(&detail, "preparation_jobs")? {
            for (name, child_id) in prep {
                let child_id = py_str(child_id);
                let child = host.get_job(&child_id)?.filter(|c| !c.is_empty());
                let (status, error) = match &child {
                    Some(c) => (field(c, "status"), field(c, "error")),
                    None => (json!("MISSING"), json!("")),
                };
                child_states.insert(name.clone(), json!({"job_id": child_id, "status": status, "error": error}));
            }
        }
        let job_id = py_str(&text_or_blank(job, "id"));
        let completed = int_or_zero(&field(job, "completed"))?;
        let total = int_or_zero(&field(job, "total"))?;
        let item = json!({
            "job_id": job_id, "job_type": text_or_blank(job, "job_type"), "status": text_or_blank(job, "status"),
            "created_at": text_or_blank(job, "created_at"), "updated_at": text_or_blank(job, "updated_at"),
            "completed": completed, "total": total,
            "current_operation": text_or_blank(job, "current_operation"), "current_item": text_or_blank(job, "current_item"),
            "error": text_or_blank(job, "error"),
            "source": or(get(&detail, "source")?, json!("")), "source_channels": or(get(&detail, "source_channels")?, json!([])),
            "destination_channel": or(get(&detail, "destination_channel")?, json!("")),
            "preparation": or(get(&detail, "preparation")?, json!("")), "preparation_jobs": child_states,
        });
        let error = item["error"].clone();
        push(result, if active_ids.contains(&job_id) { "active" } else { "recent" }, item);
        if truthy(&error) {
            push(result, "issues", json!({"job_id": job_id, "source": "job", "level": "ERROR", "message": head(&py_str(&error), 1000)}));
        }
    }
    let n = host.verified_transfers()?;
    result.insert(
        "verified_transfers".into(),
        json!(match n {
            Some(n) => int_or_zero(&n)?,
            None => 0,
        }),
    );
    for event in host.event_tail(300)? {
        let name = py_str(&or(get(&event, "event")?, json!("")));
        let message = py_str(&or(get(&event, "message")?, json!("")));
        let details = match get(&event, "details")? {
            Value::Object(d) => Value::Object(d.clone()),
            _ => json!({}),
        };
        if name.to_lowercase().contains("transfer") || message.to_lowercase().contains("telegram transfer") {
            let level = py_str(&or(get(&event, "level")?, json!("INFO"))).to_uppercase();
            if ISSUE_LEVELS.contains(&level.as_str()) {
                let job_id = py_str(&or(get(&event, "job_id")?, or(get(&details, "job_id")?, json!(""))));
                push(result, "issues", json!({"job_id": job_id, "source": "structured_event", "level": level, "event": name, "message": head(&message, 1000)}));
            }
        }
    }
    Ok(())
}

const CHILD_TYPES: [&str; 2] = ["METADATA_CHANNEL_PIPELINE", "TELEGRAM_TRANSFER"];

/// `content_automation_diagnostics(db, limit=...)`: the automation jobs among the latest, the pipeline and transfer jobs they
/// started, the item counts by status and by how far they got, and the warnings among the recent automation events.
pub fn content_automation(host: &mut dyn AreaHost, limit: i64) -> Result<Value, Unsure> {
    let mut result = json!({
        "job_type": "CONTENT_AUTOMATION", "active": [], "recent": [], "children": [], "issues": [],
        "counts": {}, "prepared": 0, "published": 0, "cleaned": 0,
    })
    .as_object()
    .cloned()
    .unwrap_or_default();
    let stopped = collect_automation(host, limit, &mut result).err();
    let cap = limit.clamp(1, 25) as usize;
    finish(
        result,
        stopped,
        &[("active", cap), ("recent", cap), ("children", (limit * 4).clamp(1, 100) as usize), ("issues", (limit * 2).clamp(1, 50) as usize)],
    )
}

fn collect_automation(host: &mut dyn AreaHost, limit: i64, result: &mut Map<String, Value>) -> Result<(), Stop> {
    host.ensure_automation_schema()?;
    let all_jobs = host.jobs((limit * 8).clamp(25, 200))?;
    let jobs: Vec<&Map<String, Value>> = all_jobs.iter().filter(|j| py_str(&text_or_blank(j, "job_type")) == "CONTENT_AUTOMATION").collect();
    let active_ids: BTreeSet<String> = host.active_jobs("CONTENT_AUTOMATION")?.iter().map(|j| py_str(&field(j, "id"))).collect();
    let parent_ids: BTreeSet<String> = jobs.iter().map(|j| py_str(&text_or_blank(j, "id"))).collect();
    for child in &all_jobs {
        let child_type = py_str(&text_or_blank(child, "job_type"));
        if !CHILD_TYPES.contains(&child_type.as_str()) {
            continue;
        }
        let detail = detail_of(child)?;
        let parent_id = py_str(&or(get(&detail, "parent_job_id")?, json!("")));
        if !parent_ids.contains(&parent_id) {
            continue;
        }
        push(
            result,
            "children",
            json!({
                "job_id": py_str(&text_or_blank(child, "id")), "parent_job_id": parent_id, "job_type": child_type,
                "status": text_or_blank(child, "status"), "created_at": text_or_blank(child, "created_at"),
                "updated_at": text_or_blank(child, "updated_at"), "current_operation": text_or_blank(child, "current_operation"),
                "error": text_or_blank(child, "error"),
            }),
        );
    }
    for job in jobs {
        let job_id = py_str(&text_or_blank(job, "id"));
        let completed = int_or_zero(&field(job, "completed"))?;
        let total = int_or_zero(&field(job, "total"))?;
        let item = json!({
            "job_id": job_id, "status": text_or_blank(job, "status"),
            "created_at": text_or_blank(job, "created_at"), "updated_at": text_or_blank(job, "updated_at"),
            "completed": completed, "total": total,
            "current_operation": text_or_blank(job, "current_operation"), "current_item": text_or_blank(job, "current_item"),
            "error": text_or_blank(job, "error"),
        });
        let error = item["error"].clone();
        push(result, if active_ids.contains(&job_id) { "active" } else { "recent" }, item);
        if truthy(&error) {
            push(result, "issues", json!({"job_id": job_id, "source": "job", "level": "ERROR", "message": head(&py_str(&error), 1000)}));
        }
    }
    for (status, c) in host.automation_counts()? {
        let c = int_or_zero(&c)?;
        if let Some(Value::Object(counts)) = result.get_mut("counts") {
            counts.insert(py_str(&status), json!(c));
        }
    }
    for which in ["prepared", "published", "cleaned"] {
        let c = int_or_zero(&host.automation_count(which)?)?;
        result.insert(which.into(), json!(c));
    }
    for event in host.event_tail(400)? {
        let name = py_str(&or(get(&event, "event")?, json!("")));
        let message = py_str(&or(get(&event, "message")?, json!("")));
        if casefold(&name).contains("content_automation") || casefold(&message).contains("content automation") {
            let level = py_str(&or(get(&event, "level")?, json!("INFO"))).to_uppercase();
            if ISSUE_LEVELS.contains(&level.as_str()) {
                let job_id = py_str(&or(get(&event, "job_id")?, json!("")));
                push(result, "issues", json!({"job_id": job_id, "source": "structured_event", "level": level, "event": name, "message": head(&message, 1000)}));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(v: Value) -> Result<i64, String> {
        int_or_zero(&v).map_err(|e| match e {
            Stop::Raised(t) => t,
            Stop::Unsure => "unsure".into(),
        })
    }

    #[test]
    fn int_reads_as_python_does() {
        assert_eq!(int(json!(null)), Ok(0));
        assert_eq!(int(json!("")), Ok(0));
        assert_eq!(int(json!(true)), Ok(1));
        assert_eq!(int(json!(2.9)), Ok(2));
        assert_eq!(int(json!(-2.9)), Ok(-2));
        assert_eq!(int(json!(" +1_000 ")), Ok(1000));
        assert_eq!(int(json!("-7")), Ok(-7));
        assert_eq!(int(json!("1__0")), Err("ValueError: invalid literal for int() with base 10: '1__0'".into()));
        assert_eq!(int(json!("5.0")), Err("ValueError: invalid literal for int() with base 10: '5.0'".into()));
        assert_eq!(int(json!("_1")), Err("ValueError: invalid literal for int() with base 10: '_1'".into()));
        assert_eq!(int(json!("+")), Err("ValueError: invalid literal for int() with base 10: '+'".into()));
        assert_eq!(int(json!("٣")), Err("unsure".into()));
        assert_eq!(int(json!([1])), Err("TypeError: int() argument must be a string, a bytes-like object or a real number, not 'list'".into()));
        assert_eq!(int(json!({"a": 1})), Err("TypeError: int() argument must be a string, a bytes-like object or a real number, not 'dict'".into()));
    }
}
