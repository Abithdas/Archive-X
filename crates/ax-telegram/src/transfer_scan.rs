//! The transfer job's candidate scan (`media_manager/mm_vertical_mover.py`: `transfer_scan_candidates`).
//!
//! When Archive X's inventory of the source completed, its known message ids are read from Telegram 100 at a time and nothing else is
//! scanned (the catalogue prefilter first leaves out what the filters would drop). Otherwise the whole channel is read oldest first in
//! windows of 200, and the manifest of selected videos is saved after each window, so a resume continues from the last message saved.

use ax_config::pyfmt::{py_truthy, py_type_name};
use ax_db::rusqlite::types::ValueRef;
use ax_db::rusqlite::Connection;
use serde_json::{json, Map, Value};

use crate::media_manager::human_size;
use crate::mover_scan::{is_document_video_message, is_transient_connection_error, thousands, PyFault, SCAN_BATCH_SIZE};
use crate::router_delivery::py_str;
use crate::router_native::int_value;
use crate::send_retry::flood_wait_seconds;
use crate::smart_router::{effective_orientation, RouterMsg};
use crate::thumbnail_capture::PyError;
use crate::transfer_prefetch::prefilter_known_ids;

/// Ids read from Telegram per call when the inventory is reused.
pub const INVENTORY_BATCH: usize = 100;

/// What the scan asks of the app.
pub trait TransferScanHost {
    /// `print(line, end=end)`
    fn print(&self, line: &str, end: &str);
    /// `time.monotonic()`
    fn monotonic(&self) -> f64;
    /// `transfer_control_checkpoint()`
    fn checkpoint(&self);
    /// `client.is_connected()`
    fn is_connected(&self) -> bool;
    /// `connect_with_retry(client, label=label)`
    fn connect_with_retry(&self, label: &str) -> Result<(), PyFault>;
    /// `client.iter_messages(source, reverse=True, min_id=, limit=)`: what it gave, then the error that stopped it.
    fn iter_messages(&self, min_id: i64, limit: i64) -> (Vec<Option<RouterMsg>>, Option<PyFault>);
    /// `client.get_messages(source, ids=ids)`
    fn get_messages(&self, ids: &[i64]) -> Result<Vec<Option<RouterMsg>>, PyFault>;
    /// `client.disconnect()`
    fn disconnect(&self) -> Result<(), PyFault>;
    /// `asyncio.sleep(seconds)`
    fn sleep(&self, seconds: f64);
    /// `_transfer_timing.TIMER.flood(seconds)`
    fn flood(&self, seconds: i64);
    /// `transfer_job_state_save(state)`
    fn save_state(&self, state: &Value) -> Result<(), PyFault>;
    /// `MEDIA_MANAGER_DB.log(line, "WARN")`
    fn db_log(&self, line: &str);
}

/// The scan's filters (`transfer_scan_candidates`' arguments).
#[derive(Clone, Debug)]
pub struct ScanChoice<'a> {
    /// The source's canonical id.
    pub source_key: &'a str,
    pub source_mode: &'a str,
    /// `VERTICAL`, `HORIZONTAL` or `BOTH` (compared as given).
    pub orientation: &'a str,
    pub max_minutes: Option<f64>,
    pub resolution_filter: Option<&'a str>,
}

/// What the scan gives: the selected messages, or, when the state says the scan already completed, its saved manifest.
#[derive(Clone, Debug, PartialEq)]
pub enum Scanned {
    Messages(Vec<RouterMsg>),
    SavedManifest(Vec<Value>),
}

fn no_attr(v: &Value, attr: &str) -> PyFault {
    PyFault { class: "AttributeError".into(), text: format!("'{}' object has no attribute '{attr}'", py_type_name(v)), seconds: 0 }
}

/// `state.setdefault(section, {})` of a state object, failing as Python's `.get` does on one that is not an object.
fn section<'a>(state: &'a mut Map<String, Value>, name: &str) -> Result<&'a mut Map<String, Value>, PyFault> {
    let v = state.entry(name.to_string()).or_insert_with(|| json!({}));
    let shown = v.clone();
    v.as_object_mut().ok_or_else(|| no_attr(&shown, "get"))
}

/// The manifest entry of a selected video.
fn manifest_entry(m: &RouterMsg, width: Option<i64>, height: Option<i64>) -> Value {
    json!({
        "message_id": m.msg.id,
        "filename": m.msg.safe_video_name(),
        "size": m.size,
        "size_human": human_size(m.size as f64),
        "width": width.unwrap_or(0),
        "height": height.unwrap_or(0),
    })
}

fn is_source_video(m: &RouterMsg, source_mode: &str) -> bool {
    if source_mode == "VIDEO" {
        m.msg.video
    } else {
        is_document_video_message(m) && !m.msg.video
    }
}

/// `VERTICAL`/`HORIZONTAL` as asked, or anything (unknown included) for `BOTH`.
fn allowed(actual: &str, orientation: &str) -> bool {
    orientation == "BOTH" || actual == orientation
}

fn cell(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(t) | ValueRef::Blob(t) => json!(String::from_utf8_lossy(t)),
    }
}

/// The completed inventory, when there is one: its known ids after the prefilter, how many the prefilter left out, and its high-water
/// mark. A failed read is logged and counts as no inventory.
fn completed_inventory<H: TransferScanHost>(host: &H, db: Option<&Connection>, choice: &ScanChoice<'_>) -> Option<(Vec<i64>, usize, i64)> {
    let conn = db?;
    let key = choice.source_key;
    let run = || -> Result<Option<(Vec<i64>, usize, i64)>, PyError> {
        let sql_err = |e: ax_db::rusqlite::Error| -> PyError {
            let text = match &e {
                ax_db::rusqlite::Error::SqliteFailure(_, Some(m)) => m.clone(),
                other => other.to_string(),
            };
            ("OperationalError".into(), text)
        };
        let mut stmt = conn
            .prepare("SELECT high_water_mark,last_scan_status,last_scan_at FROM telegram_channel_registry_state WHERE channel_id=? LIMIT 1")
            .map_err(sql_err)?;
        let mut rows = stmt.query([key]).map_err(sql_err)?;
        let Some(row) = rows.next().map_err(sql_err)? else { return Ok(None) };
        let (high, status) = (cell(row.get_ref(0).map_err(sql_err)?), cell(row.get_ref(1).map_err(sql_err)?));
        if !(py_truthy(&status) && py_str(&status).to_uppercase() == "COMPLETE") {
            return Ok(None);
        }
        let mut stmt = conn
            .prepare(
                "SELECT CAST(source_message_id AS INTEGER) AS message_id FROM media \
                 WHERE source_channel=? AND COALESCE(status,'')<>'SOURCE_DELETED' \
                 UNION SELECT CAST(message_id AS INTEGER) AS message_id FROM telegram_document_locations \
                 WHERE channel_id=? AND location_state='PRESENT' ORDER BY message_id",
            )
            .map_err(sql_err)?;
        let mut rows = stmt.query([key, key]).map_err(sql_err)?;
        let mut ids = std::collections::BTreeSet::new();
        while let Some(row) = rows.next().map_err(sql_err)? {
            let v = cell(row.get_ref(0).map_err(sql_err)?);
            let n = if py_truthy(&v) { int_value(&v)? } else { 0 };
            if n > 0 {
                ids.insert(n);
            }
        }
        let ids: Vec<i64> = ids.into_iter().collect();
        let (ids, prefiltered) = prefilter_known_ids(conn, key, &ids, choice.max_minutes, choice.resolution_filter, Some(choice.orientation))?;
        let high = if py_truthy(&high) { int_value(&high)? } else { 0 };
        Ok(Some((ids, prefiltered, high)))
    };
    match run() {
        Ok(found) => found,
        Err((class, text)) => {
            host.db_log(&format!("Transfer completed-inventory lookup failed channel={key}: {class}: {text}"));
            None
        }
    }
}

/// `transfer_scan_candidates(client, source, source_mode, orientation, state, max_minutes, resolution_filter)`. `state` is the job
/// state; one that is not an object is neither read nor saved, as in Python.
pub fn transfer_scan_candidates<H: TransferScanHost>(host: &H, db: Option<&Connection>, choice: &ScanChoice<'_>, state: &mut Value) -> Result<Scanned, PyFault> {
    let p = |line: &str| host.print(line, "\n");
    p(&format!("\n{}", "=".repeat(90)));
    p(" SOURCE SCAN — TRANSFER JOB");
    p(&"=".repeat(90));
    p("Order              : OLDEST -> NEWEST");
    p(&format!("Source media       : {}", choice.source_mode));
    p(&format!("Orientation        : {}", choice.orientation));
    p("Full video download : NO during scan");
    p("Scan scope          : video messages / video documents only");
    p("");
    let key = choice.source_key;
    let mut manifest: Vec<Value> = vec![];
    let mut progress = Map::new();
    let mut seen = std::collections::HashSet::new();
    if let Value::Object(st) = state {
        if let Some(saved) = section(st, "scan_manifest")?.get(key).filter(|v| py_truthy(v)) {
            manifest = saved.as_array().cloned().unwrap_or_default();
        }
        if let Some(Value::Object(saved)) = section(st, "scan_progress")?.get(key) {
            progress = saved.clone();
        }
        for x in &manifest {
            if let Some(id) = x.get("message_id").filter(|v| py_truthy(v)) {
                seen.insert(int_value(id).map_err(PyFault::from)?);
            }
        }
    }
    let started = host.monotonic();
    let mut last_progress = started;
    let mut last_id = match progress.get("last_id").filter(|v| py_truthy(v)) {
        Some(v) => int_value(v).map_err(PyFault::from)?,
        None => 0,
    };
    if progress.get("complete").is_some_and(py_truthy) {
        p(&format!("Saved scan already complete: {} item(s).", thousands(manifest.len() as i64)));
        return Ok(Scanned::SavedManifest(manifest));
    }
    let orientation = choice.orientation;
    let mut candidates = vec![];
    if let Some((known, prefiltered, high)) = completed_inventory(host, db, choice) {
        p(&format!("Using completed Archive X inventory: {} known message ID(s); no Telegram history rescan.", thousands(known.len() as i64)));
        if prefiltered != 0 {
            p(&format!(
                "[PREFILTER] {} video(s) already known to fall outside the orientation / length / resolution choice are not read from Telegram.",
                thousands(prefiltered as i64)
            ));
        }
        for (offset, batch_ids) in known.chunks(INVENTORY_BATCH).enumerate().map(|(i, c)| (i * INVENTORY_BATCH, c)) {
            host.checkpoint();
            p(&format!(
                "Reading source messages from Telegram: {} of {}",
                thousands((offset + INVENTORY_BATCH).min(known.len()) as i64),
                thousands(known.len() as i64)
            ));
            for message in host.get_messages(batch_ids)?.into_iter().flatten() {
                if !is_source_video(&message, choice.source_mode) {
                    continue;
                }
                // Python counts unknown orientations here too, but this branch never prints the count.
                let (actual, width, height, _) = effective_orientation(&message);
                if !allowed(actual, orientation) {
                    continue;
                }
                if seen.insert(message.msg.id) {
                    manifest.push(manifest_entry(&message, width, height));
                }
                candidates.push(message);
            }
        }
        if let Value::Object(st) = state {
            section(st, "scan_manifest")?.insert(key.into(), json!(manifest));
            section(st, "scan_progress")?.insert(
                key.into(),
                json!({"last_id": known.iter().max().copied().unwrap_or(0), "complete": true, "source": "archive_x_completed_inventory", "high_water_mark": high}),
            );
            host.save_state(state)?;
        }
        p(&format!("[INVENTORY REUSE] {} eligible message(s); no full-history iteration.", thousands(candidates.len() as i64)));
        return Ok(Scanned::Messages(candidates));
    }
    let (mut scanned, mut videos, mut selected, mut unknown, mut reconnects) = (0i64, 0i64, 0i64, 0i64, 0i64);
    loop {
        let mut received = 0i64;
        let window = (|| -> Result<(), PyFault> {
            if !host.is_connected() {
                reconnects += 1;
                host.connect_with_retry(&format!("transfer scan reconnect #{reconnects}"))?;
            }
            let (messages, error) = host.iter_messages(last_id, SCAN_BATCH_SIZE);
            for message in messages {
                received += 1;
                scanned += 1;
                if scanned % 25 == 0 {
                    host.checkpoint();
                }
                let Some(message) = message else { continue };
                last_id = message.msg.id;
                // As in Python, a message that is not a source video skips the progress line too.
                if !is_source_video(&message, choice.source_mode) {
                    continue;
                }
                videos += 1;
                let (actual, width, height, _) = effective_orientation(&message);
                if actual == "UNKNOWN" {
                    unknown += 1;
                }
                if allowed(actual, orientation) {
                    selected += 1;
                    if seen.insert(message.msg.id) {
                        manifest.push(manifest_entry(&message, width, height));
                    }
                    candidates.push(message);
                }
                let now = host.monotonic();
                if now - last_progress >= 1.0 {
                    host.print(
                        &format!(
                            "\r[SCAN] Messages: {} | Video items: {} | Selected: {} | Unknown orientation: {} | Last msg: {last_id}",
                            thousands(scanned),
                            thousands(videos),
                            thousands(selected),
                            thousands(unknown)
                        ),
                        "",
                    );
                    last_progress = now;
                }
            }
            if let Some(e) = error {
                return Err(e);
            }
            if let Value::Object(st) = state {
                section(st, "scan_manifest")?.insert(key.into(), json!(manifest));
                section(st, "scan_progress")?.insert(key.into(), json!({"last_id": last_id, "complete": false}));
                host.save_state(state)?;
            }
            Ok(())
        })();
        match window {
            Ok(()) => {
                if received < SCAN_BATCH_SIZE {
                    break;
                }
            }
            Err(e) => {
                let wait = flood_wait_seconds(&e);
                if wait != 0 {
                    host.flood(wait);
                    let wait = wait.saturating_add(2);
                    p(&format!("\n[SCAN] Telegram rate limit. Waiting {wait}s and resuming from msg {last_id}..."));
                    host.sleep(wait as f64);
                    continue;
                }
                if !is_transient_connection_error(&e.class, &e.text) {
                    return Err(e);
                }
                reconnects += 1;
                p(&format!("\n[SCAN] Connection dropped at msg {last_id}: {}: {}", e.class, e.text));
                let _ = host.disconnect();
                host.sleep(10.min(2 + reconnects) as f64);
                host.connect_with_retry(&format!("transfer scan reconnect #{reconnects}"))?;
            }
        }
    }
    if let Value::Object(st) = state {
        section(st, "scan_manifest")?.insert(key.into(), json!(manifest));
        section(st, "scan_progress")?.insert(key.into(), json!({"last_id": last_id, "complete": true}));
        host.save_state(state)?;
    }
    let elapsed = (host.monotonic() - started).max(0.001) as i64;
    p(&format!(
        "\n[SCAN COMPLETE] Messages: {} | Video items: {} | Selected: {} | Unknown: {} | Elapsed: {:02}:{:02}",
        thousands(scanned),
        thousands(videos),
        thousands(manifest.len() as i64),
        thousands(unknown),
        elapsed / 60,
        elapsed % 60
    ));
    Ok(Scanned::Messages(candidates))
}
