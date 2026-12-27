//! The channel organizer's repair, trash and entry steps (`media_manager/mm_channel_organizer.py`: `organizer_verify_repair_pair`,
//! `organizer_copy_and_repair_video`, `organizer_copy_orphan_to_trash`, `telegram_channel_organizer_main`).
//!
//! A video without a thumbnail is sent again to the repair channel (no forwarding tag), a thumbnail is made from its own bytes and
//! posted right after it as a JPG document, and the pair is checked there before the source video is deleted. An orphan picture is
//! copied to the trash channel as a document, checked, then deleted from the source. Every step is saved as it happens, so a run that
//! stops resumes where it left off, and an item that fails stays in the source for the next run.

use std::collections::BTreeSet;
use std::path::Path;

use ax_config::pyfmt::{py_int_str, py_truthy, py_type_name};
use serde_json::{json, Map, Value};

use crate::duplicate_finder::{channel_display_name, Chan};
use crate::organizer::{image_filename, state_load, thumbnail_filename_matches, video_candidate_message, Audit, OrgMsg};
use crate::thumbnail_capture::PyError;
use crate::thumbnail_entry::thumbnail_name_for_video;

/// What the organizer asks of the app.
pub trait OrganizerHost {
    /// `print(line)`
    fn print(&self, line: &str);
    /// `load_json(ORGANIZER_STATE_FILE, {})` (`None` when there is none).
    fn load_state(&self) -> Option<Value>;
    /// `save_json(ORGANIZER_STATE_FILE, state)`
    fn save_state(&self, state: &Value);
    /// `ORGANIZER_STATE_FILE`, as printed.
    fn state_file(&self) -> String;
    /// `login_and_get_client(load_json(CONFIG_FILE, {}))`
    fn login(&self) -> Result<(), PyError>;
    /// `client.get_me()`: the account's first name and user name.
    fn get_me(&self) -> Result<(Option<String>, Option<String>), PyError>;
    /// `load_channel_catalog(client)`
    fn load_catalog(&self) -> Result<(), PyError>;
    /// `choose_channel_from_catalog(client, catalog, label, blocked_ids=, source_id=, show_catalog=)`
    fn choose_channel(&self, label: &str, blocked: &BTreeSet<i64>, source_id: Option<i64>, show_catalog: bool) -> Result<Chan, PyError>;
    /// `organizer_scan_full_channel(client, source)`
    fn scan(&self, source: &Chan) -> Result<Audit, PyError>;
    /// `input(prompt)`
    fn input(&self, prompt: &str) -> Result<String, PyError>;
    /// `time.strftime("%Y-%m-%dT%H:%M:%S")`
    fn now(&self) -> String;
    /// `forward_without_tag_safe(client, destination, source, video)`: the copy's message id.
    fn forward_without_tag(&self, destination: &Chan, source: &Chan, video: &OrgMsg) -> Result<i64, PyError>;
    /// `generate_thumbnail_with_timeout(client, source, video, tempdir)`: writes the thumbnail into `tempdir`.
    fn generate_thumbnail(&self, source: &Chan, video: &OrgMsg, tempdir: &Path) -> Result<(), PyError>;
    /// `upload_thumbnail_document(client, destination, path)`: the posted message's id.
    fn upload_thumbnail_document(&self, destination: &Chan, path: &Path) -> Result<i64, PyError>;
    /// `client.get_messages(chan, ids=id)`
    fn get_message(&self, chan: &Chan, id: i64) -> Result<Option<OrgMsg>, PyError>;
    /// `delete_source_after_verify(client, source, ids)`
    fn delete_after_verify(&self, source: &Chan, ids: &[i64]) -> Result<(), PyError>;
    /// `copy_existing_thumbnail(client, trash, source, image, name, tempdir)`: the copy's message id.
    fn copy_existing_thumbnail(&self, trash: &Chan, source: &Chan, image: &OrgMsg, name: &str, tempdir: &Path) -> Result<i64, PyError>;
    /// `client.disconnect()` (what it raises is ignored).
    fn disconnect(&self);
}

fn runtime(text: impl Into<String>) -> PyError {
    ("RuntimeError".to_string(), text.into())
}

/// `organizer_verify_repair_pair(client, destination, video_id, thumb_id, expected_name)`: the video (or video document) and, right
/// after it, its thumbnail as an image document with the video's thumbnail name.
/// The ids are as saved (Python's `int()` of them fails inside the fetch).
pub fn verify_repair_pair<H: OrganizerHost>(host: &H, destination: &Chan, video_id: &Value, thumb_id: &Value, expected_name: &str) -> (bool, String) {
    if !py_truthy(video_id) || !py_truthy(thumb_id) {
        return (false, "missing destination message IDs".into());
    }
    let fetched = saved_int(video_id)
        .and_then(|id| host.get_message(destination, id))
        .and_then(|v| Ok((v, host.get_message(destination, saved_int(thumb_id)?)?)));
    let (video, thumb) = match fetched {
        Ok(pair) => pair,
        Err((class, text)) => return (false, format!("destination fetch failed: {class}: {text}")),
    };
    let Some(video) = video.filter(|v| v.id != 0) else { return (false, "destination video/document not found".into()) };
    let Some(thumb) = thumb.filter(|t| t.id != 0) else { return (false, "destination thumbnail not found".into()) };
    if Some(thumb.id) != video.id.checked_add(1) {
        return (false, format!("thumbnail is not immediately after media (video={}, thumb={})", video.id, thumb.id));
    }
    if !video_candidate_message(&video) {
        return (false, "destination media is not a Telegram video or video-document".into());
    }
    let actual = video.safe_video_name();
    if actual.to_lowercase() != expected_name.to_lowercase() {
        return (false, format!("video filename mismatch: expected={expected_name}, actual={actual}"));
    }
    if thumb.document.is_none() || thumb.photo {
        return (false, "destination thumbnail is not an image DOCUMENT".into());
    }
    let thumb_name = thumb.file.as_ref().and_then(|f| f.name.clone()).unwrap_or_default();
    // `expected_name` is a safe video name, so it always has a last part.
    if !thumbnail_filename_matches(expected_name, &thumb_name).unwrap_or(false) {
        let shown = if thumb_name.is_empty() { "[none]" } else { &thumb_name };
        return (false, format!("thumbnail filename mismatch: expected for {expected_name}, actual={shown}"));
    }
    (true, "video/video-document + thumbnail pair verified".into())
}

/// The saved record `state[section][key]` (made by the run before anything else).
fn entry<'a>(state: &'a mut Value, section: &str, key: &str) -> &'a mut Map<String, Value> {
    state[section][key].as_object_mut().expect("the run makes the record first")
}

/// `int(x)` of a saved message id.
fn saved_int(v: &Value) -> Result<i64, PyError> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)).ok_or_else(|| ("OverflowError".into(), "cannot convert".into())),
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::String(s) => py_int_str(s).map_err(|_| ("ValueError".into(), format!("invalid literal for int() with base 10: {}", ax_config::pyfmt::py_repr_str(s)))),
        other => Err(("TypeError".into(), format!("int() argument must be a string, a bytes-like object or a real number, not '{}'", py_type_name(other)))),
    }
}

/// A saved id when it is truthy.
fn saved(rec: &Map<String, Value>, field: &str) -> Option<Value> {
    rec.get(field).filter(|v| py_truthy(v)).cloned()
}

/// `organizer_copy_and_repair_video(client, source, destination, video, state_entry, tempdir)`, the record being
/// `state["items"][str(video.id)]`.
pub fn copy_and_repair_video<H: OrganizerHost>(host: &H, state: &mut Value, source: &Chan, destination: &Chan, video: &OrgMsg, tempdir: &Path) -> Result<(), PyError> {
    let vid = video.id;
    let key = vid.to_string();
    let name = video.safe_video_name();
    host.print(&format!("\nREPAIR VIDEO | msg={vid} | {name}"));
    host.print(&format!("  Source      : {}", channel_display_name(source)));
    host.print(&format!("  Destination : {}", channel_display_name(destination)));
    let rec = entry(state, "items", &key);
    let mut dest_video = saved(rec, "destination_video_id");
    let mut dest_thumb = saved(rec, "destination_thumbnail_id");
    if dest_video.is_none() {
        host.print("  Copying source media without forwarding tags...");
        let id = host.forward_without_tag(destination, source, video)?;
        let rec = entry(state, "items", &key);
        rec.insert("destination_video_id".into(), json!(id));
        rec.insert("status".into(), json!("VIDEO_COPIED"));
        host.save_state(state);
        dest_video = Some(json!(id));
    }
    let thumb_path = tempdir.join(thumbnail_name_for_video(&name));
    if dest_thumb.is_none() {
        host.print("  Generating thumbnail from actual video bytes...");
        host.generate_thumbnail(source, video, tempdir)?;
        if !std::fs::metadata(&thumb_path).is_ok_and(|m| m.len() > 0) {
            return Err(runtime("Thumbnail generation produced no usable JPEG"));
        }
        host.print(&format!("  Uploading thumbnail DOCUMENT: {}", thumb_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
        let id = host.upload_thumbnail_document(destination, &thumb_path)?;
        let rec = entry(state, "items", &key);
        rec.insert("destination_thumbnail_id".into(), json!(id));
        rec.insert("status".into(), json!("PAIR_COPIED"));
        host.save_state(state);
        dest_thumb = Some(json!(id));
    }
    let shown = |v: &Option<Value>| v.as_ref().map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).unwrap_or_default();
    let (ok, reason) = verify_repair_pair(host, destination, dest_video.as_ref().unwrap(), dest_thumb.as_ref().unwrap(), &name);
    if !ok {
        let rec = entry(state, "items", &key);
        rec.insert("status".into(), json!("DESTINATION_VERIFY_FAILED"));
        rec.insert("error".into(), json!(reason));
        host.save_state(state);
        return Err(runtime(format!("Destination verification failed: {reason}")));
    }
    host.print(&format!("  DESTINATION VERIFIED: video={}, thumbnail={}", shown(&dest_video), shown(&dest_thumb)));
    host.delete_after_verify(source, &[vid])?;
    let rec = entry(state, "items", &key);
    rec.insert("source_deleted".into(), json!(true));
    rec.insert("status".into(), json!("COMPLETE"));
    rec.remove("error");
    host.save_state(state);
    host.print(&format!("  SOURCE VIDEO DELETED: {vid}"));
    Ok(())
}

/// `organizer_copy_orphan_to_trash(client, source, trash, image, state_entry, tempdir)`, the record being
/// `state["orphan_items"][str(image.id)]`.
pub fn copy_orphan_to_trash<H: OrganizerHost>(host: &H, state: &mut Value, source: &Chan, trash: &Chan, image: &OrgMsg, tempdir: &Path) -> Result<(), PyError> {
    copy_orphan_to_trash_at(host, state, &image.id.to_string(), source, trash, image, tempdir)
}

/// `organizer_copy_orphan_to_trash` with the record at `state["orphan_items"][key]` (the channel cleanup keys it by channel too).
pub fn copy_orphan_to_trash_at<H: OrganizerHost>(host: &H, state: &mut Value, key: &str, source: &Chan, trash: &Chan, image: &OrgMsg, tempdir: &Path) -> Result<(), PyError> {
    let iid = image.id;
    let key = key.to_string();
    let name = image_filename(image);
    let kind = if image.photo { "PHOTO" } else { "IMAGE DOCUMENT" };
    host.print(&format!("\nORPHAN IMAGE | {kind} | msg={iid} | {}", if name.is_empty() { "[anonymous photo]" } else { &name }));
    host.print(&format!("  Source : {}", channel_display_name(source)));
    host.print(&format!("  Trash  : {}", channel_display_name(trash)));
    let dest_id = match saved(entry(state, "orphan_items", &key), "destination_message_id") {
        Some(v) => saved_int(&v)?,
        None => {
            let id = host.copy_existing_thumbnail(trash, source, image, if name.is_empty() { "orphan_thumbnail.jpg" } else { &name }, tempdir)?;
            let rec = entry(state, "orphan_items", &key);
            rec.insert("destination_message_id".into(), json!(id));
            rec.insert("status".into(), json!("COPIED"));
            host.save_state(state);
            id
        }
    };
    let fail = |state: &mut Value, error: &str, raised: &str| -> PyError {
        let rec = entry(state, "orphan_items", &key);
        rec.insert("status".into(), json!("TRASH_VERIFY_FAILED"));
        rec.insert("error".into(), json!(error));
        host.save_state(state);
        runtime(format!("Trash destination verification failed: {raised}"))
    };
    let Some(check) = host.get_message(trash, dest_id)?.filter(|m| m.id != 0) else {
        return Err(fail(state, "Trash destination message could not be fetched", "message not found"));
    };
    if check.document.is_none() || check.photo {
        return Err(fail(state, "Trash copy is not an image DOCUMENT", "not a document"));
    }
    host.delete_after_verify(source, &[iid])?;
    let rec = entry(state, "orphan_items", &key);
    rec.insert("source_deleted".into(), json!(true));
    rec.insert("status".into(), json!("COMPLETE"));
    rec.remove("error");
    host.save_state(state);
    host.print(&format!("  SOURCE ORPHAN THUMBNAIL DELETED: {iid}"));
    Ok(())
}

/// `telegram_channel_organizer_main`'s keywords.
#[derive(Clone, Debug, Default)]
pub struct OrganizerOptions {
    /// `client_override` was given.
    pub has_client: bool,
    pub source: Option<Chan>,
    pub repair: Option<Chan>,
    pub trash: Option<Chan>,
    pub auto_confirm: bool,
    pub disconnect_client: bool,
}

fn commas(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Whether `state[section][str(id)]` records the source as deleted (`.get` on what is not a dict raises, as in Python).
fn already_deleted(state: &Value, section: &str, id: i64) -> Result<bool, PyError> {
    let no_get = |v: &Value| ("AttributeError".to_string(), format!("'{}' object has no attribute 'get'", py_type_name(v)));
    let items = &state[section];
    let Some(items) = items.as_object() else { return Err(no_get(items)) };
    match items.get(&id.to_string()) {
        None => Ok(false),
        Some(Value::Object(rec)) => Ok(rec.get("source_deleted").is_some_and(py_truthy)),
        Some(other) => Err(no_get(other)),
    }
}

/// The record for `id` under `section`, made when missing and stamped as started.
fn start_record(state: &mut Value, section: &str, id: i64, filename: String, now: String) {
    let rec = state[section].as_object_mut().expect("checked by already_deleted").entry(id.to_string()).or_insert_with(|| json!({}));
    let rec = rec.as_object_mut().expect("checked by already_deleted");
    let status = rec.get("status").cloned().unwrap_or(json!("STARTED"));
    rec.insert("source_message_id".into(), json!(id));
    rec.insert("source_filename".into(), json!(filename));
    rec.insert("status".into(), status);
    rec.insert("started_at".into(), json!(now));
}

fn record_error(state: &mut Value, section: &str, id: i64, (class, text): &PyError) {
    let rec = entry(state, section, &id.to_string());
    rec.insert("status".into(), json!("ERROR"));
    rec.insert("error".into(), json!(format!("{class}: {text}")));
}

/// `telegram_channel_organizer_main(...)`: the account, the source, repair and trash channels, the audit, a confirmation, then each
/// missing-thumbnail video repaired and each orphan picture trashed, with a summary. A failure stops the run with `FATAL ERROR`; an
/// interrupt (`KeyboardInterrupt`) stops it with what was done kept in the state.
pub fn organizer_main<H: OrganizerHost>(host: &H, opts: &OrganizerOptions) {
    let rule = "=".repeat(100);
    for line in [
        rule.as_str(),
        " TELEGRAM CHANNEL ORGANIZER",
        rule.as_str(),
        "Purpose:",
        "  • Audit the ENTIRE channel history.",
        "  • Find VIDEO and VIDEO-DOCUMENT messages without a companion thumbnail.",
        "  • Copy missing-thumbnail videos to a repair destination and generate a real thumbnail.",
        "  • Verify destination video + thumbnail before deleting the source video.",
        "  • Move orphan image DOCUMENTS and unmatched Telegram PHOTO messages to a trash channel, verify, then delete source.",
    ] {
        host.print(line);
    }
    let mut state = state_load(host.load_state());
    let owns_client = !opts.has_client;
    let mut connected = opts.has_client;
    let result = run(host, opts, &mut state, &mut connected);
    match result {
        Ok(()) => {}
        Err((class, _)) if class == "KeyboardInterrupt" => host.print("\nStopped by user. Completed verified actions remain recorded in state."),
        Err((class, text)) => host.print(&format!("\nFATAL ERROR: {class}: {text}")),
    }
    if connected && opts.disconnect_client && owns_client {
        host.disconnect();
    }
}

fn run<H: OrganizerHost>(host: &H, opts: &OrganizerOptions, state: &mut Value, connected: &mut bool) -> Result<(), PyError> {
    if !opts.has_client {
        host.login()?;
        *connected = true;
    }
    let (first, user) = host.get_me()?;
    let me = [first, user].into_iter().flatten().find(|s| !s.is_empty()).unwrap_or_else(|| "account".into());
    host.print(&format!("\nLogged in as: {me}"));
    if opts.source.is_none() {
        host.load_catalog()?;
        host.print("\nChannel list is loaded ONCE. Channel numbers remain fixed for this run.");
    }
    let source = match &opts.source {
        Some(c) => c.clone(),
        None => host.choose_channel("SOURCE", &BTreeSet::new(), None, true)?,
    };
    let repair = match &opts.repair {
        Some(c) => c.clone(),
        None => host.choose_channel("REPAIR DESTINATION", &BTreeSet::new(), None, false)?,
    };
    let trash = match &opts.trash {
        Some(c) => c.clone(),
        None => host.choose_channel("TRASH DESTINATION", &BTreeSet::from([source.id, repair.id]), Some(source.id), false)?,
    };
    state["source_channel_id"] = json!(source.id);
    state["source_title"] = json!(channel_display_name(&source));
    state["repair_destination"] = json!({"id": repair.id, "title": channel_display_name(&repair)});
    state["trash_destination"] = json!({"id": trash.id, "title": channel_display_name(&trash)});
    host.save_state(state);

    let rule = "=".repeat(100);
    host.print(&format!("\n{rule}"));
    host.print(" CONFIGURATION");
    host.print(&rule);
    host.print(&format!("Source            : {}", channel_display_name(&source)));
    host.print(&format!("Repair destination: {}", channel_display_name(&repair)));
    host.print(&format!("Trash destination : {}", channel_display_name(&trash)));
    host.print("Source deletion   : ONLY after destination verification");
    host.print("Scan               : ENTIRE channel, oldest -> newest");

    let audit = host.scan(&source)?;
    let stats = audit.stats.clone();
    let mut pending_missing = vec![];
    for v in &audit.missing {
        if !already_deleted(state, "items", v.id)? {
            pending_missing.push(v.clone());
        }
    }
    let mut pending_orphans = vec![];
    for x in audit.orphan_images() {
        if !already_deleted(state, "orphan_items", x.id)? {
            pending_orphans.push(x);
        }
    }
    host.print(&format!("\n{rule}"));
    host.print(" ACTION SUMMARY");
    host.print(&rule);
    host.print(&format!("Videos with existing thumbnail : {}  -> leave in place", commas(stats.matched)));
    host.print(&format!("Videos missing thumbnail       : {}  -> repair + verify + delete source", commas(pending_missing.len())));
    host.print(&format!("Orphan image documents/photos : {}  -> trash + verify + delete source", commas(pending_orphans.len())));
    if pending_missing.is_empty() && pending_orphans.is_empty() {
        host.print("\nNothing requires action.");
        return Ok(());
    }
    let answer = if opts.auto_confirm {
        "y".to_string()
    } else {
        let prompt = format!(
            "\nProcess {} item(s)? Only verified destination copies will be deleted from source. [y/N]: ",
            commas(pending_missing.len() + pending_orphans.len())
        );
        ax_config::pyfmt::py_strip(&host.input(&prompt)?).to_lowercase()
    };
    if answer != "y" && answer != "yes" {
        host.print("Cancelled. No Telegram messages were changed.");
        return Ok(());
    }

    let (mut success, mut failed) = (0usize, 0usize);
    let td = tempfile::Builder::new().prefix("telegram_channel_organizer_").tempdir().map_err(|e| ("OSError".to_string(), e.to_string()))?;
    for (index, video) in pending_missing.iter().enumerate() {
        start_record(state, "items", video.id, video.safe_video_name(), host.now());
        host.save_state(state);
        host.print(&format!("\n[{}/{}] Missing-thumbnail video", index + 1, pending_missing.len()));
        match copy_and_repair_video(host, state, &source, &repair, video, td.path()) {
            Ok(()) => success += 1,
            Err(e) if e.0 == "KeyboardInterrupt" => return Err(e),
            Err(e) => {
                failed += 1;
                record_error(state, "items", video.id, &e);
                host.save_state(state);
                host.print(&format!("  ERROR: {}: {}", e.0, e.1));
                host.print("  Source video retained.");
            }
        }
    }
    for (index, image) in pending_orphans.iter().enumerate() {
        start_record(state, "orphan_items", image.id, image_filename(image), host.now());
        host.save_state(state);
        host.print(&format!("\n[ORPHAN {}/{}]", index + 1, pending_orphans.len()));
        match copy_orphan_to_trash(host, state, &source, &trash, image, td.path()) {
            Ok(()) => success += 1,
            Err(e) if e.0 == "KeyboardInterrupt" => return Err(e),
            Err(e) => {
                failed += 1;
                record_error(state, "orphan_items", image.id, &e);
                host.save_state(state);
                host.print(&format!("  ERROR: {}: {}", e.0, e.1));
                host.print("  Source thumbnail retained.");
            }
        }
    }
    drop(td);

    host.print(&format!("\n{rule}"));
    host.print(" TELEGRAM CHANNEL ORGANIZER COMPLETE");
    host.print(&rule);
    host.print(&format!("Messages scanned            : {}", commas(usize::try_from(stats.messages_scanned).unwrap_or(0))));
    host.print(&format!("Videos found                : {}", commas(stats.videos)));
    host.print(&format!("Videos already paired       : {}", commas(stats.matched)));
    host.print(&format!("Missing-thumbnail videos    : {}", commas(stats.missing)));
    host.print(&format!("Orphan image documents/photos: {}", commas(stats.orphan_images)));
    host.print(&format!("  ├─ Named image documents    : {}", commas(stats.orphan_named_docs)));
    host.print(&format!("  └─ Telegram PHOTO messages  : {}", commas(stats.orphan_photos)));
    host.print(&format!("Successful actions          : {}", commas(success)));
    host.print(&format!("Failed actions              : {}", commas(failed)));
    host.print(&format!("State file                  : {}", host.state_file()));
    if failed > 0 {
        host.print("Failed items remain in source and can be retried on the next run.");
    }
    Ok(())
}
