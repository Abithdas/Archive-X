//! A transfer job's run over its source channels (`media_manager/mm_vertical_mover.py`: `telegram_transfer_job_main`, from its timer
//! reset to its end).
//!
//! Source channels are moved one at a time, each finished before the next is scanned. For each candidate the destination's duplicate
//! index is asked first: a duplicate is skipped, or asked about, as the job says. Videos are then posted one at a time; when the job
//! groups them, the second half of each move (verify, record, delete the source) is done for the group together. The group is finished
//! when it is full, when a pause is asked for or when its oldest video has waited too long, and always when a channel ends. A video
//! without its snapshots, under "existing snapshots only", stays in the source. Any other failure of one item is counted and the next
//! item goes on. Each channel and the job end with a summary, and the job's outcome and timing are logged.

use ax_config::pyfmt::py_truthy;
use serde_json::{json, Map, Value};

use crate::mover_scan::{thousands, PyFault};
use crate::router_native::int_value;
use crate::smart_router::RouterMsg;
use crate::transfer_candidates::{source_candidates, CandidatesHost};
use crate::transfer_dedupe::{destination_duplicate_ids, DupIndex, DupKey};
use crate::transfer_rules::{group_should_finish, media_mode_key};
use crate::transfer_setup::{TransferChannel, TransferSetup};

/// Failures Python's `except Exception` lets through: the job stops on them.
const STOPPING: [&str; 4] = ["CancelledError", "KeyboardInterrupt", "SystemExit", "GeneratorExit"];

/// What the run asks of the app, besides a channel's candidates.
pub trait TransferHost: CandidatesHost {
    /// A posted video waiting for the rest of its group (`PendingMove`).
    type Posted;
    /// `_transfer_timing.TIMER.reset()` and `CoverReuse.reset()`
    fn reset_timers(&self);
    /// Whether a pause was asked for (`PAUSE_EVENT is not None and not PAUSE_EVENT.is_set()`).
    fn paused(&self) -> bool;
    /// `time.monotonic()`
    fn monotonic(&self) -> f64;
    /// `_transfer_duplicate_keys(message, oshash)`
    fn duplicate_keys(&self, message: &RouterMsg, oshash: &str) -> Vec<DupKey>;
    /// `media_post_one(...)`: the posted video and when it was posted.
    fn post_one(&self, source: &TransferChannel, message: &RouterMsg, state: &mut Value) -> Result<(Self::Posted, f64), PyFault>;
    /// `media_process_one(...)`
    fn process_one(&self, source: &TransferChannel, message: &RouterMsg, state: &mut Value) -> Result<bool, PyFault>;
    /// `_media_finish_moves(...)`: each video's failure, or `None` once it is finished.
    fn finish_moves(&self, source: &TransferChannel, group: Vec<Self::Posted>, state: &mut Value) -> Result<Vec<Option<PyFault>>, PyFault>;
    /// `leftover.workdir.cleanup()` (best effort).
    fn discard(&self, posted: Self::Posted);
    /// `await client.disconnect()` (best effort).
    fn disconnect(&self);
    /// `TIMER.batch(n)`
    fn timer_batch(&self, size: usize);
    /// `TIMER.finish(ItemClock(), ok=False)`
    fn timer_failed(&self);
    /// `TIMER.text()`
    fn timer_text(&self) -> String;
    /// `bool(TIMER.items)`
    fn timer_has_items(&self) -> bool;
    /// `TIMER.summary()`
    fn timer_summary(&self) -> Value;
    /// `db.log(text, level, event=, job_id=, details=)` (best effort; asked only with a database).
    fn db_log(&self, text: &str, level: &str, event: &str, details: Value);
}

fn err(class: &str, text: impl Into<String>) -> PyFault {
    PyFault { class: class.into(), text: text.into(), seconds: 0 }
}

/// Python's `repr` of a list of ints.
fn id_list(ids: &[i64]) -> String {
    format!("[{}]", ids.iter().map(i64::to_string).collect::<Vec<_>>().join(", "))
}

/// `state["items"].setdefault(key, {})`
fn entry<'s>(state: &'s mut Value, key: &str) -> Result<&'s mut Map<String, Value>, PyFault> {
    let items = state.get_mut("items").ok_or_else(|| err("KeyError", "'items'"))?;
    let Value::Object(items) = items else { return Err(err("TypeError", "list indices must be integers or slices, not str")) };
    match items.entry(key).or_insert_with(|| json!({})) {
        Value::Object(e) => Ok(e),
        other => Err(err("AttributeError", format!("'{}' object has no attribute 'get'", ax_config::pyfmt::py_type_name(other)))),
    }
}

#[derive(Default)]
struct Totals {
    complete: i64,
    failed: i64,
    skipped: i64,
    duplicates: i64,
    needs_snapshots: i64,
    moved: i64,
    channel_failed: i64,
    channel_skipped: i64,
}

struct Run<'h, H: TransferHost> {
    host: &'h H,
    t: Totals,
    /// Posted videos waiting for their group: the video, when it was posted, its state key and its name.
    pending: Vec<(H::Posted, f64, String, String)>,
}

impl<H: TransferHost> Run<'_, H> {
    fn count_done(&mut self) {
        self.t.moved += 1;
        self.t.complete += 1;
        if self.t.complete % 10 == 0 {
            self.host.print(&format!("  TRANSFER TIMING so far: {}", self.host.timer_text()));
        }
    }

    fn count_failed(&mut self, state: &mut Value, key: &str, e: &PyFault) -> Result<(), PyFault> {
        self.host.timer_failed();
        self.t.channel_failed += 1;
        self.t.failed += 1;
        let entry = entry(state, key)?;
        entry.insert("status".into(), json!("ERROR"));
        entry.insert("error".into(), json!(format!("{}: {}", e.class, e.text)));
        self.host.state_save(state)?;
        self.host.print(&format!("  ERROR: {}: {}", e.class, e.text));
        self.host.print("  Source retained. The next item will be processed normally.");
        Ok(())
    }

    fn should_finish(&self, size: i64, paused: bool) -> bool {
        let posted: Vec<f64> = self.pending.iter().map(|p| p.1).collect();
        !posted.is_empty() && group_should_finish(&posted, size, paused, self.host.monotonic())
    }

    fn flush(&mut self, source: &TransferChannel, state: &mut Value) -> Result<(), PyFault> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let group: Vec<_> = std::mem::take(&mut self.pending);
        self.host.timer_batch(group.len());
        self.host.print(&format!("\n  FINISHING {} posted video(s) together: verify, record, delete from the source", group.len()));
        let mut names = vec![];
        let mut posted = vec![];
        for (p, _, key, name) in group {
            posted.push(p);
            names.push((key, name));
        }
        let results = self.host.finish_moves(source, posted, state)?;
        for ((key, name), result) in names.iter().zip(results) {
            match result {
                None => self.count_done(),
                Some(e) => {
                    self.host.print(&format!("  {name}: not finished"));
                    self.count_failed(state, key, &e)?;
                }
            }
        }
        Ok(())
    }
}

/// What one item came to, when it did not fail.
enum Item {
    Skipped,
    Done { flush_now: bool },
}

impl<H: TransferHost> Run<'_, H> {
    #[allow(clippy::too_many_arguments)]
    fn item(
        &mut self,
        setup: &TransferSetup,
        source: &TransferChannel,
        state: &mut Value,
        index: &mut DupIndex,
        key: &str,
        message: &RouterMsg,
        oshash: &str,
        batched: bool,
        size: i64,
    ) -> Result<Item, PyFault> {
        let host = self.host;
        let policy = setup.duplicate_policy.as_str();
        let duplicates = if policy != "NONE" { destination_duplicate_ids(index, &host.duplicate_keys(message, oshash)) } else { vec![] };
        if !duplicates.is_empty() {
            self.t.duplicates += 1;
            let e = entry(state, key)?;
            e.insert("duplicate_destination_ids".into(), json!(duplicates.iter().take(20).collect::<Vec<_>>()));
            e.insert("duplicate_policy".into(), json!(policy));
            let shown = id_list(&duplicates[..duplicates.len().min(10)]);
            let skip = match policy {
                "SKIP" => Some(format!("  DUPLICATE FOUND in destination (message IDs: {shown}) — skipped source item")),
                "ASK" if !host.ask_yes_no(&format!("Destination already contains a matching video (message IDs: {shown}). Transfer this item anyway?"), false) => {
                    Some("  Duplicate skipped. Source retained.".to_string())
                }
                _ => None,
            };
            if let Some(line) = skip {
                let e = entry(state, key)?;
                e.insert("status".into(), json!("SKIPPED_DUPLICATE"));
                e.insert("error".into(), Value::Null);
                host.state_save(state)?;
                self.t.channel_skipped += 1;
                self.t.skipped += 1;
                host.print(&line);
                return Ok(Item::Skipped);
            }
        }
        let ok = if batched {
            let (posted, at) = host.post_one(source, message, state)?;
            self.pending.push((posted, at, key.to_string(), message.msg.safe_video_name()));
            None
        } else {
            Some(host.process_one(source, message, state)?)
        };
        if ok == Some(false) {
            self.t.channel_failed += 1;
            self.t.failed += 1;
            return Ok(Item::Done { flush_now: false });
        }
        if policy != "NONE" {
            // Later candidates of the same channel know of this delivery.
            let saved = entry(state, key)?.get("destination_video_id").filter(|v| py_truthy(v)).cloned();
            let registered = match saved {
                Some(v) => int_value(&v).map_err(|(class, text)| err(&class, text))?,
                None => -message.msg.id,
            };
            for k in host.duplicate_keys(message, oshash) {
                index.add(&k, registered);
            }
        }
        if ok == Some(true) {
            self.count_done();
            return Ok(Item::Done { flush_now: false });
        }
        Ok(Item::Done { flush_now: self.should_finish(size, false) })
    }
}

/// The run over every source channel, from the timer reset to the job's summary. The posted videos still waiting when the run ends
/// (a cancelled or failed job) stay posted, their sources stay, and the next run verifies and finishes them.
pub fn run_transfer<H: TransferHost>(host: &H, setup: &TransferSetup, state: &mut Value, index: &mut DupIndex, delivery_batch: i64) -> Result<(), PyFault> {
    host.reset_timers();
    let batched = delivery_batch > 1 && !(setup.source_mode == "FILE" && setup.destination_mode == "VIDEO");
    let mut run = Run { host, t: Totals::default(), pending: vec![] };
    let result = run_sources(&mut run, setup, state, index, delivery_batch, batched);
    for (posted, ..) in run.pending.drain(..) {
        host.discard(posted);
    }
    host.disconnect();
    result
}

fn run_sources<H: TransferHost>(run: &mut Run<'_, H>, setup: &TransferSetup, state: &mut Value, index: &mut DupIndex, size: i64, batched: bool) -> Result<(), PyFault> {
    let host = run.host;
    let count = setup.sources.len();
    for (source_index, source) in setup.sources.iter().enumerate() {
        let source_index = source_index + 1;
        let Some(candidates) = source_candidates(host, setup, state, source_index, source)? else { continue };
        run.t.moved = 0;
        run.t.channel_failed = 0;
        run.t.channel_skipped = 0;
        let total = candidates.messages.len();
        for (i, message) in candidates.messages.iter().enumerate() {
            if run.should_finish(size, host.paused()) {
                run.flush(source, state)?;
            }
            host.checkpoint()?;
            let id = json!(message.msg.id);
            let key = media_mode_key(&source.marked, &setup.destination.marked, &id, &setup.source_mode, &setup.destination_mode).map_err(|(class, text)| err(&class, text))?;
            let e = entry(state, &key)?;
            if e.get("status") == Some(&json!("COMPLETE")) && e.get("source_deleted").is_some_and(py_truthy) {
                run.t.channel_skipped += 1;
                run.t.skipped += 1;
                continue;
            }
            host.print(&format!("\n{}", "-".repeat(110)));
            host.print(&format!(
                "CHANNEL {source_index}/{count} | ITEM {}/{total} | {} | msg={} | {}",
                i + 1,
                source.title,
                message.msg.id,
                message.msg.safe_video_name()
            ));
            let oshash = candidates.oshashes.get(&message.msg.id).cloned().unwrap_or_default();
            let flush_now = match run.item(setup, source, state, index, &key, message, &oshash, batched, size) {
                Ok(Item::Skipped) => continue,
                Ok(Item::Done { flush_now }) => flush_now,
                Err(e) if STOPPING.contains(&e.class.as_str()) => return Err(e),
                Err(e) if e.class == "ContactSheetUnavailable" => {
                    run.t.channel_skipped += 1;
                    run.t.skipped += 1;
                    run.t.needs_snapshots += 1;
                    let entry = entry(state, &key)?;
                    entry.insert("status".into(), json!("NEEDS_SNAPSHOTS"));
                    entry.insert("needs_snapshots".into(), json!(true));
                    entry.insert("error".into(), json!(e.text));
                    host.state_save(state)?;
                    host.print(&format!("  SKIPPED — NEEDS SNAPSHOTS: {} (message {}): {}", message.msg.safe_video_name(), message.msg.id, e.text));
                    host.print("  Source retained. The next item will be processed normally.");
                    false
                }
                Err(e) => {
                    run.count_failed(state, &key, &e)?;
                    false
                }
            };
            if flush_now {
                // Outside the item: a problem finishing the group is not an error of this item. (The next item's own check would finish
                // the same group before anything else happens; Python finishes it here, and so does this.)
                run.flush(source, state)?;
            }
        }
        run.flush(source, state)?;
        let rule = "=".repeat(90);
        host.print(&format!("\n{rule}"));
        host.print(&format!(" SOURCE CHANNEL {source_index}/{count} COMPLETE"));
        host.print(&rule);
        host.print(&format!("Source channel      : {}", source.title));
        host.print(&format!("Processed           : {}", thousands(run.t.moved)));
        host.print(&format!("Skipped/resumed     : {}", thousands(run.t.channel_skipped)));
        host.print(&format!("Failed              : {}", thousands(run.t.channel_failed)));
        host.print("Next source channel will start only now.");
    }
    summary(host, &run.t, count, size, batched);
    Ok(())
}

fn summary<H: TransferHost>(host: &H, t: &Totals, count: usize, size: i64, batched: bool) {
    let rule = "=".repeat(90);
    host.print(&format!("\n{rule}"));
    host.print(" TELEGRAM TRANSFER JOB COMPLETE");
    host.print(&rule);
    host.print(&format!("Source channels     : {count}"));
    host.print(&format!("Completed items     : {}", thousands(t.complete)));
    host.print(&format!("Skipped/resumed     : {}", thousands(t.skipped)));
    let db = host.has_db();
    if db {
        let snapshots = if t.needs_snapshots != 0 { format!(" ({} of them have no saved snapshots)", thousands(t.needs_snapshots)) } else { String::new() };
        host.db_log(
            &format!(
                "Telegram Transfer Manager finished: {} moved and verified, {} skipped{snapshots}, {} duplicates, {} failed.",
                thousands(t.complete),
                thousands(t.skipped),
                thousands(t.duplicates),
                thousands(t.failed)
            ),
            if t.failed == 0 { "SUCCESS" } else { "WARN" },
            "telegram_transfer.summary",
            json!({"moved": t.complete, "skipped": t.skipped, "no_snapshots": t.needs_snapshots, "duplicates": t.duplicates, "failed": t.failed}),
        );
    }
    if t.needs_snapshots != 0 {
        host.print(&format!("  of which need snapshots: {} (left in the source; scan the channel, then run the transfer again)", thousands(t.needs_snapshots)));
        if db {
            host.db_log(
                &format!(
                    "Telegram Transfer Manager: {} video(s) were not moved and stay in the source channel, because they have no saved snapshots and this transfer uses \"existing snapshots only\". Build their snapshots (Metadata & Assets, Snapshots, on that channel) or start the transfer again with snapshots set to Automatic.",
                    thousands(t.needs_snapshots)
                ),
                "WARN",
                "telegram_transfer.left_in_source",
                json!({"videos_left_in_source": t.needs_snapshots}),
            );
        }
    }
    host.print(&format!("Duplicates detected : {}", thousands(t.duplicates)));
    host.print(&format!("Failed items        : {}", thousands(t.failed)));
    let model = if batched {
        format!("videos are posted one at a time and verified and removed from the source in groups of up to {size}")
    } else {
        "one transfer item at a time".to_string()
    };
    host.print(&format!("Processing model    : one source channel at a time; {model}"));
    if host.timer_has_items() {
        host.print(&format!("Timing              : {}", host.timer_text()));
        if db {
            host.db_log(&format!("Telegram Transfer Manager timing: {}", host.timer_text()), "INFO", "telegram_transfer.timing", host.timer_summary());
        }
    }
}
