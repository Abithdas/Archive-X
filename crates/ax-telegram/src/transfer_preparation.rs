//! A transfer job's preparation (`media_manager/mm_vertical_mover.py`: `telegram_transfer_job_main`, between its setup and its
//! channels).
//!
//! The record book's inventory of every channel runs first, as a child job. A unified workflow may then clean the sources of broken
//! media into a trash channel and count each source's own duplicates. The destination's duplicate index is built unless that check is
//! off. Scanning the sources for metadata and snapshots before anything moves is opt-in; a preparation that fails then no longer
//! stops the move.

use ax_config::pyfmt::{py_int_str, py_repr_str, py_truthy, py_type_name};
use serde_json::{json, Value};

use crate::mover_scan::{thousands, PyFault};
use crate::router_delivery::py_str;
use crate::transfer_dedupe::DupIndex;
use crate::transfer_setup::{TransferChannel, TransferSetup};

/// What the preparation asks of the app.
pub trait PreparationHost {
    fn print(&self, line: &str);
    /// `transfer_job_state_save(state)`
    fn state_save(&self, state: &Value) -> Result<(), PyFault>;
    /// `_run_metadata_child_job(db, manager, manager_loop, parent_job_id=job_id, channel_ids=, stages=, label=, existing_job_id=)`
    fn run_child(&self, channel_ids: &[String], stages: &[&str], label: &str, existing: &Value) -> Result<Option<String>, PyFault>;
    /// `resolve_saved_entity(client, id)`
    fn resolve_saved_entity(&self, id: i64) -> Result<TransferChannel, PyFault>;
    /// `channel_cleanup_job_main(client_override=client, source_overrides=sources, trash_override=trash, auto_confirm=True,
    /// disconnect_client=False)`
    fn run_cleanup(&self, sources: &[TransferChannel], trash: &TransferChannel) -> Result<(), PyFault>;
    /// `duplicate_scan(client, source)`: the audit (`stats`, `actions`).
    fn duplicate_scan(&self, source: &TransferChannel) -> Result<Value, PyFault>;
    /// `build_transfer_destination_duplicate_index(client, destination)`
    fn destination_duplicate_index(&self) -> Result<DupIndex, PyFault>;
    /// `MEDIA_MANAGER_DB.log(text, level, event=event, job_id=job_id)`
    fn log(&self, text: &str, level: &str, event: &str);
}

fn err(class: &str, text: impl Into<String>) -> PyFault {
    PyFault { class: class.into(), text: text.into(), seconds: 0 }
}

/// `state["config"].get(key)` when the configuration is an object, else `default`.
fn config_value(state: &Value, key: &str, default: Value) -> Option<Value> {
    match state.get("config") {
        Some(Value::Object(c)) => c.get(key).cloned(),
        _ => Some(default),
    }
}

/// `state.setdefault(key, {})` as an object; anything else fails as Python's `table[str_key] = value` does.
fn table<'s>(state: &'s mut Value, key: &str) -> Result<&'s mut serde_json::Map<String, Value>, PyFault> {
    match state.as_object_mut().unwrap().entry(key).or_insert_with(|| json!({})) {
        Value::Object(m) => Ok(m),
        Value::Array(_) => Err(err("TypeError", "list indices must be integers or slices, not str")),
        other => Err(err("TypeError", format!("'{}' object does not support item assignment", py_type_name(other)))),
    }
}

/// The job's preparation; returns the destination's duplicate index (empty when that check is off).
pub fn prepare_transfer<H: PreparationHost>(host: &H, setup: &TransferSetup, state: &mut Value) -> Result<DupIndex, PyFault> {
    let preparation: Vec<String> = setup.sources.iter().map(|s| s.marked.clone()).collect();
    let inventory: Vec<String> = setup.identity.iter().map(|s| s.marked.clone()).collect();
    let existing = table(state, "preparation_jobs")?.get("inventory").cloned().unwrap_or(Value::Null);
    let inventory_job = host.run_child(&inventory, &["inventory"], "Inventory", &existing)?;
    table(state, "preparation_jobs")?.insert("inventory".into(), json!(inventory_job));
    host.state_save(state)?;

    if let Some(Value::Object(cleanup)) = config_value(state, "cleanup", json!({})) {
        if cleanup.get("enabled").is_some_and(py_truthy) {
            let text = cleanup.get("trash_channel").filter(|v| py_truthy(v)).map(py_str).unwrap_or_else(|| "0".into());
            let trash_id = py_int_str(&text).map_err(|_| err("ValueError", format!("invalid literal for int() with base 10: {}", py_repr_str(&text))))?;
            if trash_id == 0 {
                return Err(err("RuntimeError", "Cleanup is enabled but no trash channel was configured"));
            }
            let trash = host.resolve_saved_entity(trash_id)?;
            host.print("\n[UNIFIED CLEANUP] Inspecting broken/orphaned media before transfer...");
            host.run_cleanup(&setup.sources, &trash)?;
            host.print("[UNIFIED CLEANUP] Cleanup phase complete; transfer inventory follows.");
        }
    }

    // A configuration without `duplicate_check` (one asked at the terminal) fails here as Python's `None.get` does.
    let duplicate_check = config_value(state, "duplicate_check", json!({})).unwrap_or(Value::Null);
    let Value::Object(duplicate_check) = duplicate_check else {
        return Err(err("AttributeError", format!("'{}' object has no attribute 'get'", py_type_name(&duplicate_check))));
    };
    if duplicate_check.get("source").is_some_and(py_truthy) {
        state.as_object_mut().unwrap().entry("duplicate_analysis").or_insert_with(|| json!({}));
        for source in &setup.sources {
            let outcome = host.duplicate_scan(source).and_then(|audit| {
                let Value::Object(audit) = audit else {
                    return Err(err("AttributeError", format!("'{}' object has no attribute 'get'", py_type_name(&audit))));
                };
                let actions = match audit.get("actions").filter(|a| py_truthy(a)) {
                    None => 0,
                    Some(Value::Array(a)) => a.len(),
                    Some(Value::Object(o)) => o.len(),
                    Some(Value::String(s)) => s.chars().count(),
                    Some(other) => return Err(err("TypeError", format!("object of type '{}' has no len()", py_type_name(other)))),
                };
                let stats = audit.get("stats").filter(|s| py_truthy(s)).cloned().unwrap_or_else(|| json!({"actions": actions}));
                Ok((stats, actions))
            });
            let analysis = table(state, "duplicate_analysis")?;
            match outcome {
                Ok((stats, actions)) => {
                    analysis.insert(source.marked.clone(), stats);
                    host.print(&format!("[DUPLICATE CHECK] {}: {} duplicate candidate action(s)", source.title, thousands(actions as i64)));
                }
                Err(e) => {
                    analysis.insert(source.marked.clone(), json!({"error": format!("{}: {}", e.class, e.text)}));
                    host.print(&format!("[DUPLICATE CHECK] {} failed: {}: {}", source.title, e.class, e.text));
                }
            }
        }
        host.state_save(state)?;
    }
    let index = if duplicate_check.get("destination").is_none_or(py_truthy) { host.destination_duplicate_index()? } else { DupIndex::default() };

    let prepare = match state.get("config").filter(|c| py_truthy(c)) {
        None => false,
        Some(Value::Object(c)) => c.get("prepare_metadata").is_some_and(py_truthy),
        Some(other) => return Err(err("AttributeError", format!("'{}' object has no attribute 'get'", py_type_name(other)))),
    };
    if prepare {
        let mut stages = vec!["metadata", "performers", "channel_data"];
        if setup.cover_policy != "EXISTING" {
            stages.push("snapshots");
        }
        let existing = table(state, "preparation_jobs")?.get("metadata_assets").cloned().unwrap_or(Value::Null);
        match host.run_child(&preparation, &stages, "Metadata & Assets", &existing) {
            Ok(job) => {
                table(state, "preparation_jobs")?.insert("metadata_assets".into(), json!(job));
            }
            // Only a `RuntimeError` is caught; anything else, a stop included, ends the job.
            Err(e) if e.class == "RuntimeError" => {
                host.log(
                    &format!("Telegram Transfer Manager: preparing metadata and snapshots stopped ({}); moving with what is prepared", e.text),
                    "WARN",
                    "telegram_transfer.preparation_skipped",
                );
                host.print(&format!("[PREPARATION] Stopped: {}. Moving with what is already prepared.", e.text));
            }
            Err(e) => return Err(e),
        }
    } else {
        host.print("[PREPARATION] Metadata and snapshots are not prepared first: the channel is moved as it is scanned (turn on \"Prepare metadata and snapshots first\" to scan it again).");
    }
    host.state_save(state)?;
    Ok(index)
}
