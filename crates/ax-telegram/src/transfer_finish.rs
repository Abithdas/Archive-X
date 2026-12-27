//! The second half of moving posted items in a transfer (`media_manager/mm_vertical_mover.py`: `_fetch_messages`,
//! `_bookkeep_verified_move`, `_complete_deleted_move`, `_media_finish_moves`).
//!
//! A group of posted pairs is verified with one read of the destination. Each verified copy then gets its records under its own video's
//! lock: the source's own picture, the delivery ledger, the hidden source, the job state, the snapshot, the registry and the clean-up.
//! The sources of the videos that got that far are deleted with one call and confirmed with one read; when either fails, they are
//! deleted and confirmed one video at a time. A video that fails a step keeps its source and does not stop the others. A job that keeps
//! its sources deletes nothing.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};

use crate::mover_scan::PyFault;
use crate::router_delivery::py_str;
use crate::router_native::int_value;
use crate::router_verify::{verify_pair_messages, VerifyOptions};
use crate::smart_router::RouterMsg;
use crate::transfer_post::PendingMove;
use crate::transfer_rules::keeps_source;

/// Videos whose records are made at the same time within a finishing group (Python's `RECORDS_AT_ONCE`); the host runs them in turn.
pub const RECORDS_AT_ONCE: usize = 4;

/// A step of a video's clock (`transfer_timing.ItemClock`).
#[derive(Clone, Debug, PartialEq)]
pub enum ClockEvent {
    Resume,
    Pause,
    Add(String, f64),
    Mark(String),
    /// `_transfer_timing.TIMER.finish(clock)`
    Finish,
}

/// Which chat a read is of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chat {
    Source,
    Destination,
}

/// What finishing asks of the app.
pub trait FinishHost {
    /// `print(line)`
    fn print(&self, line: &str);
    /// `time.monotonic()`
    fn monotonic(&self) -> f64;
    /// `save_state_fn(state)`
    fn save_state(&self, state: &Value) -> Result<(), PyFault>;
    /// The item's clock.
    fn clock(&self, item: &PendingMove, event: ClockEvent);
    /// `clock.text()`
    fn clock_text(&self, item: &PendingMove) -> String;
    /// `client.get_messages(chat, ids=ids)` (a single message is a list of one).
    fn get_messages(&self, chat: Chat, ids: &[i64]) -> Result<Vec<Option<RouterMsg>>, PyFault>;
    /// `delete_messages(client, source, ids)`
    fn delete_source_messages(&self, ids: &[i64]) -> Result<(), PyFault>;
    /// `delete_source_after_verify(client, source, ids)`
    fn delete_source_after_verify(&self, ids: &[i64]) -> Result<(), PyFault>;
    /// `_video_lock_for(db, source, message)`, taken and given back.
    fn lock_video(&self, item: &PendingMove);
    fn unlock_video(&self, item: &PendingMove);
    /// Whether there is a database (the hidden source is recorded only with one).
    fn has_db(&self) -> bool;
    /// `_resolve_associated_source_thumbnail_for_move(client, source, message, db, known_message_id=)`: its id, 0 for none.
    fn resolve_source_thumbnail(&self, item: &PendingMove, known: Option<i64>) -> Result<Value, PyFault>;
    /// `_record_verified_transfer_location(db, source, message, destination, ...)` with the item's caption, metadata, name and file.
    fn record_verified(&self, item: &PendingMove) -> Result<(), PyFault>;
    /// `mark_verified_transfer_source_hidden(db, ..., source_deleted=)`
    fn hide_source(&self, item: &PendingMove, source_deleted: bool) -> Result<(), PyFault>;
    /// `_store_delivery_representative_snapshot(db, destination, ...)`
    fn store_snapshot(&self, item: &PendingMove) -> Result<(), PyFault>;
    /// `_sync_verified_transfer_destination_registry(db, client, destination, ...)`
    fn sync_registry(&self, item: &PendingMove) -> Result<(), PyFault>;
    /// `_cleanup_verified_delivery_artifacts(source, message, ...)`
    fn cleanup_artifacts(&self, item: &PendingMove) -> Result<(), PyFault>;
    /// `_mark_moved_source_thumbnail_deleted(db, source, id)`
    fn mark_source_thumbnail_deleted(&self, id: i64);
    /// `p.workdir.cleanup()`
    fn cleanup_workdir(&self, item: &PendingMove);
}

fn fault((class, text): (String, String)) -> PyFault {
    PyFault { class, text, seconds: 0 }
}

fn runtime(text: String) -> PyFault {
    PyFault { class: "RuntimeError".into(), text, seconds: 0 }
}

/// `int(value or 0)`
fn int_or0(v: Option<&Value>) -> Result<i64, PyFault> {
    match v.filter(|v| ax_config::pyfmt::py_truthy(v)) {
        Some(v) => int_value(v).map_err(fault),
        None => Ok(0),
    }
}

/// Puts the item's entry back in the job state (Python's entry is the state's own object).
fn put_back(state: &mut Value, item: &PendingMove) {
    if let Some(items) = state.get_mut("items").and_then(Value::as_object_mut) {
        items.insert(item.key.clone(), Value::Object(item.entry.clone()));
    }
}

fn save<H: FinishHost>(host: &H, state: &mut Value, item: &PendingMove) -> Result<(), PyFault> {
    put_back(state, item);
    host.save_state(state)
}

/// `_fetch_messages(client, chat, ids)`: many messages of one chat, 100 per read; a message that is missing (or has no id) is `None`.
pub fn fetch_messages<H: FinishHost>(host: &H, chat: Chat, ids: &[i64]) -> Result<BTreeMap<i64, Option<RouterMsg>>, PyFault> {
    let mut found = BTreeMap::new();
    for chunk in ids.chunks(100) {
        // A short answer leaves the rest out of the map, which reads as `None` just as Python's padding does.
        for (id, message) in chunk.iter().zip(host.get_messages(chat, chunk)?) {
            found.insert(*id, message.filter(|m| m.msg.id != 0));
        }
    }
    Ok(found)
}

/// `_Substep(p, name)`: the step's time is added to the item's clock as `records: {name}`, whether or not it failed.
fn substep<H: FinishHost, T>(host: &H, item: &PendingMove, name: &str, step: impl FnOnce() -> Result<T, PyFault>) -> Result<T, PyFault> {
    let started = host.monotonic();
    let result = step();
    host.clock(item, ClockEvent::Add(format!("records: {name}"), host.monotonic() - started));
    result
}

/// `_bookkeep_verified_move(client, source, destination, p, db, save_state_fn, state, destination_mode)`: the records of a verified
/// copy; leaves `item.source_ids` as the source messages to delete (the video, and its own picture when it has one).
pub fn bookkeep_verified_move<H: FinishHost>(host: &H, item: &mut PendingMove, state: &mut Value, destination_id: i64, destination_mode: &str) -> Result<(), PyFault> {
    let (video, thumb) = (item.dest_video_id, item.dest_thumb_id);
    host.print(&format!("  DESTINATION VERIFIED: {destination_mode}={video} | thumbnail={thumb} | native cover/thumbnail + separate message PASS"));
    const KEY: &str = "source_thumbnail_message_id_to_delete";
    let previous = int_or0(item.entry.get(KEY))?;
    let found = substep(host, item, "find cover", || host.resolve_source_thumbnail(item, Some(previous).filter(|p| *p != 0)))?;
    if ax_config::pyfmt::py_truthy(&found) {
        let id = int_value(&found).map_err(fault)?;
        item.entry.insert(KEY.into(), json!(id));
        save(host, state, item)?;
        if previous == 0 {
            host.print(&format!("  Associated SOURCE thumbnail found: msg={}", py_str(&found)));
        }
    } else {
        item.entry.remove(KEY);
    }
    substep(host, item, "ledger", || host.record_verified(item))?;
    if host.has_db() {
        substep(host, item, "hide source", || host.hide_source(item, false))?;
    }
    item.entry.insert("destination_channel_id".into(), json!(destination_id));
    item.entry.insert("destination_video_id".into(), json!(video));
    item.entry.insert("destination_thumbnail_id".into(), json!(thumb));
    item.entry.insert("destination_state".into(), json!("VERIFIED"));
    save(host, state, item)?;
    substep(host, item, "snapshot", || host.store_snapshot(item))?;
    substep(host, item, "registry", || host.sync_registry(item))?;
    substep(host, item, "cleanup", || host.cleanup_artifacts(item))?;
    let mut ids = vec![item.message.msg.id];
    let picture = int_or0(item.entry.get(KEY))?;
    if picture > 0 && picture != item.message.msg.id {
        ids.push(picture);
    }
    item.entry.insert("source_ids_to_delete".into(), json!(ids));
    save(host, state, item)?;
    host.print(&format!("  Deleting SOURCE after destination verification (video + associated thumbnail if present): {}", int_list(&ids)));
    item.source_ids = ids;
    Ok(())
}

/// `str(list_of_ints)`
fn int_list(ids: &[i64]) -> String {
    format!("[{}]", ids.iter().map(i64::to_string).collect::<Vec<_>>().join(", "))
}

/// `_complete_deleted_move(source, destination, p, db, save_state_fn, state)`: the sources are gone (or kept, for a copy): the item is
/// finished.
pub fn complete_deleted_move<H: FinishHost>(host: &H, item: &mut PendingMove, state: &mut Value) -> Result<(), PyFault> {
    let name = item.expected_name();
    if keeps_source(state) {
        item.entry.insert("source_deleted".into(), json!(false));
        item.entry.insert("status".into(), json!("COMPLETE"));
        save(host, state, item)?;
        host.print(&format!("  COPY COMPLETE (source kept): {name}"));
        return Ok(());
    }
    let picture = int_or0(item.entry.get("source_thumbnail_message_id_to_delete"))?;
    if picture > 0 && item.source_ids.iter().skip(1).any(|i| *i == picture) {
        host.mark_source_thumbnail_deleted(picture);
    }
    if host.has_db() {
        host.hide_source(item, true)?;
    }
    item.entry.insert("source_deleted".into(), json!(true));
    item.entry.insert("status".into(), json!("COMPLETE"));
    save(host, state, item)?;
    host.print(&format!("  MOVE COMPLETE: {name}"));
    Ok(())
}

/// `_media_finish_moves(client, source, destination, pendings, state, source_mode, destination_mode, ...)`: one result per item, in
/// order: `None` when its move is complete, else what stopped it. A failure outside any one item's steps (a check that cannot be run)
/// is raised; every item's folder is removed either way.
pub fn media_finish_moves<H: FinishHost>(
    host: &H,
    items: &mut [PendingMove],
    state: &mut Value,
    destination_id: i64,
    destination_mode: &str,
) -> Result<Vec<Option<PyFault>>, PyFault> {
    let result = finish_inner(host, items, state, destination_id, destination_mode);
    for item in items.iter() {
        // Python's entries are the state's own objects: the state holds every change, saved or not.
        put_back(state, item);
        host.cleanup_workdir(item);
    }
    result
}

fn finish_inner<H: FinishHost>(host: &H, items: &mut [PendingMove], state: &mut Value, destination_id: i64, destination_mode: &str) -> Result<Vec<Option<PyFault>>, PyFault> {
    let mut results: Vec<Option<PyFault>> = vec![None; items.len()];
    for item in items.iter() {
        host.clock(item, ClockEvent::Resume);
    }
    // 1. every pair verified with one read
    let started = host.monotonic();
    let ids: Vec<i64> = items.iter().flat_map(|p| [p.dest_video_id, p.dest_thumb_id]).collect();
    let (fetched, fetch_error) = match fetch_messages(host, Chat::Destination, &ids) {
        Ok(f) => (f, String::new()),
        Err(e) => (BTreeMap::new(), format!("destination fetch failed: {}: {}", e.class, e.text)),
    };
    let share = (host.monotonic() - started) / items.len().max(1) as f64;
    let mut live = vec![];
    for (k, item) in items.iter_mut().enumerate() {
        host.clock(item, ClockEvent::Add("verify".into(), share));
        let (ok, reason) = if fetch_error.is_empty() {
            let options = VerifyOptions {
                expected_video_name: Some(item.expected_name()),
                require_native_video: destination_mode == "VIDEO",
                destination_mode: Some(destination_mode.to_string()),
                expected_source: Some(item.message.clone()),
                expected_meta: item.prepared_video_meta.as_ref().and_then(Value::as_object).cloned(),
                require_adjacent: item.created_media,
            };
            let get = |id: i64| fetched.get(&id).and_then(Option::as_ref);
            verify_pair_messages(get(item.dest_video_id), get(item.dest_thumb_id), &options).map_err(fault)?
        } else {
            (false, fetch_error.clone())
        };
        if !ok {
            item.entry.insert("status".into(), json!("DESTINATION_VERIFY_FAILED"));
            item.entry.insert("error".into(), json!(reason));
            save(host, state, item)?;
            results[k] = Some(runtime(format!("Destination verification failed: {reason}")));
            continue;
        }
        live.push(k);
    }
    // 2. the records of each verified copy, under its own video's lock
    let mut recorded = vec![];
    for k in live {
        let item = &mut items[k];
        host.lock_video(item);
        let outcome = bookkeep_verified_move(host, item, state, destination_id, destination_mode);
        host.unlock_video(item);
        match outcome {
            Ok(()) => {
                host.clock(item, ClockEvent::Pause);
                recorded.push(k);
            }
            Err(e) => results[k] = Some(e),
        }
    }
    let mut live = recorded;
    // 3. the sources deleted together and confirmed together (one at a time when that fails)
    let mut removed = vec![];
    if !live.is_empty() && keeps_source(state) {
        removed = std::mem::take(&mut live);
    }
    if !live.is_empty() {
        let mut all_ids = vec![];
        let mut seen = BTreeSet::new();
        for k in &live {
            for id in &items[*k].source_ids {
                if seen.insert(*id) {
                    all_ids.push(*id);
                }
            }
        }
        let started = host.monotonic();
        let group = (|| -> Result<(f64, f64, BTreeSet<i64>), PyFault> {
            host.delete_source_messages(&all_ids)?;
            let spent_delete = host.monotonic() - started;
            let again = host.monotonic();
            let still: BTreeSet<i64> = fetch_messages(host, Chat::Source, &all_ids)?.into_iter().filter(|(_, m)| m.is_some()).map(|(i, _)| i).collect();
            Ok((spent_delete, host.monotonic() - again, still))
        })();
        match group {
            Err(e) => {
                host.print(&format!("  Deleting the group of {} source(s) in one call failed ({}: {}); deleting them one at a time", live.len(), e.class, e.text));
                for k in live {
                    let item = &items[k];
                    let started = host.monotonic();
                    match host.delete_source_after_verify(&item.source_ids) {
                        Ok(()) => {
                            host.clock(item, ClockEvent::Add("delete".into(), host.monotonic() - started));
                            removed.push(k);
                        }
                        Err(e) => results[k] = Some(e),
                    }
                }
            }
            Ok((spent_delete, spent_confirm, still)) => {
                let n = live.len() as f64;
                for k in live {
                    let item = &items[k];
                    host.clock(item, ClockEvent::Add("delete".into(), spent_delete / n));
                    host.clock(item, ClockEvent::Add("confirm".into(), spent_confirm / n));
                    let left: Vec<String> = item.source_ids.iter().filter(|i| still.contains(i)).map(i64::to_string).collect();
                    if left.is_empty() {
                        removed.push(k);
                    } else {
                        results[k] = Some(runtime(format!("source deletion could not be confirmed for message IDs: {}", left.join(", "))));
                    }
                }
            }
        }
    }
    // 4. the finished moves recorded, each under its own video's lock
    for k in removed {
        let item = &mut items[k];
        host.lock_video(item);
        host.clock(item, ClockEvent::Resume);
        let outcome = complete_deleted_move(host, item, state);
        host.unlock_video(item);
        match outcome {
            Ok(()) => {
                host.clock(item, ClockEvent::Mark("bookkeeping".into()));
                host.clock(item, ClockEvent::Finish);
                host.print(&format!("  TIMING {}", host.clock_text(item)));
            }
            Err(e) => results[k] = Some(e),
        }
    }
    Ok(results)
}
