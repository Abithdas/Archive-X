//! The channel cleanup job (`media_manager/mm_vertical_mover.py`: `channel_cleanup_job_main`; `telegram_media_manager.py`:
//! `channel_cleanup_state_load`).
//!
//! Channels are cleaned one at a time, each finished before the next. A video without its thumbnail, or without a caption, is posted
//! again in the same channel with a fresh thumbnail and caption; the new pair is checked (the thumbnail right after the video, the
//! caption as written) before the old video and its old thumbnail are deleted. A picture that belongs to no video is copied to the
//! trash channel, checked there, then deleted from the source. Each item's outcome is saved as it happens, so a run that stops resumes
//! where it left off; a failed item stays in the source.

use std::collections::BTreeSet;

use ax_config::pyfmt::{py_int_str, py_strip, py_truthy, py_type_name};
use serde_json::{json, Map, Value};

use crate::duplicate_finder::{channel_display_name, Chan};
use crate::mover_scan::thousands;
use crate::organizer::{image_filename, state_load, video_candidate_message, OrgMsg};
use crate::organizer_run::{copy_orphan_to_trash_at, OrganizerHost};
use crate::thumbnail_capture::PyError;

/// A video as the cleanup reads it: the message and its caption (`message.message`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CleanupMsg {
    pub msg: OrgMsg,
    pub text: String,
}

/// What `organizer_scan_full_channel` gives the cleanup.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CleanupAudit {
    pub videos: Vec<CleanupMsg>,
    /// Video id → its thumbnail.
    pub matches: Vec<(i64, OrgMsg)>,
    pub orphan_images: Vec<OrgMsg>,
}

/// `channel_cleanup_job_main`'s keywords.
#[derive(Clone, Debug, Default)]
pub struct CleanupOptions {
    /// `client_override` was given.
    pub has_client: bool,
    pub sources: Option<Vec<Chan>>,
    pub trash: Option<Chan>,
    pub auto_confirm: bool,
    pub disconnect_client: bool,
}

/// What the cleanup asks of the app, besides the organizer's own steps (the orphan's copy to the trash, its organizer state).
pub trait CleanupHost: OrganizerHost {
    /// The replacement thumbnail's bytes.
    type Cover;
    /// `load_json(CHANNEL_CLEANUP_STATE_FILE, {})`
    fn load_cleanup_state(&self) -> Value;
    /// `channel_cleanup_state_save(state)`
    fn save_cleanup_state(&self, state: &Value);
    /// `ask_yes_no(prompt, default=False)`
    fn ask_yes_no(&self, prompt: &str, default: bool) -> bool;
    /// `organizer_scan_full_channel(client, source)`
    fn scan_channel(&self, source: &Chan) -> Result<CleanupAudit, PyError>;
    /// `client.get_messages(source, ids=id)`, a video read back.
    fn fetch_video(&self, source: &Chan, id: i64) -> Result<Option<CleanupMsg>, PyError>;
    /// `find_source_thumbnail(client, source, video)`
    fn find_source_thumbnail(&self, source: &Chan, video: &CleanupMsg) -> Result<Option<OrgMsg>, PyError>;
    /// `_prepare_manager_video_delivery(client, db, source, video)`: the caption.
    fn prepare_caption(&self, source: &Chan, video: &CleanupMsg) -> Result<String, PyError>;
    /// `_select_manager_thumbnail_with_retry(...)` under its watchdog: the cover (when there is one) and its kind.
    fn select_thumbnail(&self, source: &Chan, video: &CleanupMsg) -> Result<(Option<Self::Cover>, Value), PyError>;
    /// `copy_media_to_destination(client, source, source, video, "VIDEO", ..., cover_bytes=, caption=)`: the new video's id.
    fn copy_video(&self, source: &Chan, video: &CleanupMsg, cover: &Self::Cover, caption: &str) -> Result<i64, PyError>;
    /// `upload_thumbnail_bytes_document(client, source, cover, name)`: the new thumbnail's id.
    fn upload_thumbnail(&self, source: &Chan, cover: &Self::Cover, name: &str) -> Result<i64, PyError>;
    /// `verify_destination_pair(client, source, video_id, thumb_id, expected_video_name=, destination_mode="VIDEO", expected_source=,
    /// require_adjacent=True)`
    fn verify_pair(&self, source: &Chan, video_id: i64, thumb_id: i64, name: &str, expected: &CleanupMsg) -> Result<(bool, String), PyError>;
}

/// Failures Python's `except Exception` lets through.
const STOPPING: [&str; 4] = ["CancelledError", "KeyboardInterrupt", "SystemExit", "GeneratorExit"];

fn runtime(text: impl Into<String>) -> PyError {
    ("RuntimeError".to_string(), text.into())
}

fn no_get(v: &Value) -> PyError {
    ("AttributeError".to_string(), format!("'{}' object has no attribute 'get'", py_type_name(v)))
}

/// `channel_cleanup_state_load()`: the saved state, with what every run needs.
pub fn cleanup_state_load(saved: Value) -> Value {
    let mut state = match saved {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    state.entry("version").or_insert(json!(1));
    state.entry("source_channel_id").or_insert(Value::Null);
    state.entry("source_title").or_insert(json!(""));
    state.entry("items").or_insert(json!({}));
    Value::Object(state)
}

fn object(v: &Value) -> Result<&Map<String, Value>, PyError> {
    v.as_object().ok_or_else(|| no_get(v))
}

/// `table.setdefault(key, {})`, which must be a dict.
fn record<'s>(table: &'s mut Value, key: &str) -> Result<&'s mut Map<String, Value>, PyError> {
    let Value::Object(t) = table else { return Err(no_get(table)) };
    match t.entry(key).or_insert_with(|| json!({})) {
        Value::Object(r) => Ok(r),
        other => Err(no_get(other)),
    }
}

/// A repair the channel still needs.
struct Repair {
    video: CleanupMsg,
    needs_thumb: bool,
    key: String,
}

/// What came of one repair, when it did not fail.
enum Repaired {
    Done,
    /// No caption came and the thumbnail was there: the source is left as it is.
    Unchanged,
}

#[derive(Default)]
struct Counts {
    repairs: i64,
    orphans: i64,
    failed: i64,
    skipped: i64,
}

/// `channel_cleanup_job_main(...)`. Telegram is logged in to unless the client was given, and disconnected at the end when asked.
pub fn channel_cleanup_job_main<H: CleanupHost>(host: &H, startup_errors: &[String], opts: &CleanupOptions) -> Result<(), PyError> {
    if !startup_errors.is_empty() {
        host.print("\nStartup prerequisites are not ready:");
        for problem in startup_errors {
            host.print(&format!("- {problem}"));
        }
        return Ok(());
    }
    let rule = "=".repeat(90);
    for line in [
        format!("\n{rule}"),
        " TELEGRAM CHANNEL CLEANUP".into(),
        rule.clone(),
        "Checks each selected channel for missing-thumbnail/missing-caption videos".into(),
        "and removes orphaned thumbnail/image messages.".into(),
        "Video repair: NEW VIDEO + NEW thumbnail -> verify -> delete old pair.".into(),
        "Orphan removal: COPY TO TRASH -> VERIFY -> delete source.".into(),
    ] {
        host.print(&line);
    }
    let count = py_int_str(py_strip(&host.input("\nHow many source channels? ")?)).unwrap_or(0);
    if count < 1 {
        host.print("Source channel count must be at least 1.");
        return Ok(());
    }
    if !opts.has_client {
        host.login()?;
    }
    let result = run(host, opts, count);
    if opts.disconnect_client {
        host.disconnect();
    }
    result
}

fn run<H: CleanupHost>(host: &H, opts: &CleanupOptions, count: i64) -> Result<(), PyError> {
    host.load_catalog()?;
    let blocked_by = |sources: &[Chan]| sources.iter().map(|s| s.id).collect::<BTreeSet<_>>();
    let (sources, count) = match &opts.sources {
        Some(given) if !given.is_empty() => (given.clone(), given.len() as i64),
        _ => {
            let mut blocked = BTreeSet::new();
            let mut sources = vec![];
            host.print("\nSOURCE CHANNELS");
            for idx in 0..count {
                let source = host.choose_channel(&format!("SOURCE CHANNEL {}", idx + 1), &blocked, None, idx == 0)?;
                blocked.insert(source.id);
                sources.push(source);
            }
            (sources, count)
        }
    };
    let trash = match &opts.trash {
        Some(t) => t.clone(),
        None => host.choose_channel("DESTINATION / TRASH CHANNEL", &blocked_by(&sources), None, false)?,
    };

    let mut state = cleanup_state_load(host.load_cleanup_state());
    state["source_count"] = json!(count);
    state["source_channels"] = json!(sources.iter().map(|s| json!({"id": s.id, "title": channel_display_name(s)})).collect::<Vec<_>>());
    state["trash_destination"] = json!({"id": trash.id, "title": channel_display_name(&trash)});
    state.as_object_mut().unwrap().entry("orphan_items").or_insert(json!({}));
    host.save_cleanup_state(&state);

    let rule = "=".repeat(90);
    host.print(&format!("\n{rule}"));
    host.print(" CLEANUP JOB CONFIGURATION");
    host.print(&rule);
    host.print(&format!("Source channels    : {}", sources.len()));
    for (n, s) in sources.iter().enumerate() {
        host.print(&format!("  {}. {}", n + 1, channel_display_name(s)));
    }
    host.print(&format!("Destination / trash: {}", channel_display_name(&trash)));
    host.print("Processing          : ONE SOURCE CHANNEL AT A TIME");
    host.print("Repair destination  : SAME SOURCE CHANNEL (fresh replacement messages)");
    host.print("Orphan handling     : move orphan image/thumbnail to destination, verify, then delete source");
    if !opts.auto_confirm && !host.ask_yes_no("Proceed with this cleanup job?", false) {
        host.print("Cancelled. No Telegram messages were changed.");
        return Ok(());
    }

    let mut totals = Counts::default();
    let mut organizer = state_load(host.load_state());
    for (i, source) in sources.iter().enumerate() {
        let source_index = i + 1;
        let banner = "#".repeat(96);
        host.print(&format!("\n{banner}"));
        host.print(&format!(" CLEANUP SOURCE CHANNEL {source_index}/{}", sources.len()));
        host.print(&format!(" {}", channel_display_name(source)));
        host.print(&banner);
        state["source_channel_id"] = json!(source.id);
        state["source_title"] = json!(channel_display_name(source));
        host.save_cleanup_state(&state);

        let audit = host.scan_channel(source)?;
        let mut repairs = vec![];
        for video in &audit.videos {
            let vid = video.msg.id;
            let needs_thumb = !audit.matches.iter().any(|(v, _)| *v == vid);
            let needs_caption = py_strip(&video.text).is_empty();
            if !(needs_thumb || needs_caption) {
                continue;
            }
            let key = format!("{}:{vid}", source.id);
            let items = object(&state["items"])?;
            let entry = match items.get(&key).filter(|v| py_truthy(v)) {
                Some(e) => e.clone(),
                None => items.get(&vid.to_string()).cloned().unwrap_or(json!({})),
            };
            let entry = object(&entry)?;
            if !(entry.get("status") == Some(&json!("COMPLETE")) && entry.get("source_deleted").is_some_and(py_truthy)) {
                repairs.push((Repair { video: video.clone(), needs_thumb, key }, needs_caption));
            }
        }
        let mut orphans = vec![];
        for image in &audit.orphan_images {
            let key = format!("{}:{}", source.id, image.id);
            let saved = object(&organizer["orphan_items"])?;
            let rec = match saved.get(&key).filter(|r| !r.is_null()) {
                Some(r) => r.clone(),
                None => saved.get(&image.id.to_string()).cloned().unwrap_or(json!({})),
            };
            if !object(&rec)?.get("source_deleted").is_some_and(py_truthy) {
                orphans.push((image.clone(), key));
            }
        }

        host.print(&format!("\n{rule}"));
        host.print(" CHANNEL CLEANUP PLAN");
        host.print(&rule);
        host.print(&format!("Videos scanned             : {}", thousands(audit.videos.len() as i64)));
        host.print(&format!("Need thumbnail            : {}", thousands(repairs.iter().filter(|r| r.0.needs_thumb).count() as i64)));
        host.print(&format!("Need metadata caption     : {}", thousands(repairs.iter().filter(|r| r.1).count() as i64)));
        host.print(&format!("Repair items              : {}", thousands(repairs.len() as i64)));
        host.print(&format!("Orphan thumbnails/images : {}", thousands(orphans.len() as i64)));
        if repairs.is_empty() && orphans.is_empty() {
            host.print("Nothing requires cleanup in this channel.");
            continue;
        }

        let mut channel = Counts::default();
        let td = tempfile::Builder::new().prefix("archive_x_channel_cleanup_").tempdir().map_err(|e| ("OSError".to_string(), e.to_string()))?;
        let total = repairs.len();
        for (index, (repair, _)) in repairs.iter().enumerate() {
            let vid = repair.video.msg.id;
            let entry = record(&mut state["items"], &repair.key)?;
            if entry.get("status") == Some(&json!("COMPLETE")) && entry.get("source_deleted").is_some_and(py_truthy) {
                continue;
            }
            host.print(&format!("\n[{}/{total}] REPAIR msg={vid} | {}", index + 1, repair.video.msg.safe_video_name()));
            match repair_video(host, &mut state, source, repair) {
                Ok(Repaired::Done) => {
                    channel.repairs += 1;
                    totals.repairs += 1;
                }
                Ok(Repaired::Unchanged) => {}
                Err(e) if STOPPING.contains(&e.0.as_str()) => return Err(e),
                Err((class, text)) if class == "ContactSheetUnavailable" => {
                    channel.skipped += 1;
                    totals.skipped += 1;
                    let entry = record(&mut state["items"], &repair.key)?;
                    entry.insert("status".into(), json!("NEEDS_SNAPSHOTS"));
                    entry.insert("needs_snapshots".into(), json!(true));
                    entry.insert("error".into(), json!(text));
                    host.save_cleanup_state(&state);
                    host.print(&format!("  SKIPPED — NEEDS SNAPSHOTS: {text}"));
                    host.print("  Source retained. Continuing to the next repair item.");
                }
                Err((class, text)) => {
                    channel.failed += 1;
                    totals.failed += 1;
                    let entry = record(&mut state["items"], &repair.key)?;
                    entry.insert("status".into(), json!("ERROR"));
                    entry.insert("error".into(), json!(format!("{class}: {text}")));
                    host.save_cleanup_state(&state);
                    host.print(&format!("  ERROR: {class}: {text}"));
                    host.print("  Source retained. No deletion was attempted until replacement verification.");
                }
            }
        }
        // Orphans are independent items, done once every repair of this channel has finished.
        let total = orphans.len();
        for (index, (image, key)) in orphans.iter().enumerate() {
            let entry = record(&mut organizer["orphan_items"], key)?;
            let status = entry.get("status").cloned().unwrap_or(json!("STARTED"));
            entry.insert("source_channel_id".into(), json!(source.id));
            entry.insert("source_message_id".into(), json!(image.id));
            entry.insert("source_filename".into(), json!(image_filename(image)));
            entry.insert("status".into(), status);
            entry.insert("started_at".into(), json!(host.now()));
            host.save_state(&organizer);
            host.print(&format!("\n[ORPHAN {}/{total}] msg={}", index + 1, image.id));
            match copy_orphan_to_trash_at(host, &mut organizer, key, source, &trash, image, td.path()) {
                Ok(()) => {
                    host.save_state(&organizer);
                    channel.orphans += 1;
                    totals.orphans += 1;
                }
                Err(e) if STOPPING.contains(&e.0.as_str()) => return Err(e),
                Err((class, text)) => {
                    channel.failed += 1;
                    totals.failed += 1;
                    let entry = record(&mut organizer["orphan_items"], key)?;
                    entry.insert("status".into(), json!("ERROR"));
                    entry.insert("error".into(), json!(format!("{class}: {text}")));
                    host.save_state(&organizer);
                    host.print(&format!("  ERROR: {class}: {text}"));
                    host.print("  Source orphan image retained.");
                }
            }
        }
        drop(td);

        host.print(&format!("\n{rule}"));
        host.print(&format!(" CLEANUP SOURCE CHANNEL {source_index}/{} COMPLETE", sources.len()));
        host.print(&rule);
        host.print(&format!("Source channel      : {}", channel_display_name(source)));
        host.print(&format!("Successful actions  : {}", thousands(channel.repairs + channel.orphans)));
        host.print(&format!("Failed actions      : {}", thousands(channel.failed)));
        host.print(&format!("Skipped — needs snapshots: {}", thousands(channel.skipped)));
        host.print("Next source channel starts only after this channel is complete.");
    }

    host.print(&format!("\n{rule}"));
    host.print(" TELEGRAM CHANNEL CLEANUP COMPLETE");
    host.print(&rule);
    host.print(&format!("Source channels     : {}", sources.len()));
    host.print(&format!("Video repairs       : {}", thousands(totals.repairs)));
    host.print(&format!("Orphans removed     : {}", thousands(totals.orphans)));
    host.print(&format!("Failed actions      : {}", thousands(totals.failed)));
    host.print(&format!("Skipped — needs snapshots: {}", thousands(totals.skipped)));
    host.print("Processing model    : one source channel at a time");
    Ok(())
}

/// One video posted again with a fresh thumbnail and caption, checked, then the old pair deleted.
fn repair_video<H: CleanupHost>(host: &H, state: &mut Value, source: &Chan, repair: &Repair) -> Result<Repaired, PyError> {
    let vid = repair.video.msg.id;
    let Some(fresh) = host.fetch_video(source, vid)?.filter(|f| video_candidate_message(&f.msg)) else {
        return Err(runtime("source video no longer exists or is no longer a video"));
    };
    // A thumbnail that cannot be found is no thumbnail: the old video is deleted on its own.
    let old_thumb = match host.find_source_thumbnail(source, &fresh) {
        Ok(t) => t,
        Err(e) if STOPPING.contains(&e.0.as_str()) => return Err(e),
        Err(_) => None,
    };
    let caption = host.prepare_caption(source, &fresh)?;
    if caption.is_empty() && !repair.needs_thumb {
        host.print("  Metadata provider produced no caption; leaving source unchanged.");
        return Ok(Repaired::Unchanged);
    }
    let name = fresh.msg.safe_video_name();
    let (cover, kind) = host.select_thumbnail(source, &fresh)?;
    let Some(cover) = cover else { return Err(runtime("Could not generate a usable replacement thumbnail")) };
    let new_video = host.copy_video(source, &fresh, &cover, &caption)?;
    let new_thumb = host.upload_thumbnail(source, &cover, &name)?;
    let (ok, reason) = host.verify_pair(source, new_video, new_thumb, &name, &fresh)?;
    if !ok {
        return Err(runtime(format!("replacement pair verification failed: {reason}")));
    }
    let verified = host.fetch_video(source, new_video)?;
    if verified.map(|v| py_strip(&v.text).to_string()).unwrap_or_default() != py_strip(&caption) {
        return Err(runtime("replacement caption verification failed"));
    }
    let mut old_ids = vec![vid];
    if let Some(t) = &old_thumb {
        old_ids.push(t.id);
    }
    host.delete_after_verify(source, &old_ids)?;
    let entry = record(&mut state["items"], &repair.key)?;
    for (k, v) in [
        ("source_channel_id", json!(source.id)),
        ("source_message_id", json!(vid)),
        ("old_thumbnail_id", json!(old_thumb.as_ref().map(|t| t.id))),
        ("destination_video_id", json!(new_video)),
        ("destination_thumbnail_id", json!(new_thumb)),
        ("caption", json!(caption)),
        ("thumbnail_kind", kind),
        ("source_ids_deleted", json!(old_ids)),
        ("source_deleted", json!(true)),
        ("status", json!("COMPLETE")),
        ("error", Value::Null),
    ] {
        entry.insert(k.into(), v);
    }
    host.save_cleanup_state(state);
    host.print(&format!(
        "  REPLACEMENT VERIFIED: video={new_video}, thumbnail={new_thumb}; old=[{}] deleted",
        old_ids.iter().map(i64::to_string).collect::<Vec<_>>().join(", ")
    ));
    Ok(Repaired::Done)
}
