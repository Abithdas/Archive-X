//! The first half of moving one item in a transfer (`media_manager/mm_vertical_mover.py`: `_media_post_pair`).
//!
//! The source message is read again and must still be eligible. A source file going to a destination of videos is downloaded once and
//! converted to a streamable MP4, whose delivery assets are built before anything is sent. The caption comes from the prefetch (else
//! the catalogue), the cover from the thumbnail selection. A destination video left by an older run with another caption is deleted
//! with its picture so the pair is rebuilt. Then, holding the destination's lock, the video is copied and the contact sheet posted
//! after it. The job state is saved after each step, so a resume knows what already exists.

use std::path::Path;

use ax_config::pyfmt::{py_strip, py_truthy, py_type_name};
use ax_core::split_names::stem_suffix;
use serde_json::{json, Map, Value};

use crate::media_manager::{human_size, path_name};
use crate::mover_scan::{vertical_mobile_is_candidate, PyFault};
use crate::router_convert::caption_with_converted_name;
use crate::router_delivery::py_str;
use crate::router_native::int_value;
use crate::smart_router::RouterMsg;
use crate::transfer_copy::CopyInput;
use crate::transfer_rules::media_mode_key;

/// The thumbnail kind of the 36-frame contact sheet, which an existing destination picture must be to be kept.
pub const CONTACT_SHEET_KIND: &str = "playback-contact-sheet-36";

/// What `_select_manager_thumbnail_with_retry` chose.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Thumbnail {
    pub cover: Vec<u8>,
    pub kind: Value,
    /// The representative snapshot's path, when one was made.
    pub generated: Option<String>,
}

/// What the item's posting asks of the app.
pub trait PostPairHost {
    /// The contact sheet uploaded once, for the video's cover and for the picture.
    type Upload;
    /// `print(line)`
    fn print(&self, line: &str);
    /// `save_state_fn(state)`
    fn save_state(&self, state: &Value) -> Result<(), PyFault>;
    /// The item's clock: `clock.mark(step)`, `clock.pause()`.
    fn clock_mark(&self, step: &str);
    fn clock_pause(&self);
    /// `client.get_messages(source, ids=message_id)`
    fn refresh(&self, message_id: i64) -> Result<Option<RouterMsg>, PyFault>;
    /// `_HeldTempDir("tg_media_mover_")`: a new folder; `cleanup()` removes it (done here when posting fails).
    fn make_workdir(&self) -> String;
    fn cleanup_workdir(&self, path: &str);
    /// `download_source_file(client, source, message, path, progress_callback=)`, with the manager's progress from 1 MiB up.
    fn download_source(&self, message: &RouterMsg, path: &str, with_progress: bool) -> Result<String, PyFault>;
    /// `asyncio.wait_for(convert_to_streamable_mp4(input, output, on_progress=), timeout=CONVERSION_TIMEOUT_SECONDS)`
    fn convert(&self, input: &str, output: &str, name: &str) -> Result<Value, PyFault>;
    /// The file's size, `None` when it does not exist.
    fn file_size(&self, path: &str) -> Option<u64>;
    /// `Path(path).unlink()`, `Path(from).replace(to)`
    fn unlink(&self, path: &str) -> Result<(), PyFault>;
    fn replace(&self, from: &str, to: &str) -> Result<(), PyFault>;
    /// `prepare_local_delivery_assets(db, path, source_oshash=None, video_meta=meta)`
    fn prepare_delivery_assets(&self, path: &str, meta: &Value) -> Result<(), PyFault>;
    /// `_prepare_transfer_catalogue_caption(db, source, message)`
    fn catalogue_caption(&self, message: &RouterMsg) -> Result<String, PyFault>;
    /// `_await_thumbnail_watchdog(_select_manager_thumbnail_with_retry(client, source, message, workdir, ...))`
    fn select_thumbnail(&self, message: &RouterMsg, workdir: &str, generate_fallback: bool, local_video: Option<&str>, display_name: Option<&str>) -> Result<Thumbnail, PyFault>;
    /// `client.get_messages(destination, ids=message_id)`: `None` when there is no such message, else its `.message`.
    fn destination_caption(&self, message_id: i64) -> Result<Option<Value>, PyFault>;
    /// `delete_messages(client, destination, ids)`
    fn delete_messages(&self, ids: &[i64]) -> Result<(), PyFault>;
    /// `preupload_cover_file(client, cover, name)`
    fn preupload_cover(&self, cover: &[u8], name: &str) -> Result<Self::Upload, PyFault>;
    /// `_destination_delivery_lock(destination)`, taken and given back.
    fn lock_destination(&self);
    fn unlock_destination(&self);
    /// `copy_media_to_destination(...)`: the message it sent (an object with its `id`), or its id.
    fn copy_to_destination(&self, message: &RouterMsg, input: &CopyInput<'_>, cover_upload: Option<&Self::Upload>) -> Result<Value, PyFault>;
    /// `upload_thumbnail_bytes_document(client, destination, cover, name, uploaded=)`: the message (with its `id`), or its id.
    fn post_picture(&self, cover: &[u8], name: &str, uploaded: Option<&Self::Upload>) -> Result<Value, PyFault>;
}

/// The item's place in the job.
#[derive(Clone, Debug)]
pub struct PostPairInput<'a> {
    /// `canonical_peer_id(source)`, `canonical_peer_id(destination)`
    pub source_key: &'a str,
    pub destination_key: &'a str,
    pub source_mode: &'a str,
    pub destination_mode: &'a str,
    pub orientation: &'a str,
    pub cover_policy: &'a Value,
}

/// `_PendingMove`: the posted pair, still to be verified, recorded and removed from the source.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingMove {
    pub key: String,
    pub entry: Map<String, Value>,
    pub message: RouterMsg,
    pub caption: String,
    pub dest_video_id: i64,
    pub dest_thumb_id: i64,
    /// This run posted the video (a resumed item's copy already existed).
    pub created_media: bool,
    /// The message the copy gave, when it gave one with an id.
    pub destination_video_message: Option<Value>,
    pub prepared_local_video: Option<String>,
    pub prepared_video_meta: Option<Value>,
    pub prepared_display_name: Option<String>,
    pub generated: Option<String>,
    pub workdir: String,
    /// The source messages to delete once the pair is verified (set by the bookkeeping).
    pub source_ids: Vec<i64>,
}

impl PendingMove {
    /// `expected_name`: the converted file's name, else the source's.
    pub fn expected_name(&self) -> String {
        self.prepared_display_name.clone().filter(|n| !n.is_empty()).unwrap_or_else(|| self.message.msg.safe_video_name())
    }
}

fn runtime(text: String) -> PyFault {
    PyFault { class: "RuntimeError".into(), text, seconds: 0 }
}

fn fault((class, text): (String, String)) -> PyFault {
    PyFault { class, text, seconds: 0 }
}

fn join(dir: &str, name: &str) -> String {
    Path::new(dir).join(name).to_string_lossy().into_owned()
}

/// `int(value)`
fn int_of(v: &Value) -> Result<i64, PyFault> {
    int_value(v).map_err(fault)
}

/// `int(getattr(sent, "id", sent))`, and whether `sent` is a message with a positive id.
fn sent_id(sent: &Value) -> Result<(i64, bool), PyFault> {
    match sent.get("id") {
        Some(id) => {
            let n = if py_truthy(id) { int_of(id)? } else { 0 };
            Ok((int_of(id)?, n > 0))
        }
        None => Ok((int_of(sent)?, false)),
    }
}

/// `int(getattr(sent, "id", sent) or 0)`
fn sent_id_or0(sent: &Value) -> Result<i64, PyFault> {
    let v = sent.get("id").unwrap_or(sent);
    if py_truthy(v) {
        int_of(v)
    } else {
        Ok(0)
    }
}

/// Puts the entry back in the job state (Python's entry is the state's own object) and saves the state.
fn save<H: PostPairHost>(host: &H, state: &mut Value, key: &str, entry: &Map<String, Value>) -> Result<(), PyFault> {
    put_back(state, key, entry);
    host.save_state(state)
}

fn put_back(state: &mut Value, key: &str, entry: &Map<String, Value>) {
    if let Some(items) = state.get_mut("items").and_then(Value::as_object_mut) {
        items.insert(key.to_string(), Value::Object(entry.clone()));
    }
}

/// `_media_post_pair(client, source, destination, message, state, source_mode, destination_mode, ...)`
pub fn media_post_pair<H: PostPairHost>(host: &H, message: &RouterMsg, state: &mut Value, input: &PostPairInput<'_>) -> Result<PendingMove, PyFault> {
    let key = media_mode_key(input.source_key, input.destination_key, &json!(message.msg.id), input.source_mode, input.destination_mode).map_err(fault)?;
    let mut entry = match state.get("items") {
        None => return Err(PyFault { class: "KeyError".into(), text: "'items'".into(), seconds: 0 }),
        Some(Value::Object(items)) => match items.get(&key) {
            None => Map::new(),
            Some(Value::Object(e)) => e.clone(),
            Some(other) => return Err(PyFault { class: "AttributeError".into(), text: format!("'{}' object has no attribute 'update'", py_type_name(other)), seconds: 0 }),
        },
        Some(other) => return Err(PyFault { class: "AttributeError".into(), text: format!("'{}' object has no attribute 'setdefault'", py_type_name(other)), seconds: 0 }),
    };
    let prefetched: Map<String, Value> = state
        .get("metadata_prefetch")
        .filter(|p| py_truthy(p))
        .and_then(|p| p.get(format!("{}:{}", input.source_key, message.msg.id)))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let status = entry.get("status").cloned().unwrap_or_else(|| json!("STARTED"));
    entry.insert("source_message_id".into(), json!(message.msg.id));
    entry.insert("source_filename".into(), json!(message.msg.safe_video_name()));
    entry.insert("source_mode".into(), json!(input.source_mode));
    entry.insert("destination_mode".into(), json!(input.destination_mode));
    entry.insert("status".into(), status);
    let result = post_inner(host, message, state, input, &key, &mut entry, &prefetched);
    put_back(state, &key, &entry);
    result.map(|mut pending| {
        pending.entry = entry;
        pending
    })
}

fn post_inner<H: PostPairHost>(
    host: &H,
    original: &RouterMsg,
    state: &mut Value,
    input: &PostPairInput<'_>,
    key: &str,
    entry: &mut Map<String, Value>,
    prefetched: &Map<String, Value>,
) -> Result<PendingMove, PyFault> {
    save(host, state, key, entry)?;
    let id = original.msg.id;
    let Some(message) = host.refresh(id)? else { return Err(runtime(format!("source msg={id} no longer exists"))) };
    if !vertical_mobile_is_candidate(&message, Some(input.source_mode), Some(input.orientation)) {
        return Err(runtime(format!("source msg={id} is no longer an eligible {} {} video", input.orientation.to_lowercase(), input.source_mode)));
    }
    host.clock_mark("refresh");
    let workdir = host.make_workdir();
    let posted = post_in_workdir(host, &message, state, input, key, entry, prefetched, &workdir);
    if posted.is_err() {
        host.cleanup_workdir(&workdir);
    }
    posted
}

#[allow(clippy::too_many_arguments)]
fn post_in_workdir<H: PostPairHost>(
    host: &H,
    message: &RouterMsg,
    state: &mut Value,
    input: &PostPairInput<'_>,
    key: &str,
    entry: &mut Map<String, Value>,
    prefetched: &Map<String, Value>,
    td: &str,
) -> Result<PendingMove, PyFault> {
    let mode = input.destination_mode;
    let mut dest_video_id = entry.get("destination_video_id").cloned().unwrap_or(Value::Null);
    let mut dest_thumb_id = entry.get("destination_thumbnail_id").cloned().unwrap_or(Value::Null);
    let source_name = message.msg.safe_video_name();
    let (mut prepared_local_video, mut prepared_video_meta, mut prepared_display_name) = (None::<String>, None::<Value>, None::<String>);
    if input.source_mode == "FILE" && mode == "VIDEO" {
        let raw_path = join(td, &source_name);
        let (stem, suffix) = stem_suffix(path_name(&source_name));
        let output_name = if suffix.is_empty() { format!("telegram_{}.mp4", message.msg.id) } else { format!("{stem}.mp4") };
        let output_path = join(td, &format!(".streamable_{}_{output_name}", message.msg.id));
        host.print("");
        host.print("  HIFI FILE -> VIDEO preparation");
        host.print("  Step 1/3: downloading source exactly once...");
        let downloaded = host.download_source(message, &raw_path, message.size >= 1024 * 1024)?;
        host.print("  Step 2/3: normalizing to Telegram-streamable MP4...");
        let meta = host.convert(&downloaded, &output_path, &source_name)?;
        if host.file_size(&output_path).unwrap_or(0) == 0 {
            return Err(runtime("HIFI FILE->VIDEO conversion produced no usable MP4".into()));
        }
        let _ = host.unlink(&downloaded);
        let final_path = join(td, &output_name);
        if host.file_size(&final_path).is_some() {
            host.unlink(&final_path)?;
        }
        host.replace(&output_path, &final_path)?;
        let assets_meta = if py_truthy(&meta) { meta.clone() } else { json!({}) };
        host.prepare_delivery_assets(&final_path, &assets_meta)
            .map_err(|e| runtime(format!("Prepared local conversion could not build its delivery assets: {}: {}", e.class, e.text)))?;
        let size = host.file_size(&final_path).unwrap_or(0);
        entry.insert("converted_filename".into(), json!(output_name));
        entry.insert("converted_size".into(), json!(size));
        let Value::Object(m) = &meta else {
            return Err(PyFault { class: "AttributeError".into(), text: format!("'{}' object has no attribute 'get'", py_type_name(&meta)), seconds: 0 });
        };
        let picked: Map<String, Value> = ["width", "height", "duration", "video_codec", "audio_codec", "format_name"]
            .iter()
            .map(|k| (k.to_string(), m.get(*k).cloned().unwrap_or(Value::Null)))
            .collect();
        entry.insert("converted_meta".into(), Value::Object(picked));
        entry.insert("status".into(), json!("LOCAL_STREAMABLE_READY"));
        save(host, state, key, entry)?;
        let get = |k: &str| py_str(m.get(k).unwrap_or(&Value::Null));
        host.print(&format!(
            "  HIFI READY: {output_name} | {} | {}x{} | {} + {}",
            human_size(size as f64),
            get("width"),
            get("height"),
            get("video_codec"),
            get("audio_codec")
        ));
        prepared_local_video = Some(final_path);
        prepared_video_meta = Some(meta);
        prepared_display_name = Some(output_name);
    }
    host.print("  Metadata/API check + caption preparation...");
    let mut caption = prefetched.get("caption").filter(|c| py_truthy(c)).map(|c| py_strip(&py_str(c)).to_string()).unwrap_or_default();
    if caption.is_empty() {
        caption = host.catalogue_caption(message)?;
    }
    if let Some(display) = prepared_display_name.as_deref().filter(|d| !d.is_empty()) {
        if !caption.is_empty() {
            caption = caption_with_converted_name(&caption, &source_name, display);
        }
    }
    if !prefetched.is_empty() {
        entry.insert("prefetched_metadata".into(), Value::Object(prefetched.clone()));
    }
    host.clock_mark("prepare");
    let policy = if py_truthy(input.cover_policy) { py_str(input.cover_policy) } else { "AUTOMATIC".into() }.to_uppercase();
    let policy = if ["AUTOMATIC", "EXISTING", "GENERATE"].contains(&policy.as_str()) { policy } else { "AUTOMATIC".into() };
    save(host, state, key, entry)?;
    let thumb = host.select_thumbnail(message, td, policy != "EXISTING", prepared_local_video.as_deref(), prepared_display_name.as_deref())?;
    if thumb.cover.is_empty() {
        return Err(runtime("No usable thumbnail was available or generated".into()));
    }
    entry.insert("cover_policy".into(), json!(policy));
    entry.insert("thumbnail_kind".into(), thumb.kind.clone());
    entry.insert("representative_snapshot_path".into(), json!(thumb.generated.clone().filter(|g| !g.is_empty())));
    save(host, state, key, entry)?;
    host.clock_mark("cover");

    if mode == "VIDEO" && py_truthy(&dest_video_id) {
        let rebuilt = (|| -> Result<(), PyFault> {
            let existing = host.destination_caption(int_of(&dest_video_id)?)?;
            let Some(held) = existing else { return Ok(()) };
            let held = if py_truthy(&held) { py_strip(&py_str(&held)).to_string() } else { String::new() };
            if held == py_strip(&caption) {
                return Ok(());
            }
            host.print("  Existing destination VIDEO uses a different caption; rebuilding destination pair...");
            let mut old = vec![int_of(&dest_video_id)?];
            if py_truthy(&dest_thumb_id) {
                old.push(int_of(&dest_thumb_id)?);
            }
            host.delete_messages(&old)?;
            dest_video_id = Value::Null;
            dest_thumb_id = Value::Null;
            entry.remove("destination_video_id");
            entry.remove("destination_thumbnail_id");
            entry.insert("status".into(), json!("REBUILD_WITH_METADATA"));
            save(host, state, key, entry)
        })();
        if let Err(e) = rebuilt {
            return Err(runtime(format!("Could not inspect existing destination video msg={}: {}: {}", py_str(&dest_video_id), e.class, e.text)));
        }
    }

    let display = prepared_display_name.clone().filter(|d| !d.is_empty()).unwrap_or_else(|| source_name.clone());
    let picture_name = format!("{}.jpg", stem_suffix(path_name(&display)).0);
    let sheet_kept = entry.get("thumbnail_kind") == Some(&json!(CONTACT_SHEET_KIND));
    let wants_upload = mode == "VIDEO" && (!py_truthy(&dest_video_id) || !py_truthy(&dest_thumb_id) || !sheet_kept);
    host.lock_destination();
    let locked = (|| -> Result<(Value, Value, bool, Option<Value>), PyFault> {
        let upload = if wants_upload { host.preupload_cover(&thumb.cover, &picture_name).ok() } else { None };
        let mut created = false;
        let mut sent_message = None;
        if !py_truthy(&dest_video_id) {
            host.print(&format!("  Uploading/copying source msg={} -> destination as {mode}...", message.msg.id));
            let copy = CopyInput {
                destination_mode: mode,
                tempdir: td,
                cover: Some(&thumb.cover),
                caption: &caption,
                prepared_local_video: prepared_local_video.as_deref(),
                prepared_video_meta: prepared_video_meta.as_ref(),
                prepared_display_name: prepared_display_name.as_deref(),
            };
            let copied = host.copy_to_destination(message, &copy, upload.as_ref())?;
            let (id, is_message) = sent_id(&copied)?;
            if is_message {
                sent_message = Some(copied);
            }
            dest_video_id = json!(id);
            created = true;
            entry.insert("destination_video_id".into(), json!(id));
            entry.insert("status".into(), json!("MEDIA_COPIED"));
            save(host, state, key, entry)?;
            host.print(&format!("  DESTINATION MEDIA COPIED: msg={id}"));
            host.clock_mark("copy");
        } else {
            host.print(&format!("  Destination MEDIA already exists: msg={}", py_str(&dest_video_id)));
        }
        if py_truthy(&dest_thumb_id) && entry.get("thumbnail_kind") != Some(&json!(CONTACT_SHEET_KIND)) {
            host.print(&format!("  Replacing legacy destination thumbnail msg={} with the 36-frame contact sheet...", py_str(&dest_thumb_id)));
            host.delete_messages(&[int_of(&dest_thumb_id)?])?;
            dest_thumb_id = Value::Null;
            entry.remove("destination_thumbnail_id");
            entry.insert("status".into(), json!("MEDIA_COPIED"));
            save(host, state, key, entry)?;
        }
        if !py_truthy(&dest_thumb_id) {
            host.print(&format!("  Posting 36-frame contact-sheet DOCUMENT after MEDIA msg={}...", py_str(&dest_video_id)));
            let picture = host.post_picture(&thumb.cover, &display, upload.as_ref())?;
            let thumb_id = sent_id_or0(&picture)?;
            if thumb_id == 0 || thumb_id <= int_of(&dest_video_id)? {
                return Err(runtime(format!("Thumbnail was not posted after media: media={}, thumbnail={thumb_id}", py_str(&dest_video_id))));
            }
            dest_thumb_id = json!(thumb_id);
            entry.insert("destination_thumbnail_id".into(), json!(thumb_id));
            entry.insert("status".into(), json!("PAIR_COPIED"));
            save(host, state, key, entry)?;
            host.clock_mark("picture");
        } else {
            host.print(&format!("  Destination THUMBNAIL already exists: msg={}", py_str(&dest_thumb_id)));
        }
        Ok((dest_video_id.clone(), dest_thumb_id.clone(), created, sent_message))
    })();
    host.unlock_destination();
    let (video, picture, created_media, destination_video_message) = locked?;
    host.clock_pause();
    Ok(PendingMove {
        key: key.to_string(),
        entry: Map::new(),
        message: message.clone(),
        caption,
        dest_video_id: int_of(&video)?,
        dest_thumb_id: int_of(&picture)?,
        created_media,
        destination_video_message,
        prepared_local_video,
        prepared_video_meta,
        prepared_display_name,
        generated: thumb.generated,
        workdir: td.to_string(),
        source_ids: vec![],
    })
}
