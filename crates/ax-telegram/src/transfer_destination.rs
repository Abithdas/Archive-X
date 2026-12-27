//! The transfer job's destination duplicate check through Telegram (`media_manager/mm_vertical_mover.py`:
//! `_transfer_duplicate_signature`, `build_transfer_destination_duplicate_index`).
//!
//! When Archive X's inventory of the destination completed, the index comes from what it saved (`transfer_dedupe`). Otherwise every
//! message of the destination is read, oldest first, without downloading any media: each video adds its document id and metadata
//! signature, and the hashes Archive X saved for those messages are added after the read.

use ax_db::rusqlite::Connection;
use serde_json::{json, Value};

use crate::duplicate_scan::{video_signature, ScanMsg};
use crate::mover_scan::{is_document_video_message, thousands, PyFault};
use crate::smart_router::RouterMsg;
use crate::transfer_dedupe::{saved_destination_index, saved_oshashes, DupIndex};
use crate::transfer_rules::transfer_duplicate_keys;

/// A destination message as the check reads it.
#[derive(Clone, Debug, PartialEq)]
pub struct DestinationMsg {
    /// What says whether it is a video.
    pub route: RouterMsg,
    /// What its signature is made of.
    pub scan: ScanMsg,
    /// `_transfer_document_id(message)` ("" without one).
    pub document_id: String,
}

/// `_transfer_duplicate_signature(message)`: `dup_video_signature` as a value (Python's fallback runs only when that raises, which
/// this model of a message cannot).
pub fn transfer_duplicate_signature(m: &ScanMsg) -> Value {
    let sig = video_signature(m);
    json!([sig.key, sig.size, sig.width, sig.height, sig.duration.parse::<f64>().unwrap_or(0.0)])
}

/// What the check asks of the app.
pub trait DestinationIndexHost {
    /// `print(line, end=end)`
    fn print(&self, line: &str, end: &str);
    /// `time.monotonic()`
    fn monotonic(&self) -> f64;
    /// `transfer_control_checkpoint()`
    fn checkpoint(&self);
    /// `client.iter_messages(destination, reverse=True)`: what it gave, then the error that stopped it.
    fn iter_messages(&self) -> (Vec<Option<DestinationMsg>>, Option<PyFault>);
    /// `MEDIA_MANAGER_DB.log(line, level)`, for a saved-index read that failed.
    fn db_log(&self, line: &str, level: &str);
}

/// `build_transfer_destination_duplicate_index(client, destination)`. `display` is `channel_display_name(destination)` and
/// `channel_id` its canonical id.
pub fn build_destination_duplicate_index<H: DestinationIndexHost>(host: &H, db: Option<&Connection>, display: &str, channel_id: &str) -> Result<DupIndex, PyFault> {
    let p = |line: &str| host.print(line, "\n");
    p(&format!("\n{}", "=".repeat(90)));
    p(" DESTINATION DUPLICATE CHECK");
    p(&"=".repeat(90));
    p(&format!("Destination         : {display}"));
    p("Scan bytes          : NO full media download");
    let started = host.monotonic();
    let (saved, log) = saved_destination_index(db, channel_id);
    if let Some(line) = log {
        host.db_log(&line, "WARN");
    }
    if let Some((index, count)) = saved {
        let elapsed = (host.monotonic() - started).max(0.001);
        p(&format!(
            "[DESTINATION INDEX REUSED] Registry rows: {} | keys: {} | no Telegram history scan | elapsed: {elapsed:.2}s",
            thousands(count as i64),
            thousands(index.len() as i64)
        ));
        return Ok(index);
    }
    let mut index = DupIndex::default();
    let (mut scanned, mut videos) = (0i64, 0i64);
    let mut last_print = started;
    let mut destination_ids = vec![];
    let (messages, error) = host.iter_messages();
    for message in messages {
        scanned += 1;
        if scanned % 100 == 0 {
            host.checkpoint();
        }
        let Some(message) = message else { continue };
        if !(message.route.msg.video || is_document_video_message(&message.route)) {
            continue;
        }
        videos += 1;
        let id = message.route.msg.id;
        destination_ids.push(id);
        for key in transfer_duplicate_keys(transfer_duplicate_signature(&message.scan), &message.document_id, &Value::Null) {
            index.add(&key, id);
        }
        let now = host.monotonic();
        if now - last_print >= 1.0 {
            host.print(&format!("\r[DESTINATION INDEX] Messages: {} | Videos: {}", thousands(scanned), thousands(videos)), "");
            last_print = now;
        }
    }
    if let Some(e) = error {
        return Err(e);
    }
    let (hashes, log) = saved_oshashes(db, channel_id);
    if let Some(line) = log {
        host.db_log(&line, "WARN");
    }
    for id in destination_ids {
        if let Some(fingerprint) = hashes.get(&id).filter(|f| !f.is_empty()) {
            index.add(&("oshash", json!(fingerprint)), id);
        }
    }
    let elapsed = (host.monotonic() - started).max(0.001);
    p(&format!("\n[DESTINATION INDEX COMPLETE] Messages: {} | Videos: {} | Elapsed: {elapsed:.1}s", thousands(scanned), thousands(videos)));
    Ok(index)
}
