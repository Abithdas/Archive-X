//! The Media Manager's duplicate finder (`media_manager/mm_duplicate_finder.py`): every duplicate a channel scan found is copied to a
//! trash channel, the copy checked, and only then the source deleted, with each step saved so that a run that stops can resume.
//!
//! A duplicate pair (a video and the thumbnail after it) goes to the trash as a pair: the video, then the thumbnail as the very next
//! message. A video is sent again from Telegram's own copy, with no caption; a photo or image file is copied as a document. A copy
//! counts only when the trash really has it: the same kind, the same name for a video, and the same size when both sizes are known.
//! The source is deleted after that, and the run checks that Telegram no longer returns it.
//!
//! The scan, the copies, Telegram's reads and deletes, the prompts and the state file are a [`DupHost`]'s.

use std::collections::BTreeSet;

use serde_json::{json, Map, Value};

use crate::media_manager::safe_video_name;
use crate::thumbnail_capture::PyError;

fn runtime(text: impl Into<String>) -> PyError {
    ("RuntimeError".into(), text.into())
}

/// What the duplicate finder reads of a message.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub id: i64,
    /// `is_video_message(message)`
    pub video: bool,
    /// A photo (`message.photo`).
    pub photo: bool,
    /// A document (`message.document`).
    pub document: bool,
    /// `message.file.name` (`None` with no file).
    pub file_name: Option<String>,
    /// `message_size(message)`: `message.file.size`, 0 when unknown.
    pub size: i64,
}

/// `duplicate_destination_filename(message)`: a video's safe name, else the file's name or `telegram_image_{id}.jpg`.
pub fn destination_filename(m: &Item) -> String {
    if m.video {
        return safe_video_name(m.file_name.as_deref(), m.id);
    }
    match m.file_name.as_deref() {
        Some(name) if !name.is_empty() => name.to_string(),
        _ => format!("telegram_image_{}.jpg", m.id),
    }
}

/// A channel the run reads or writes.
#[derive(Clone, Debug, PartialEq)]
pub struct Chan {
    pub id: i64,
    pub title: Option<String>,
    pub username: Option<String>,
}

/// `channel_display_name(entity)`: its title, else its username, else its id.
pub fn channel_display_name(c: &Chan) -> String {
    c.title.clone().filter(|t| !t.is_empty()).or_else(|| c.username.clone().filter(|u| !u.is_empty())).unwrap_or_else(|| c.id.to_string())
}

/// One duplicate the scan found: `PAIR_DUPLICATE` (a video and its thumbnail) or a single message.
#[derive(Clone, Debug, PartialEq)]
pub struct Action {
    pub kind: String,
    pub message_ids: Vec<i64>,
    pub video: Option<Item>,
    pub thumbnail: Option<Item>,
    pub reason: String,
}

/// `duplicate_scan(client, source)`: the duplicates and how many messages were read.
#[derive(Clone, Debug, PartialEq)]
pub struct Audit {
    pub actions: Vec<Action>,
    pub messages_scanned: i64,
}

/// What the duplicate finder asks of the app.
pub trait DupHost {
    /// `STARTUP_IMPORT_ERRORS`
    fn startup_errors(&self) -> Vec<String>;
    /// `print(line)`
    fn print(&self, line: &str);
    /// `load_json(DUPLICATE_STATE_FILE, {})`
    fn load_state(&self) -> Value;
    /// `save_json(DUPLICATE_STATE_FILE, state)`
    fn save_state(&self, state: &Value);
    /// `login_and_get_client(load_json(CONFIG_FILE, {}))`
    fn login(&self) -> Result<(), PyError>;
    /// `load_channel_catalog(client)`
    fn load_catalog(&self) -> Result<(), PyError>;
    /// `choose_channel_from_catalog(client, catalog, label, blocked_ids=, show_catalog=, source_id=)`
    fn choose_channel(&self, label: &str, blocked: &BTreeSet<i64>, show_catalog: bool, source_id: Option<i64>) -> Result<Chan, PyError>;
    /// `input(prompt)`
    fn input(&self, prompt: &str) -> Result<String, PyError>;
    /// `ask_yes_no(prompt, default=)`
    fn ask_yes_no(&self, prompt: &str, default: bool) -> Result<bool, PyError>;
    /// `duplicate_scan(client, source)`
    fn scan(&self, source: &Chan) -> Result<Audit, PyError>;
    /// `copy_thumbnail_as_document_canonical(client, trash, source, message, name, tempdir)`: the copy's message id.
    fn copy_as_document(&self, source: &Chan, trash: &Chan, m: &Item, name: &str) -> Result<i64, PyError>;
    /// `forward_without_tag_safe(client, trash, source, message)`: the copy's message id.
    fn forward_without_tag(&self, source: &Chan, trash: &Chan, m: &Item) -> Result<i64, PyError>;
    /// `client.get_messages(trash, ids=id)`
    fn get_message(&self, chan: &Chan, id: i64) -> Result<Option<Item>, PyError>;
    /// `client.get_messages(source, ids=[...])`
    fn get_messages(&self, chan: &Chan, ids: &[i64]) -> Result<Vec<Option<Item>>, PyError>;
    /// `delete_source_after_verify(client, source, ids)`
    fn delete_after_verify(&self, source: &Chan, ids: &[i64]) -> Result<(), PyError>;
    /// `time.strftime("%Y-%m-%dT%H:%M:%S")`
    fn now(&self) -> String;
    /// `client.disconnect()` (what it raises is ignored).
    fn disconnect(&self);
}

/// `duplicate_copy_to_trash(...)`: a photo as a document named after its id, a video sent again, anything else as a document.
pub fn copy_to_trash<H: DupHost>(host: &H, source: &Chan, trash: &Chan, m: &Item) -> Result<i64, PyError> {
    if m.photo {
        return host.copy_as_document(source, trash, m, &format!("telegram_photo_{}.jpg", m.id));
    }
    if m.video {
        return host.forward_without_tag(source, trash, m);
    }
    host.copy_as_document(source, trash, m, &destination_filename(m))
}

/// `duplicate_verify_copy(...)`: whether the trash's message is a faithful copy of the source's, and why not.
pub fn verify_copy<H: DupHost>(host: &H, trash: &Chan, destination_id: i64, source: &Item) -> (bool, String) {
    let check = match host.get_message(trash, destination_id) {
        Ok(c) => c,
        Err((class, text)) => return (false, format!("destination fetch failed: {class}: {text}")),
    };
    let Some(check) = check.filter(|c| c.id != 0) else { return (false, "destination message not found".into()) };
    let sizes_differ = source.size != 0 && check.size != 0 && source.size != check.size;
    if source.video {
        if !check.video {
            return (false, "destination is not a video/video-document".into());
        }
        let name = |m: &Item| safe_video_name(m.file_name.as_deref(), m.id).to_lowercase();
        if name(&check) != name(source) {
            return (false, "destination filename mismatch".into());
        }
        if sizes_differ {
            return (false, "destination video size mismatch".into());
        }
    } else {
        if check.photo {
            return (false, "destination thumbnail is still a PHOTO".into());
        }
        if !check.document {
            return (false, "destination thumbnail is not a document".into());
        }
        if sizes_differ {
            return (false, "destination thumbnail size mismatch".into());
        }
    }
    (true, "verified".into())
}

/// `duplicate_verify_pair(...)`: the thumbnail right after the video, and both faithful copies.
pub fn verify_pair<H: DupHost>(host: &H, trash: &Chan, video: &Item, thumb: &Item, video_id: i64, thumb_id: i64) -> (bool, String) {
    if thumb_id != video_id + 1 {
        return (false, "thumbnail is not immediately after video".into());
    }
    let (ok, reason) = verify_copy(host, trash, video_id, video);
    if !ok {
        return (false, format!("video verification failed: {reason}"));
    }
    let (ok, reason) = verify_copy(host, trash, thumb_id, thumb);
    if !ok {
        return (false, format!("thumbnail verification failed: {reason}"));
    }
    (true, "video + thumbnail pair verified".into())
}

/// `duplicate_state_load()`: the saved state (an empty one for anything but an object), with its version and actions.
pub fn state_load<H: DupHost>(host: &H) -> Value {
    let mut state = match host.load_state() {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    state.entry("version").or_insert(json!(2));
    state.entry("actions").or_insert(json!({}));
    Value::Object(state)
}

fn ids_key(ids: &[i64]) -> String {
    let mut sorted = ids.to_vec();
    sorted.sort();
    sorted.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
}

/// The saved record of the action `key` (made by `duplicate_move` before anything else).
fn record_of<'a>(state: &'a mut Value, key: &str) -> Result<&'a mut Value, PyError> {
    Ok(actions_of(state)?.get_mut(key).expect("set above"))
}

fn actions_of(state: &mut Value) -> Result<&mut Map<String, Value>, PyError> {
    state.get_mut("actions").and_then(Value::as_object_mut).ok_or_else(|| ("AttributeError".to_string(), "'actions' is not a dict".to_string()))
}

/// `int(x)` of a saved destination id.
fn saved_id(v: &Value) -> Result<i64, PyError> {
    v.as_i64().ok_or_else(|| {
        (
            "TypeError".to_string(),
            format!("int() argument must be a string, a bytes-like object or a real number, not '{}'", ax_config::pyfmt::py_type_name(v)),
        )
    })
}

/// `duplicate_move(...)`: copies one duplicate to the trash (resuming from the saved copies), checks it, deletes the source and checks
/// that it is gone, saving the state after each step. `Ok(true)` once done (at once for one already done).
pub fn duplicate_move<H: DupHost>(host: &H, source: &Chan, trash: &Chan, action: &Action, state: &mut Value) -> Result<bool, PyError> {
    let key = ids_key(&action.message_ids);
    let fresh = json!({"type": action.kind, "source_message_ids": action.message_ids, "status": "STARTED"});
    let record = actions_of(state)?.entry(key.clone()).or_insert(fresh);
    if record.get("source_deleted").is_some_and(ax_config::pyfmt::py_truthy) {
        return Ok(true);
    }
    let mut dest_ids: Vec<i64> = match record.get("destination_message_ids") {
        Some(Value::Array(a)) => a.iter().map(saved_id).collect::<Result<_, _>>()?,
        _ => vec![],
    };
    let set_dest = |state: &mut Value, ids: &[i64]| -> Result<(), PyError> {
        record_of(state, &key)?["destination_message_ids"] = json!(ids);
        host.save_state(state);
        Ok(())
    };
    let (ok, reason) = if action.kind == "PAIR_DUPLICATE" {
        let missing = || ("TypeError".to_string(), "'NoneType' object has no attribute 'id'".to_string());
        let video = action.video.as_ref().ok_or_else(missing)?;
        let thumb = action.thumbnail.as_ref().ok_or_else(missing)?;
        if dest_ids.is_empty() {
            dest_ids = vec![copy_to_trash(host, source, trash, video)?];
            set_dest(state, &dest_ids)?;
        }
        if dest_ids.len() < 2 {
            dest_ids.push(copy_to_trash(host, source, trash, thumb)?);
            set_dest(state, &dest_ids)?;
        }
        verify_pair(host, trash, video, thumb, dest_ids[0], dest_ids[1])
    } else {
        let m = action
            .video
            .as_ref()
            .or(action.thumbnail.as_ref())
            .ok_or_else(|| ("AttributeError".to_string(), "'NoneType' object has no attribute 'id'".to_string()))?;
        if dest_ids.is_empty() {
            dest_ids = vec![copy_to_trash(host, source, trash, m)?];
            set_dest(state, &dest_ids)?;
        }
        verify_copy(host, trash, dest_ids[0], m)
    };
    if !ok {
        let r = record_of(state, &key)?;
        r["status"] = json!("DESTINATION_VERIFY_FAILED");
        r["error"] = json!(reason);
        host.save_state(state);
        return Err(runtime(reason));
    }
    let ids: BTreeSet<i64> = action.message_ids.iter().copied().filter(|&x| x != 0).collect();
    if !ids.is_empty() {
        host.delete_after_verify(source, &ids.into_iter().collect::<Vec<_>>())?;
    }
    let remaining = host.get_messages(source, &action.message_ids)?;
    if remaining.iter().flatten().any(|m| m.id != 0) {
        let text = "Telegram still returned source message(s) after deletion request";
        let r = record_of(state, &key)?;
        r["status"] = json!("SOURCE_DELETE_UNCONFIRMED");
        r["error"] = json!(text);
        host.save_state(state);
        return Err(runtime(text));
    }
    let now = host.now();
    let r = record_of(state, &key)?.as_object_mut().expect("an object");
    r.insert("source_deleted".into(), json!(true));
    r.insert("status".into(), json!("COMPLETE"));
    r.insert("completed_at".into(), json!(now));
    r.remove("error");
    host.save_state(state);
    Ok(true)
}

/// What a run is given (`client_override=`, `source_override=`, `trash_override=`, `auto_confirm=`, `disconnect_client=`).
#[derive(Clone, Debug, Default)]
pub struct MainOptions {
    pub has_client: bool,
    pub source: Option<Chan>,
    pub trash: Option<Chan>,
    pub auto_confirm: bool,
    pub disconnect_client: bool,
}

/// `f"{n:,}"`
fn commas(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 {
        format!("-{out}")
    } else {
        out
    }
}

/// Python's `repr` of a list of ints.
fn list_repr(ids: &[i64]) -> String {
    format!("[{}]", ids.iter().map(i64::to_string).collect::<Vec<_>>().join(", "))
}

/// `duplicate_finder_main(...)`: the sources (one given, or as many as asked, then the trash), a confirmation, and each source
/// scanned and cleared in turn, with a summary per source and for the run.
pub fn duplicate_finder_main<H: DupHost>(host: &H, opts: &MainOptions) -> Result<(), PyError> {
    let errors = host.startup_errors();
    if !errors.is_empty() {
        for problem in &errors {
            host.print(problem);
        }
        return Ok(());
    }
    let _ = state_load(host);
    let rule = "=".repeat(94);
    host.print(&rule);
    host.print(" TELEGRAM MEDIA MANAGER — DUPLICATE FINDER");
    host.print(&rule);
    let owns_client = !opts.has_client;
    let mut connected = opts.has_client;
    let result = (|| -> Result<(), PyError> {
        if !opts.has_client {
            host.login()?;
            connected = true;
        }
        let (sources, trash) = if let Some(source) = &opts.source {
            let trash = match &opts.trash {
                Some(t) => t.clone(),
                None => {
                    host.load_catalog()?;
                    host.choose_channel("DESTINATION / TRASH CHANNEL", &BTreeSet::from([source.id]), false, Some(source.id))?
                }
            };
            (vec![source.clone()], trash)
        } else {
            host.load_catalog()?;
            let answer = host.input("\nHow many source channels? ")?;
            let count = ax_config::pyfmt::py_int_str(ax_config::pyfmt::py_strip(&answer)).unwrap_or(0);
            if count < 1 {
                host.print("Source channel count must be at least 1.");
                return Ok(());
            }
            let mut blocked = BTreeSet::new();
            let mut sources = vec![];
            host.print("\nSOURCE CHANNELS");
            for idx in 0..count {
                let source = host.choose_channel(&format!("SOURCE CHANNEL {}", idx + 1), &blocked, idx == 0, None)?;
                blocked.insert(source.id);
                sources.push(source);
            }
            let trash = match &opts.trash {
                Some(t) => t.clone(),
                None => host.choose_channel("DESTINATION / TRASH CHANNEL", &BTreeSet::new(), false, None)?,
            };
            (sources, trash)
        };
        host.print(&format!("\n{rule}"));
        host.print(" DUPLICATE JOB CONFIGURATION");
        host.print(&rule);
        host.print(&format!("Source channels     : {}", sources.len()));
        for (n, source) in sources.iter().enumerate() {
            host.print(&format!("  {}. {}", n + 1, channel_display_name(source)));
        }
        host.print(&format!("Destination / trash : {}", channel_display_name(&trash)));
        host.print("Processing           : ONE SOURCE CHANNEL AT A TIME");
        host.print("Duplicate policy     : pair first; older duplicate is moved to trash; newest copy is retained");
        host.print("Safety               : COPY -> VERIFY -> DELETE SOURCE");
        if !opts.auto_confirm && !host.ask_yes_no("Proceed with this duplicate job?", false)? {
            host.print("Cancelled. No Telegram messages were changed.");
            return Ok(());
        }
        let (mut grand_scanned, mut grand_actions, mut grand_success, mut grand_failed) = (0i64, 0i64, 0i64, 0i64);
        let hashes = "#".repeat(96);
        for (source_index, source) in sources.iter().enumerate() {
            let source_index = source_index + 1;
            host.print(&format!("\n{hashes}"));
            host.print(&format!(" DUPLICATE SOURCE CHANNEL {source_index}/{}", sources.len()));
            host.print(&format!(" {}", channel_display_name(source)));
            host.print(&hashes);
            let audit = host.scan(source)?;
            let mut state = state_load(host);
            let mut pending: Vec<(&Action, String)> = vec![];
            for action in &audit.actions {
                let legacy = ids_key(&action.message_ids);
                let key = format!("{}:{legacy}", source.id);
                let actions = actions_of(&mut state)?;
                let record = actions.get(&key).filter(|r| ax_config::pyfmt::py_truthy(r)).or_else(|| actions.get(&legacy));
                if !record.and_then(|r| r.get("source_deleted")).is_some_and(ax_config::pyfmt::py_truthy) {
                    pending.push((action, key));
                }
            }
            grand_scanned += audit.messages_scanned;
            grand_actions += pending.len() as i64;
            host.print("\nDUPLICATE ACTION SUMMARY");
            host.print(&format!("  Messages scanned : {}", commas(audit.messages_scanned)));
            host.print(&format!("  Pending actions  : {}", commas(pending.len() as i64)));
            if pending.is_empty() {
                host.print("  No duplicate actions are pending in this channel.");
                continue;
            }
            pending.sort_by_key(|(a, _)| a.message_ids.iter().copied().min());
            for (i, (action, _)) in pending.iter().enumerate() {
                host.print(&format!("{:5}. {:<28} source={} | {}", i + 1, action.kind, list_repr(&action.message_ids), action.reason));
            }
            if !opts.auto_confirm && !host.ask_yes_no(&format!("Move {} duplicate action(s) from this channel to trash?", commas(pending.len() as i64)), false)? {
                host.print("Skipped this source channel.");
                continue;
            }
            let (mut success, mut failed) = (0i64, 0i64);
            for (i, (action, key)) in pending.iter().enumerate() {
                host.print(&format!("\n[{}/{}] {} | {}", i + 1, pending.len(), action.kind, list_repr(&action.message_ids)));
                match duplicate_move(host, source, &trash, action, &mut state) {
                    Ok(_) => {
                        let raw = ids_key(&action.message_ids);
                        let actions = actions_of(&mut state)?;
                        let rec = actions.get(&raw).cloned().unwrap_or_else(|| json!({}));
                        actions.insert(key.clone(), rec);
                        if raw != *key {
                            actions.remove(&raw);
                        }
                        host.save_state(&state);
                        success += 1;
                        grand_success += 1;
                    }
                    Err((class, text)) => {
                        failed += 1;
                        grand_failed += 1;
                        let actions = actions_of(&mut state)?;
                        let rec = actions.entry(key.clone()).or_insert_with(|| json!({}));
                        if let Some(r) = rec.as_object_mut() {
                            r.insert("status".into(), json!("ERROR"));
                            r.insert("error".into(), json!(format!("{class}: {text}")));
                        }
                        host.save_state(&state);
                        host.print(&format!("  ERROR: {class}: {text}"));
                        host.print("  Source retained.");
                    }
                }
            }
            host.print(&format!("\n{rule}"));
            host.print(&format!(" DUPLICATE SOURCE CHANNEL {source_index}/{} COMPLETE", sources.len()));
            host.print(&rule);
            host.print(&format!("Successful moves : {}", commas(success)));
            host.print(&format!("Failed            : {}", commas(failed)));
            host.print("Next source channel starts only now.");
        }
        host.print(&format!("\n{rule}"));
        host.print(" DUPLICATE JOB COMPLETE");
        host.print(&rule);
        host.print(&format!("Source channels     : {}", sources.len()));
        host.print(&format!("Messages scanned    : {}", commas(grand_scanned)));
        host.print(&format!("Pending actions     : {}", commas(grand_actions)));
        host.print(&format!("Successful moves    : {}", commas(grand_success)));
        host.print(&format!("Failed moves        : {}", commas(grand_failed)));
        host.print("Processing model    : one source channel at a time");
        Ok(())
    })();
    if connected && opts.disconnect_client && owns_client {
        host.disconnect();
    }
    result
}
