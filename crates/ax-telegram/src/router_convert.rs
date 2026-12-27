//! The smart router's move of a video Telegram cannot stream as it is (`media_manager/mm_smart_router.py`:
//! `process_converted_or_fallback`; and `caption_with_converted_name` from `mm_vertical_mover.py`).
//!
//! The video is downloaded and converted to a streamable MP4. The converted file goes to the vertical or the main destination by its
//! own final size, with a contact sheet made from the very bytes sent, and is checked against the converted file's size and length
//! before the source is deleted. When the conversion fails nothing is moved and nothing is deleted: the original is never moved
//! unstreamable without being asked, and the entry is left for a retry.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ax_config::pyfmt::{py_repr_str, py_truthy};
use ax_core::split_names::stem_suffix;
use serde_json::{json, Map, Value};

use crate::duplicate_finder::{channel_display_name, Chan};
use crate::media_manager::{human_size, path_name};
use crate::router_delivery::py_str;
use crate::router_native::{deliver, int_value, NativeHost, Sheet};
use crate::smart_router::RouterMsg;
use crate::thumbnail_capture::PyError;
use crate::vertical_archiver::THUMBNAIL_TIMEOUT_SECONDS;

/// `CONVERSION_TIMEOUT_SECONDS`: four hours.
pub const CONVERSION_TIMEOUT_SECONDS: i64 = 60 * 60 * 4;

/// `Path(name).stem` and `Path(name).suffix`.
fn stem_and_suffix(name: &str) -> (&str, &str) {
    stem_suffix(path_name(name))
}

/// `caption_with_converted_name(caption, source_name, converted_name)`: the source's file name in a caption swapped for the converted
/// file's (also when the caption names only the last part of the source's path).
pub fn caption_with_converted_name(caption: &str, source_name: &str, converted_name: &str) -> String {
    if caption.is_empty() || source_name.is_empty() || converted_name.is_empty() || source_name == converted_name {
        return caption.to_string();
    }
    let mut out = caption.replace(source_name, converted_name);
    let (stem, old_ext) = stem_and_suffix(source_name);
    if out == caption && !stem.is_empty() && stem_and_suffix(converted_name).0 == stem && !old_ext.is_empty() {
        out = out.replace(&format!("{stem}{old_ext}"), converted_name);
    }
    out
}

/// The steps a converted move adds to a native one.
pub trait ConvertHost: NativeHost {
    /// `client.get_messages(source, ids=thumbnail_id)`, read and set aside.
    fn get_source_thumbnail(&self, source: &Chan, message_id: i64) -> Result<(), PyError>;
    /// `download_source_file(client, source, video, path, progress_callback=)`, with a progress line from 1 MiB up.
    fn download(&self, source: &Chan, video: &RouterMsg, path: &Path, with_progress: bool) -> Result<(), PyError>;
    /// `asyncio.wait_for(convert_to_streamable_mp4(input, output, on_progress=), timeout=)`: the converted file's metadata.
    fn convert(&self, input: &Path, output: &Path, label: &str, timeout: i64) -> Result<Map<String, Value>, PyError>;
    /// `_await_thumbnail_watchdog(_select_manager_thumbnail_with_retry(..., local_video_path=output, display_name=name, ...))`
    #[allow(clippy::too_many_arguments)]
    fn local_contact_sheet(
        &self,
        source: &Chan,
        video: &RouterMsg,
        tempdir: &Path,
        explicit_thumbnail_id: &Value,
        output: &Path,
        name: &str,
        timeout: i64,
        label: &str,
    ) -> Result<Sheet, PyError>;
    /// `send_local_video_with_cover(client, destination, path, cover, caption=, progress_callback=, status_callback=,
    /// supports_streaming=True)`: the new message's id.
    fn send_local_video(&self, destination: &Chan, path: &Path, cover: &[u8], caption: &str) -> Result<i64, PyError>;
    /// `verify_destination_pair(..., expected_video_name=, destination_mode="VIDEO", expected_meta=, require_adjacent=)`
    fn verify_converted(
        &self,
        destination: &Chan,
        video_id: &Value,
        thumb_id: &Value,
        name: &str,
        meta: &Map<String, Value>,
        require_adjacent: bool,
    ) -> Result<(bool, String), PyError>;
    /// `_cleanup_verified_delivery_artifacts(source, video, local_video_path=path, db=db, temporary_local_video=True)`
    fn cleanup_converted(&self, source: &Chan, video: &RouterMsg, path: &Path);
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

fn os_error(e: std::io::Error, path: &Path) -> PyError {
    let (class, text) = match e.kind() {
        std::io::ErrorKind::NotFound => ("FileNotFoundError", "No such file or directory".to_string()),
        _ => ("OSError", e.to_string()),
    };
    (class.into(), format!("[Errno {}] {text}: {}", e.raw_os_error().unwrap_or(0), py_repr_str(&path.to_string_lossy())))
}

/// `process_converted_or_fallback(client, source, destinations, record, state_entry, db)`: the video downloaded, converted, sent to the
/// vertical or main destination with its own contact sheet, checked, and only then deleted from the source; a failed conversion saved
/// and raised, the source untouched.
pub fn process_converted_or_fallback<H: ConvertHost>(
    host: &H,
    source: &Chan,
    destinations: &BTreeMap<String, Chan>,
    record: &Map<String, Value>,
    entry: &mut Map<String, Value>,
) -> Result<(), PyError> {
    let msg_id = int_value(record.get("message_id").ok_or_else(|| ("KeyError".to_string(), "'message_id'".to_string()))?)?;
    let Some(video) = host.get_source_video(source, msg_id)? else {
        return Err(runtime("source video message no longer exists".into()));
    };
    let thumb_id = record.get("thumbnail_id").cloned().unwrap_or(Value::Null);
    if py_truthy(&thumb_id) {
        host.get_source_thumbnail(source, int_value(&thumb_id)?)?;
    }
    let original = video.msg.safe_video_name();
    let caption = host.catalogue_caption(source, &video)?;
    let td = tempfile::Builder::new().prefix("tg_router_convert_").tempdir().map_err(|e| ("OSError".to_string(), e.to_string()))?;
    let input: PathBuf = td.path().join(&original);
    host.download(source, &video, &input, video.size >= 1024 * 1024)?;
    let (stem, suffix) = stem_and_suffix(&original);
    let output_name = if suffix.is_empty() { format!("telegram_{msg_id}.mp4") } else { format!("{stem}.mp4") };
    let output = td.path().join(&output_name);
    let caption = caption_with_converted_name(&caption, &original, &output_name);
    // As in Python, the metadata counts once the conversion has returned it: a converted file that then cannot be read is printed as a
    // failure, yet the move goes on with it.
    let converted = host.convert(&input, &output, &original, CONVERSION_TIMEOUT_SECONDS);
    let reported = converted.as_ref().map_err(Clone::clone).and_then(|meta| {
        let size = std::fs::metadata(&output).map_err(|e| os_error(e, &output))?.len();
        let get = |k: &str| meta.get(k).map(py_str).unwrap_or_else(|| "None".into());
        host.print(&format!("  CONVERSION SUCCESS: {} | {}x{} | {}", human_size(size as f64), get("width"), get("height"), get("video_codec")));
        Ok(())
    });
    if let Err((class, text)) = &reported {
        host.print(&format!("  CONVERSION FAILED: {class}: {text}"));
    }
    let meta = match converted {
        Ok(meta) => meta,
        Err((class, text)) => {
            let error = format!("{class}: {text}");
            entry.insert("conversion".into(), json!("FAILED"));
            entry.insert("status".into(), json!("CONVERSION_FAILED"));
            entry.insert("conversion_error".into(), json!(error));
            entry.insert("source_deleted".into(), json!(false));
            host.save_state(entry)?;
            return Err(runtime(format!(
                "Video conversion failed; source was NOT deleted and the original was NOT silently moved. \
                 Retry conversion or explicitly choose a FILE fallback. {error}"
            )));
        }
    };
    let vertical = int_or0(meta.get("height"))? > int_or0(meta.get("width"))?;
    let role = if vertical { "VERTICAL" } else { "MAIN_STREAMABLE" };
    let destination = destinations.get(role).ok_or_else(|| ("KeyError".to_string(), format!("'{role}'")))?;
    entry.insert("route".into(), json!(role));
    entry.insert("conversion".into(), json!("SUCCESS"));
    entry.insert("converted_filename".into(), json!(output_name));
    entry.insert("status".into(), json!("CONVERTED"));
    host.save_state(entry)?;
    let timeout = THUMBNAIL_TIMEOUT_SECONDS as i64 * 2;
    let sheet = host.local_contact_sheet(source, &video, td.path(), &thumb_id, &output, &output_name, timeout, &original)?;
    if sheet.data.is_empty() {
        return Err(runtime("No usable thumbnail was available or generated".into()));
    }
    host.lock_destination(destination);
    let copy_line = format!("  Uploading CONVERTED native VIDEO -> {} with custom cover", channel_display_name(destination));
    let mut send = || {
        let id = host.send_local_video(destination, &output, &sheet.data, &caption)?;
        host.print("");
        Ok(id)
    };
    let delivered = deliver(host, destination, &sheet, &caption, &output_name, entry, &copy_line, &mut send);
    host.unlock_destination(destination);
    let (dest_video, dest_thumb, created) = delivered?;
    let (ok, reason) = host.verify_converted(destination, &dest_video, &dest_thumb, &output_name, &meta, created)?;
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
    match host.resolve_source_thumbnail(source, &video, (previous != 0).then_some(previous))?.filter(|id| *id != 0) {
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
    host.cleanup_converted(source, &video, &output);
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
    host.save_state(entry)?;
    host.print(&format!("  SOURCE DELETED AFTER CONVERSION + VERIFICATION: [{}]", ids.iter().map(i64::to_string).collect::<Vec<_>>().join(", ")));
    Ok(())
}
