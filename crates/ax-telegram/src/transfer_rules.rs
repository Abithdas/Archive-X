//! The vertical mover's and transfer job's state files and small rules (`media_manager/mm_vertical_mover.py`:
//! `vertical_mobile_load_state`, `media_mode_key`, `_keeps_source`, `transfer_job_state_load`, `channel_cleanup_state_load`,
//! `_transfer_document_id`, `_transfer_duplicate_keys`, `_preparation_only_incomplete`, `_preparation_gap_note`,
//! `transfer_requires_cli_confirmation`, `group_should_finish`, `_delivery_batch_size`).

use ax_config::pyfmt::{py_strip, py_truthy, py_type_name};
use serde_json::{json, Map, Value};

use crate::router_delivery::py_str;
use crate::router_native::int_value;
use crate::split::py_int;
use crate::thumbnail_capture::PyError;

/// Videos whose verification and source deletion are done together.
pub const DELIVERY_BATCH_DEFAULT: i64 = 20;
/// Two messages per video, and Telegram answers at most 100 ids per call.
pub const DELIVERY_BATCH_MAX: i64 = 40;
/// Seconds a posted video may wait for its group before the group is finished anyway.
pub const DELIVERY_BATCH_MAX_WAIT: f64 = 60.0;

fn no_setdefault(v: &Value) -> PyError {
    ("AttributeError".into(), format!("'{}' object has no attribute 'setdefault'", py_type_name(v)))
}

fn set_defaults(state: &mut Map<String, Value>, defaults: &[(&str, Value)]) {
    for (k, v) in defaults {
        state.entry(k.to_string()).or_insert_with(|| v.clone());
    }
}

/// `vertical_mobile_load_state()` over what the state file holds (`None` when there is none). Unlike the transfer job's, a file that
/// is not an object fails, as Python's `setdefault` does.
pub fn vertical_mobile_load_state(saved: Option<Value>) -> Result<Value, PyError> {
    let mut state = match saved {
        None => Map::new(),
        Some(Value::Object(m)) => m,
        Some(other) => return Err(no_setdefault(&other)),
    };
    set_defaults(
        &mut state,
        &[
            ("version", json!(3)),
            ("source_channel_id", Value::Null),
            ("destination_channel_id", Value::Null),
            ("source_title", json!("")),
            ("destination_title", json!("")),
            ("items", json!({})),
        ],
    );
    Ok(Value::Object(state))
}

/// `transfer_job_state_load(job_id, resume=)`: the saved job, or a fresh one (version 2, as Python writes it) when the file belongs to
/// another job and this run is not a resume. A file that is not an object counts as none.
pub fn transfer_job_state_load(saved: Option<Value>, job_id: &Value, resume: bool) -> Value {
    let mut state = match saved {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    };
    set_defaults(&mut state, &[("version", json!(1)), ("config", json!({})), ("items", json!({}))]);
    let saved_job_id = match state.get("config") {
        Some(Value::Object(cfg)) => cfg.get("job_id").filter(|v| py_truthy(v)).map(py_str).unwrap_or_default(),
        _ => String::new(),
    };
    let current = if py_truthy(job_id) { py_str(job_id) } else { String::new() };
    if !current.is_empty() && !saved_job_id.is_empty() && saved_job_id != current && !resume {
        return json!({"version": 2, "config": {}, "items": {}});
    }
    Value::Object(state)
}

/// `channel_cleanup_state_load()`; a file that is not an object counts as none.
pub fn channel_cleanup_state_load(saved: Option<Value>) -> Value {
    let mut state = match saved {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    };
    set_defaults(&mut state, &[("version", json!(1)), ("source_channel_id", Value::Null), ("source_title", json!("")), ("items", json!({}))]);
    Value::Object(state)
}

/// `media_mode_key(source, destination, message_id, source_mode, destination_mode)`, from the two peers' canonical ids.
pub fn media_mode_key(source: &str, destination: &str, message_id: &Value, source_mode: &str, destination_mode: &str) -> Result<String, PyError> {
    Ok(format!("{source}:{destination}:{}:{source_mode}:{destination_mode}", int_value(message_id)?))
}

/// `_keeps_source(state)`: the job was told to copy (its `delete_source` is `false`), so the source messages stay.
pub fn keeps_source(state: &Value) -> bool {
    matches!(state.get("config"), Some(Value::Object(cfg)) if cfg.get("delete_source") == Some(&Value::Bool(false)))
}

/// `_transfer_document_id(message)`: the id of the message's document (else its media's), as text; none for a missing, empty or zero
/// id (`False` and `0.0` are zero, as Python compares them).
pub fn transfer_document_id(document: Option<&Value>, media_document: Option<&Value>) -> String {
    let doc = document.filter(|d| !d.is_null()).or(media_document.filter(|d| !d.is_null()));
    let Some(value) = doc.and_then(|d| d.get("id")) else { return String::new() };
    let zero = match value {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => s.is_empty() || s == "0",
        _ => false,
    };
    if zero {
        String::new()
    } else {
        py_str(value)
    }
}

/// `_transfer_duplicate_keys(message, oshash)`: the file's OpenSubtitles hash when it is one (16 hex digits), then the document's id,
/// then the metadata signature.
pub fn transfer_duplicate_keys(signature: Value, document_id: &str, oshash: &Value) -> Vec<(&'static str, Value)> {
    let mut keys = vec![("signature", signature)];
    if !document_id.is_empty() {
        keys.insert(0, ("document_id", json!(document_id)));
    }
    let text = if py_truthy(oshash) { py_str(oshash) } else { String::new() };
    let fingerprint = py_strip(&text).to_lowercase();
    if fingerprint.chars().count() == 16 && fingerprint.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()) {
        keys.insert(0, ("oshash", json!(fingerprint)));
    }
    keys
}

/// `json.loads((row or {}).get("detail") or "{}")`: `None` where Python's `try` would fail.
fn row_detail(row: &Value) -> Option<Value> {
    let detail = match row {
        v if !py_truthy(v) => None,
        Value::Object(m) => m.get("detail").filter(|d| py_truthy(d)),
        _ => return None,
    };
    match detail {
        None => Some(json!({})),
        Some(Value::String(s)) => serde_json::from_str(s).ok(),
        Some(_) => None,
    }
}

/// `_preparation_only_incomplete(row)`: a Metadata & Assets child finished every phase but some videos are not ready. Every channel in
/// its queue completed or is incomplete, and none has a failed phase. A detail that is JSON but not an object fails as Python's `.get`
/// does.
pub fn preparation_only_incomplete(row: &Value) -> Result<bool, PyError> {
    let Some(detail) = row_detail(row) else { return Ok(false) };
    let Value::Object(detail) = detail else {
        return Err(("AttributeError".into(), format!("'{}' object has no attribute 'get'", py_type_name(&detail))));
    };
    let queue = match detail.get("channel_queue") {
        Some(Value::Array(q)) => q.clone(),
        _ => vec![],
    };
    if queue.is_empty() {
        return Ok(false);
    }
    let upper = |v: Option<&Value>| v.filter(|v| py_truthy(v)).map(py_str).unwrap_or_default().to_uppercase();
    for entry in &queue {
        let Value::Object(entry) = entry else { return Ok(false) };
        if !matches!(upper(entry.get("state")).as_str(), "COMPLETED" | "INCOMPLETE") {
            return Ok(false);
        }
        if let Some(Value::Object(phases)) = entry.get("phases") {
            if phases.values().any(|v| upper(Some(v)) == "FAILED") {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// `_preparation_gap_note(row)`
pub fn preparation_gap_note(row: &Value) -> String {
    const FALLBACK: &str = "some videos not fully prepared";
    let Some(Value::Object(detail)) = row_detail(row) else { return FALLBACK.into() };
    let count = match detail.get("overall_not_in_library").filter(|v| py_truthy(v)) {
        None => 0,
        Some(v) => match int_value(v) {
            Ok(n) => n,
            Err(_) => return FALLBACK.into(),
        },
    };
    format!("{count} video(s) not fully prepared")
}

/// `transfer_requires_cli_confirmation(preconfigured=, can_resume=, auto_confirm=)`: only a standalone interactive run asks to proceed.
pub fn transfer_requires_cli_confirmation(preconfigured: bool, can_resume: bool, auto_confirm: bool) -> bool {
    !(can_resume || (preconfigured && auto_confirm))
}

/// `group_should_finish(pending, size, paused=, now=)`, from the times the waiting videos were posted (oldest first): the group is full,
/// a pause was asked for, or the oldest has waited longer than [`DELIVERY_BATCH_MAX_WAIT`].
pub fn group_should_finish(posted_at: &[f64], size: i64, paused: bool, now: f64) -> bool {
    let Some(oldest) = posted_at.first() else { return false };
    if posted_at.len() as i64 >= size.max(1) || paused {
        return true;
    }
    now - oldest > DELIVERY_BATCH_MAX_WAIT
}

/// `_delivery_batch_size(job_detail)`: the job's `delivery_batch_size` (anything `int` cannot read is the default), between 1 and
/// [`DELIVERY_BATCH_MAX`].
pub fn delivery_batch_size(job_detail: &Value) -> i64 {
    let size = match job_detail.get("delivery_batch_size").filter(|_| job_detail.is_object()) {
        None | Some(Value::Null) => DELIVERY_BATCH_DEFAULT,
        Some(v) => py_int(v).unwrap_or(DELIVERY_BATCH_DEFAULT),
    };
    size.clamp(1, DELIVERY_BATCH_MAX)
}
