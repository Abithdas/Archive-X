//! One source channel's candidates in a transfer job (`media_manager/mm_vertical_mover.py`: `telegram_transfer_job_main`, from a
//! channel's banner to its first item).
//!
//! A resumed job whose scan of the channel finished restores the saved manifest from Telegram, 100 messages a read. One whose scan
//! was interrupted resumes the scan first. Any other job scans the channel. The candidates are then narrowed to the job's resolution
//! tier and its duration limit, each narrowing recorded in the job state. A channel with nothing left is passed over. The record
//! book is asked how many candidates it already knows, metadata still pending is prefetched, and the channel's saved OSHASHes are
//! read once. Outside the app, the channel is confirmed at the terminal before its items start.

use std::collections::BTreeMap;

use ax_config::pyfmt::{py_truthy, py_type_name};
use ax_core::duration_filter::{describe, within_limit};
use ax_core::resolution_filter::resolution_tier_for_dimensions;
use serde_json::{json, Map, Value};

use crate::mover_scan::{thousands, PyFault};
use crate::router_native::int_value;
use crate::smart_router::{effective_orientation, RouterMsg};
use crate::transfer_setup::{TransferChannel, TransferSetup};

/// What a scan of the channel gave: messages, or the manifest's saved records (the scan found its manifest already complete).
pub enum ScanOutcome {
    Messages(Vec<RouterMsg>),
    Records(Vec<Value>),
}

/// A channel's candidates, ready for its items.
pub struct Candidates {
    pub messages: Vec<RouterMsg>,
    /// `_transfer_saved_oshashes(db, channel)`: message id to OSHASH.
    pub oshashes: BTreeMap<i64, String>,
}

/// What a channel's candidates ask of the app.
pub trait CandidatesHost {
    fn print(&self, line: &str);
    /// `await transfer_control_checkpoint()`
    fn checkpoint(&self) -> Result<(), PyFault>;
    /// `transfer_job_state_save(state)`
    fn state_save(&self, state: &Value) -> Result<(), PyFault>;
    /// `client.get_messages(source, ids=ids)` (a single answer is a list of one).
    fn get_messages(&self, ids: &[i64]) -> Result<Vec<Option<RouterMsg>>, PyFault>;
    /// `transfer_scan_candidates(client, source, source_mode, orientation, state=state, max_minutes=, resolution_filter=)`
    fn scan(&self, state: &mut Value) -> Result<ScanOutcome, PyFault>;
    /// Whether there is a database (`MEDIA_MANAGER_DB`).
    fn has_db(&self) -> bool;
    /// `SELECT 1 FROM media WHERE source_channel=? AND source_message_id=? LIMIT 1`
    fn is_recorded(&self, source: &str, message_id: i64) -> Result<bool, PyFault>;
    /// `transfer_prefetch_metadata(client, source, pending, state, db=db)`
    fn prefetch(&self, pending: &[RouterMsg], state: &mut Value) -> Result<(), PyFault>;
    /// `_transfer_saved_oshashes(db, channel)`
    fn saved_oshashes(&self, source: &str) -> Result<BTreeMap<i64, String>, PyFault>;
    /// `ask_yes_no(prompt, default=False)`
    fn ask_yes_no(&self, prompt: &str, default: bool) -> bool;
}

fn err(class: &str, text: impl Into<String>) -> PyFault {
    PyFault { class: class.into(), text: text.into(), seconds: 0 }
}

fn no_get(v: &Value) -> PyFault {
    err("AttributeError", format!("'{}' object has no attribute 'get'", py_type_name(v)))
}

/// `(value or {}).get(key)` on what must be a dict when truthy.
fn get_or_empty<'v>(v: Option<&'v Value>, key: &str) -> Result<Option<&'v Value>, PyFault> {
    match v.filter(|v| py_truthy(v)) {
        None => Ok(None),
        Some(Value::Object(o)) => Ok(o.get(key)),
        Some(other) => Err(no_get(other)),
    }
}

/// `state.setdefault(key, {})`, which must be a dict.
fn table<'s>(state: &'s mut Value, key: &str) -> Result<&'s mut Map<String, Value>, PyFault> {
    match state.as_object_mut().unwrap().entry(key).or_insert_with(|| json!({})) {
        Value::Object(m) => Ok(m),
        Value::Array(_) => Err(err("TypeError", "list indices must be integers or slices, not str")),
        other => Err(err("TypeError", format!("'{}' object does not support item assignment", py_type_name(other)))),
    }
}

/// Python's `float(value or 0)`, `0` for what is not a number; `duration_filter.known` is this being above 0.
fn known_seconds(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::String(s)) => s.trim().replace('_', "").parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// `duration_filter.message_duration_seconds(message)`: the file's duration, else the media document's first known one, else 0.
pub fn message_duration_seconds(m: &RouterMsg) -> f64 {
    std::iter::once(m.file_duration.as_ref())
        .chain(m.dims.media_document.iter().map(|a| a.duration.as_ref()))
        .map(known_seconds)
        .find(|s| *s > 0.0)
        .unwrap_or(0.0)
}

/// `restore_manifest(records)`: the saved records' messages read back from Telegram, in the manifest's order; a message Telegram no
/// longer has is left out.
fn restore<H: CandidatesHost>(host: &H, records: &[Value]) -> Result<Vec<RouterMsg>, PyFault> {
    let mut ids = vec![];
    for record in records {
        let Value::Object(r) = record else { return Err(no_get(record)) };
        if let Some(id) = r.get("message_id").filter(|v| py_truthy(v)) {
            ids.push(int_value(id).map_err(|(class, text)| err(&class, text))?);
        }
    }
    let mut restored = vec![];
    for (pos, chunk) in ids.chunks(100).enumerate() {
        host.checkpoint()?;
        let upto = (pos * 100 + 100).min(ids.len());
        host.print(&format!("Restoring source messages from Telegram: {} of {}", thousands(upto as i64), thousands(ids.len() as i64)));
        let mut by_id: BTreeMap<i64, RouterMsg> = BTreeMap::new();
        for m in host.get_messages(chunk)?.into_iter().flatten() {
            by_id.insert(m.msg.id, m);
        }
        restored.extend(chunk.iter().filter_map(|id| by_id.get(id).cloned()));
    }
    host.print(&format!("Restored {}/{} source messages from the saved manifest.", thousands(restored.len() as i64), thousands(ids.len() as i64)));
    Ok(restored)
}

/// The records the job state keeps for a channel (`(state.get(field) or {}).get(key) or []`).
fn saved_records(state: &Value, field: &str, key: &str) -> Result<Vec<Value>, PyFault> {
    match get_or_empty(state.get(field), key)?.filter(|v| py_truthy(v)) {
        None => Ok(vec![]),
        Some(Value::Array(a)) => Ok(a.clone()),
        Some(Value::Object(o)) => Ok(o.keys().map(|k| json!(k)).collect()),
        Some(Value::String(s)) => Ok(s.chars().map(|c| json!(c.to_string())).collect()),
        Some(other) => Err(err("TypeError", format!("'{}' object is not iterable", py_type_name(other)))),
    }
}

/// The channel's candidates, or `None` when it has none or the terminal passed it over.
pub fn source_candidates<H: CandidatesHost>(host: &H, setup: &TransferSetup, state: &mut Value, index: usize, source: &TransferChannel) -> Result<Option<Candidates>, PyFault> {
    host.checkpoint()?;
    let banner = "#".repeat(96);
    host.print(&format!("\n{banner}"));
    host.print(&format!(" SOURCE CHANNEL {index}/{}", setup.sources.len()));
    host.print(&format!(" {}", source.title));
    host.print(&banner);
    let key = source.marked.as_str();
    let manifest = saved_records(state, "scan_manifest", key)?;
    let progress = match get_or_empty(state.get("scan_progress"), key)? {
        None => json!({}),
        Some(p) => p.clone(),
    };
    let Value::Object(progress) = progress else { return Err(no_get(&progress)) };
    let complete = progress.get("complete").is_some_and(py_truthy);

    let mut candidates = if setup.can_resume && !manifest.is_empty() && complete {
        host.print(&format!("Restoring saved scan manifest: {} item(s). No full source scan required.", thousands(manifest.len() as i64)));
        restore(host, &manifest)?
    } else if setup.can_resume && !manifest.is_empty() {
        let last = match progress.get("last_id") {
            None => "0".to_string(),
            Some(Value::Number(n)) if n.is_i64() => thousands(n.as_i64().unwrap()),
            Some(other) => return Err(err("ValueError", format!("Cannot specify ',' with '{}'.", if other.is_string() { "s" } else { "r" }))),
        };
        host.print(&format!("Resuming an interrupted source scan from message {last}; {} candidates are already saved.", thousands(manifest.len() as i64)));
        host.scan(state)?;
        let records = saved_records(state, "scan_manifest", key)?;
        restore(host, &records)?
    } else {
        match host.scan(state)? {
            ScanOutcome::Messages(m) => m,
            ScanOutcome::Records(r) if r.is_empty() => vec![],
            ScanOutcome::Records(r) => restore(host, &r)?,
        }
    };

    if setup.resolution_filter != "ANY" {
        let checked = candidates.len();
        let mut unknown = 0;
        candidates.retain(|m| {
            let (_, width, height, _) = effective_orientation(m);
            let tier = resolution_tier_for_dimensions(width.unwrap_or(0), height.unwrap_or(0));
            if tier.is_none() {
                unknown += 1;
            }
            tier == Some(setup.resolution_filter.as_str())
        });
        let summary = json!({
            "selection": setup.resolution_filter, "checked": checked, "selected": candidates.len(),
            "excluded": checked - candidates.len(), "unknown_dimensions": unknown,
        });
        table(state, "resolution_filter_summary")?.insert(key.into(), summary);
        host.state_save(state)?;
        host.print(&format!(
            "[RESOLUTION FILTER] {}: kept {}/{} source videos; {} had unknown dimensions.",
            setup.resolution_filter,
            thousands(candidates.len() as i64),
            thousands(checked as i64),
            thousands(unknown)
        ));
    }
    if let Some(max) = setup.max_minutes {
        let checked = candidates.len();
        let mut unknown = 0;
        candidates.retain(|m| {
            let seconds = message_duration_seconds(m);
            let keep = within_limit(Some(seconds), Some(max));
            if !keep && seconds <= 0.0 {
                unknown += 1;
            }
            keep
        });
        let summary = json!({
            "selection": describe(Some(max)), "checked": checked, "selected": candidates.len(),
            "excluded": checked - candidates.len(), "unknown_duration": unknown,
        });
        table(state, "duration_filter_summary")?.insert(key.into(), summary);
        host.state_save(state)?;
        host.print(&format!(
            "[DURATION FILTER] {}: kept {}/{} source videos; {} had no duration and were left out.",
            describe(Some(max)),
            thousands(candidates.len() as i64),
            thousands(checked as i64),
            thousands(unknown)
        ));
    }
    if candidates.is_empty() {
        host.print("No matching items in this source channel. Moving to the next source channel.");
        return Ok(None);
    }
    // The scan writes the manifest as it goes and marks it complete; this save never replaces a partial manifest with a tail.
    host.state_save(state)?;

    let config = state.get("config").cloned().unwrap_or(json!({}));
    let Value::Object(config) = &config else { return Err(no_get(&config)) };
    if get_or_empty(config.get("duplicate_check"), "database")?.is_none_or(py_truthy) {
        let mut known = 0i64;
        if host.has_db() {
            for m in &candidates {
                if host.is_recorded(key, m.msg.id)? {
                    known += 1;
                }
            }
        }
        // `known` counts candidates, so the rest is never negative (Python's `max(0, ...)`).
        let n = candidates.len() as i64;
        table(state, "database_inventory")?.insert(key.into(), json!({"scanned": n, "already_recorded": known, "new_or_unrecorded": n - known}));
        host.state_save(state)?;
        host.print(&format!("[DATABASE CHECK] {}/{} source items already recorded; {} new/unrecorded", thousands(known), thousands(n), thousands(n - known)));
    }

    let metadata = table(state, "metadata_prefetch")?;
    let mut pending = vec![];
    for m in &candidates {
        let status = get_or_empty(metadata.get(&format!("{key}:{}", m.msg.id)), "status")?;
        if status != Some(&json!("READY")) {
            pending.push(m.clone());
        }
    }
    if pending.is_empty() {
        host.print(&format!("Metadata: all {} items are already ready; skipping provider/thumbnail prefetch.", thousands(candidates.len() as i64)));
    } else {
        host.print(&format!("Metadata: {} ready, {} still pending.", thousands((candidates.len() - pending.len()) as i64), thousands(pending.len() as i64)));
        host.prefetch(&pending, state)?;
    }
    let oshashes = host.saved_oshashes(key)?;

    let rule = "=".repeat(90);
    host.print(&format!("\n{rule}"));
    host.print(" CHANNEL QUEUE SUMMARY");
    host.print(&rule);
    host.print(&format!("Source channel      : {}", source.title));
    host.print(&format!("Queued items        : {}", thousands(candidates.len() as i64)));
    host.print("Processing policy   : one item at a time; next item starts only after the current item finishes");
    if !setup.app_managed && !host.ask_yes_no(&format!("Start processing {}?", source.title), false) {
        host.print("Skipped this source channel. The next source channel will not be scanned until you choose it.");
        return Ok(None);
    }
    Ok(Some(Candidates { messages: candidates, oshashes }))
}
