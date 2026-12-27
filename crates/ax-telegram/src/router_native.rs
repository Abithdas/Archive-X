//! The smart router's move of a video Telegram can already stream (`media_manager/mm_smart_router.py`: `process_native_pair`).
//!
//! The source video is copied to the destination with Archive X's 36-frame contact sheet as its cover, the same sheet is posted right
//! after it as a document, and the pair is checked before anything is deleted from the source. Each step is saved in the video's state
//! entry as it lands, so a run that stops part way picks up from where it was: a video already copied is not copied again, and a
//! thumbnail from before the contact-sheet policy is replaced.

use std::path::{Path, PathBuf};

use ax_config::pyfmt::{py_int_str, py_repr_str, py_truthy, py_type_name};
use serde_json::{json, Map, Value};

use crate::duplicate_finder::{channel_display_name, Chan};
use crate::router_delivery::py_str;
use crate::smart_router::RouterMsg;
use crate::thumbnail_capture::PyError;
use crate::vertical_archiver::THUMBNAIL_TIMEOUT_SECONDS;

/// A contact sheet as `_select_manager_thumbnail_with_retry` gives it: its bytes, its kind and where it was written.
#[derive(Clone, Debug, PartialEq)]
pub struct Sheet {
    pub data: Vec<u8>,
    pub kind: String,
    pub path: Option<PathBuf>,
}

/// What the move asks of the app: the steps the router is made of (`router_prepare`, `router_delivery`, `router_verify`, the
/// delivery helpers) and the saved state.
pub trait NativeHost {
    /// `client.get_messages(source, ids=message_id)`
    fn get_source_video(&self, source: &Chan, message_id: i64) -> Result<Option<RouterMsg>, PyError>;
    /// `_prepare_transfer_catalogue_caption(db, source, source_video)`
    fn catalogue_caption(&self, source: &Chan, video: &RouterMsg) -> Result<String, PyError>;
    /// `_await_thumbnail_watchdog(_select_manager_thumbnail_with_retry(client, source, video, tempdir, explicit_thumbnail_id=,
    /// generate_fallback=True, force_snapshot=False), timeout=, label=)`
    fn contact_sheet(&self, source: &Chan, video: &RouterMsg, tempdir: &Path, explicit_thumbnail_id: &Value, timeout: i64, label: &str) -> Result<Sheet, PyError>;
    /// `_destination_delivery_lock(destination)` entered.
    fn lock_destination(&self, destination: &Chan);
    /// ... and left.
    fn unlock_destination(&self, destination: &Chan);
    /// `send_existing_video_with_cover(client, destination, video, cover, caption=)`: the new message's id.
    fn send_video_with_cover(&self, destination: &Chan, video: &RouterMsg, cover: &[u8], caption: &str) -> Result<i64, PyError>;
    /// `delete_messages(client, destination, ids)`
    fn delete_destination_messages(&self, destination: &Chan, ids: &[i64]) -> Result<(), PyError>;
    /// `upload_thumbnail_bytes_document(client, destination, cover, video_name)`: the posted message's id (0 for none).
    fn upload_thumbnail(&self, destination: &Chan, cover: &[u8], video_name: &str) -> Result<i64, PyError>;
    /// `verify_destination_pair(client, destination, video_id, thumb_id, expected_video_name=, destination_mode="VIDEO",
    /// expected_source=, require_adjacent=)`
    fn verify_pair(&self, destination: &Chan, video_id: &Value, thumb_id: &Value, video_name: &str, source: &RouterMsg, require_adjacent: bool) -> Result<(bool, String), PyError>;
    /// `_resolve_associated_source_thumbnail_for_move(client, source, video, db, known_message_id=)`
    fn resolve_source_thumbnail(&self, source: &Chan, video: &RouterMsg, known: Option<i64>) -> Result<Option<i64>, PyError>;
    /// `_store_delivery_representative_snapshot(db, destination, video_id, thumb_id, source=, source_video=, generated_sheet=)`
    fn store_still(&self, destination: &Chan, video_id: &Value, thumb_id: &Value, source: &Chan, video: &RouterMsg, sheet: Option<&Path>) -> Result<bool, PyError>;
    /// `_cleanup_verified_delivery_artifacts(source, video, db=db)`
    fn cleanup(&self, source: &Chan, video: &RouterMsg);
    /// `delete_source_after_verify(client, source, ids)`
    fn delete_source(&self, source: &Chan, ids: &[i64]) -> Result<(), PyError>;
    /// `_mark_moved_source_thumbnail_deleted(db, source, message_id)`
    fn mark_thumbnail_deleted(&self, source: &Chan, message_id: i64) -> Result<(), PyError>;
    /// `save_router_state(router_runtime_state)`, with this video's entry as it stands.
    fn save_state(&self, entry: &Map<String, Value>) -> Result<(), PyError>;
    /// `print(line)`
    fn print(&self, line: &str);
}

/// `int(value)` of a saved id, failing as Python's does.
pub fn int_value(v: &Value) -> Result<i64, PyError> {
    match v {
        Value::Number(n) => Ok(n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0).trunc() as i64)),
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::String(s) => py_int_str(s).map_err(|_| ("ValueError".into(), format!("invalid literal for int() with base 10: {}", py_repr_str(s)))),
        Value::Null => Err(("TypeError".into(), "int() argument must be a string, a bytes-like object or a real number, not 'NoneType'".into())),
        other => Err(("TypeError".into(), format!("int() argument must be a string, a bytes-like object or a real number, not '{}'", py_type_name(other)))),
    }
}

/// `int(value or 0)`
fn int_or0(v: Option<&Value>) -> Result<i64, PyError> {
    match v {
        Some(v) if py_truthy(v) => int_value(v),
        _ => Ok(0),
    }
}

fn runtime(text: String) -> PyError {
    ("RuntimeError".into(), text)
}

/// `str(list_of_ints)`
fn int_list(ids: &[i64]) -> String {
    format!("[{}]", ids.iter().map(i64::to_string).collect::<Vec<_>>().join(", "))
}

/// The locked part: the video copied when it is not there yet, a thumbnail from before the contact-sheet policy removed, and the
/// sheet posted after the video. Gives the destination's video and thumbnail ids and whether the video was copied now.
///
/// `copy_line` is printed before the video is sent by `send`, which gives the new message's id.
#[allow(clippy::too_many_arguments)]
pub fn deliver<H: NativeHost + ?Sized>(
    host: &H,
    destination: &Chan,
    sheet: &Sheet,
    caption: &str,
    video_name: &str,
    entry: &mut Map<String, Value>,
    copy_line: &str,
    send: &mut dyn FnMut() -> Result<i64, PyError>,
) -> Result<(Value, Value, bool), PyError> {
    let mut dest_video = entry.get("destination_video_id").cloned().unwrap_or(Value::Null);
    let mut dest_thumb = entry.get("destination_thumbnail_id").cloned().unwrap_or(Value::Null);
    let mut created = false;
    if !py_truthy(&dest_video) {
        host.print(copy_line);
        let id = send()?;
        dest_video = json!(id);
        created = true;
        entry.insert("destination_video_id".into(), json!(id));
        entry.insert("status".into(), json!("VIDEO_COPIED"));
        entry.insert("caption".into(), json!(caption));
        entry.insert("thumbnail_kind".into(), json!(sheet.kind));
        host.save_state(entry)?;
    } else {
        host.print(&format!("  Destination VIDEO already exists: msg={}", py_str(&dest_video)));
    }
    let current_kind = entry.get("thumbnail_kind").and_then(Value::as_str) == Some("playback-contact-sheet-36");
    if py_truthy(&dest_thumb) && !current_kind {
        host.print(&format!("  Replacing legacy destination thumbnail msg={} with the 36-frame contact sheet...", py_str(&dest_thumb)));
        host.delete_destination_messages(destination, &[int_value(&dest_thumb)?])?;
        dest_thumb = Value::Null;
        entry.remove("destination_thumbnail_id");
        entry.insert("status".into(), json!("VIDEO_COPIED"));
        host.save_state(entry)?;
    }
    if !py_truthy(&dest_thumb) {
        host.print(&format!("  Posting 36-frame contact-sheet DOCUMENT after VIDEO msg={}...", py_str(&dest_video)));
        let thumb = host.upload_thumbnail(destination, &sheet.data, video_name)?;
        if thumb == 0 || thumb <= int_value(&dest_video)? {
            return Err(runtime(format!("Thumbnail was not posted after video: video={}, thumbnail={thumb}", py_str(&dest_video))));
        }
        dest_thumb = json!(thumb);
        entry.insert("destination_thumbnail_id".into(), json!(thumb));
        entry.insert("status".into(), json!("PAIR_COPIED"));
        entry.insert("thumbnail_kind".into(), json!(sheet.kind));
        host.save_state(entry)?;
    } else {
        host.print(&format!("  Destination THUMBNAIL already exists: msg={}", py_str(&dest_thumb)));
    }
    Ok((dest_video, dest_thumb, created))
}

/// `process_native_pair(client, source, destination, record, state_entry, route, db)`: the video and its contact sheet moved and
/// checked, then the source video (and the thumbnail that went with it) deleted, the entry saved at each step.
pub fn process_native_pair<H: NativeHost>(host: &H, source: &Chan, destination: &Chan, record: &Map<String, Value>, entry: &mut Map<String, Value>) -> Result<(), PyError> {
    let msg_id = int_value(record.get("message_id").ok_or_else(|| ("KeyError".to_string(), "'message_id'".to_string()))?)?;
    let Some(video) = host.get_source_video(source, msg_id)? else {
        return Err(runtime("source video message no longer exists".into()));
    };
    let video_name = video.msg.safe_video_name();
    let td = tempfile::Builder::new().prefix("tg_router_").tempdir().map_err(|e| ("OSError".to_string(), e.to_string()))?;
    host.print("  Metadata: reuse persisted Archive X catalogue; no Metadata & Assets rerun...");
    let caption = host.catalogue_caption(source, &video)?;
    host.print("  Thumbnail policy: Archive X 36-frame contact sheet only");
    host.print(&format!("  Contact-sheet watchdog threshold: {} minutes (two attempts)", THUMBNAIL_TIMEOUT_SECONDS as i64 * 2 / 60));
    let explicit = record.get("thumbnail_id").cloned().unwrap_or(Value::Null);
    let sheet = host.contact_sheet(source, &video, td.path(), &explicit, THUMBNAIL_TIMEOUT_SECONDS as i64 * 2, &video_name)?;
    if sheet.data.is_empty() {
        return Err(runtime("No usable thumbnail was available or generated".into()));
    }
    host.print(&format!("  Using thumbnail: {}", sheet.kind));
    host.lock_destination(destination);
    let copy_line = format!("  Copying source VIDEO msg {msg_id} -> {} with custom cover...", channel_display_name(destination));
    let mut send = || host.send_video_with_cover(destination, &video, &sheet.data, &caption);
    let delivered = deliver(host, destination, &sheet, &caption, &video_name, entry, &copy_line, &mut send);
    host.unlock_destination(destination);
    let (dest_video, dest_thumb, created) = delivered?;
    let (ok, reason) = host.verify_pair(destination, &dest_video, &dest_thumb, &video_name, &video, created)?;
    if !ok {
        entry.insert("status".into(), json!("DESTINATION_VERIFY_FAILED"));
        entry.insert("error".into(), json!(reason));
        host.save_state(entry)?;
        return Err(runtime(format!("destination verification failed: {reason}")));
    }
    host.print(&format!(
        "  DESTINATION VERIFIED: {} | video={} | thumbnail={} | native cover={}",
        channel_display_name(destination),
        py_str(&dest_video),
        py_str(&dest_thumb),
        sheet.kind
    ));
    let previous = int_or0(entry.get("source_thumbnail_message_id_to_delete"))?;
    let found = host.resolve_source_thumbnail(source, &video, (previous != 0).then_some(previous))?.filter(|id| *id != 0);
    match found {
        Some(id) => {
            entry.insert("source_thumbnail_message_id_to_delete".into(), json!(id));
            host.save_state(entry)?;
            if previous == 0 {
                host.print(&format!("  Associated SOURCE thumbnail found: msg={id}"));
            }
        }
        None => {
            entry.remove("source_thumbnail_message_id_to_delete");
        }
    }
    host.store_still(destination, &dest_video, &dest_thumb, source, &video, sheet.path.as_deref())?;
    host.cleanup(source, &video);
    let mut ids = vec![msg_id];
    let source_thumb = int_or0(entry.get("source_thumbnail_message_id_to_delete"))?;
    if source_thumb > 0 && source_thumb != msg_id {
        ids.push(source_thumb);
    }
    host.delete_source(source, &ids)?;
    if source_thumb > 0 && ids[1..].contains(&source_thumb) {
        host.mark_thumbnail_deleted(source, source_thumb)?;
    }
    entry.insert("source_deleted".into(), json!(true));
    entry.insert("status".into(), json!("COMPLETE"));
    entry.remove("error");
    entry.insert("destination_channel_id".into(), json!(destination.id));
    host.save_state(entry)?;
    host.print(&format!("  SOURCE DELETED AFTER VERIFICATION: {}", int_list(&ids)));
    Ok(())
}
