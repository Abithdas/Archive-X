//! The smart router's checks and copies before a source is deleted (`media_manager/mm_smart_router.py`: `_telegram_video_signature`,
//! `verify_destination_pair`, `verify_pair_messages`, `delete_source_after_verify`, `copy_thumbnail_as_document_canonical`,
//! `copy_existing_thumbnail`).
//!
//! Nothing is deleted from a source until its copy is checked: the video is there (of the kind asked for, with the expected name, size
//! and length), its thumbnail comes after it as an image document with one of the video's thumbnail names, and after the delete
//! Telegram is asked again that the messages are gone. A thumbnail is always copied as a document, so a photo never survives as a photo.

use std::path::{Path, PathBuf};

use ax_config::pyfmt::{py_float_str, py_int_str, py_repr_str, py_strip, py_truthy, py_type_name};
use serde_json::{Map, Value};

use crate::duplicate_finder::Chan;
use crate::media_manager::source_thumbnail_filename_candidates;
use crate::organizer::thumbnail_filename_matches;
use crate::send_retry::flood_wait_seconds;
use crate::smart_router::RouterMsg;
use crate::thumbnail_capture::PyError;
use crate::thumbnail_entry::thumbnail_name_for_video;
use crate::vertical_archiver::{get_video_dimensions, video_attribute, SendError};

/// `float(v or 0)`, 0 where Python's `float` raises.
fn py_float_or0(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::String(s)) if !s.is_empty() => py_float_str(s).unwrap_or(0.0),
        _ => 0.0,
    }
}

/// `_telegram_video_signature(message)`: the video's width, height and length (0 when unknown), from Telegram's video attribute, then
/// the file's own length.
pub fn video_signature(m: &RouterMsg) -> (i64, i64, f64) {
    let d = get_video_dimensions(&m.dims);
    let mut duration = m.dims.document.as_deref().and_then(video_attribute).map(|a| py_float_or0(a.duration.as_ref())).unwrap_or(0.0);
    if duration == 0.0 {
        duration = py_float_or0(m.file_duration.as_ref());
    }
    (d.width.unwrap_or(0), d.height.unwrap_or(0), duration)
}

/// `verify_pair_messages`'s keywords.
#[derive(Clone, Debug, PartialEq)]
pub struct VerifyOptions {
    pub expected_video_name: Option<String>,
    pub require_native_video: bool,
    /// `"VIDEO"`, `"FILE"` or none.
    pub destination_mode: Option<String>,
    pub expected_source: Option<RouterMsg>,
    /// The converted video's `width`, `height` and `duration`.
    pub expected_meta: Option<Map<String, Value>>,
    pub require_adjacent: bool,
}

impl Default for VerifyOptions {
    fn default() -> Self {
        Self { expected_video_name: None, require_native_video: true, destination_mode: None, expected_source: None, expected_meta: None, require_adjacent: false }
    }
}

/// `int(v or 0)` of a converted video's value.
fn meta_int(v: Option<&Value>) -> Result<i64, PyError> {
    match v {
        None => Ok(0),
        Some(v) if !py_truthy(v) => Ok(0),
        Some(Value::Number(n)) => Ok(n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0).trunc() as i64)),
        Some(Value::Bool(b)) => Ok(i64::from(*b)),
        Some(Value::String(s)) => py_int_str(s).map_err(|_| ("ValueError".into(), format!("invalid literal for int() with base 10: {}", py_repr_str(s)))),
        Some(other) => Err(("TypeError".into(), format!("int() argument must be a string, a bytes-like object or a real number, not '{}'", py_type_name(other)))),
    }
}

/// `float(v or 0)` of a converted video's value.
fn meta_float(v: Option<&Value>) -> Result<f64, PyError> {
    match v {
        None => Ok(0.0),
        Some(v) if !py_truthy(v) => Ok(0.0),
        Some(Value::Number(n)) => Ok(n.as_f64().unwrap_or(0.0)),
        Some(Value::Bool(b)) => Ok(f64::from(u8::from(*b))),
        Some(Value::String(s)) => py_float_str(s).map_err(|_| ("ValueError".into(), format!("could not convert string to float: {}", py_repr_str(s)))),
        Some(other) => Err(("TypeError".into(), format!("float() argument must be a string or a real number, not '{}'", py_type_name(other)))),
    }
}

/// `verify_pair_messages(video, thumb, ...)`: the checks on a video and its thumbnail already read. A converted video's value that is
/// not a number fails as Python's `int()`/`float()` does; so does an expected name with no last part.
pub fn verify_pair_messages(video: Option<&RouterMsg>, thumb: Option<&RouterMsg>, o: &VerifyOptions) -> Result<(bool, String), PyError> {
    let fail = |text: String| Ok((false, text));
    let Some(video) = video.filter(|v| v.msg.id != 0) else { return fail("destination video message not found".into()) };
    let Some(thumb) = thumb.filter(|t| t.msg.id != 0) else { return fail("destination thumbnail message not found".into()) };
    let (vid, tid) = (video.msg.id, thumb.msg.id);
    if tid <= vid {
        return fail(format!("thumbnail is not after video (video={vid}, thumb={tid})"));
    }
    if o.require_adjacent && Some(tid) != vid.checked_add(1) {
        return fail(format!("thumbnail is not immediately after video (video={vid}, thumb={tid})"));
    }
    let (native, document) = (video.msg.video, video.msg.document.is_some());
    match o.destination_mode.as_deref() {
        Some("VIDEO") if !native => return fail("destination is not a native Telegram VIDEO".into()),
        Some("FILE") if !document || native => return fail("destination is not a Telegram FILE/DOCUMENT".into()),
        Some("VIDEO") | Some("FILE") => {}
        _ if o.require_native_video && !native => return fail("destination video is not a native Telegram video".into()),
        _ if !o.require_native_video && !(native || document) => return fail("destination fallback video/file message has no media".into()),
        _ => {}
    }
    let expected_given = o.expected_video_name.as_deref().filter(|n| !n.is_empty());
    if let Some(expected) = expected_given {
        let actual = video.msg.safe_video_name();
        if actual.to_lowercase() != expected.to_lowercase() {
            return fail(format!("video filename mismatch: expected={expected}, actual={actual}"));
        }
    }
    if let Some(source) = &o.expected_source {
        let (ew, eh, ed) = video_signature(source);
        let (aw, ah, ad) = video_signature(video);
        if ew != 0 && aw != 0 && ew != aw {
            return fail(format!("video width mismatch: expected={ew}, actual={aw}"));
        }
        if eh != 0 && ah != 0 && eh != ah {
            return fail(format!("video height mismatch: expected={eh}, actual={ah}"));
        }
        if ed != 0.0 && ad != 0.0 && (ed - ad).abs() > 2.0 {
            return fail(format!("video duration mismatch: expected={ed:.1}s, actual={ad:.1}s"));
        }
    }
    if let Some(meta) = &o.expected_meta {
        let (ew, eh) = (meta_int(meta.get("width"))?, meta_int(meta.get("height"))?);
        let (aw, ah, ad) = video_signature(video);
        if ew != 0 && aw != 0 && ew != aw {
            return fail(format!("converted width mismatch: expected={ew}, actual={aw}"));
        }
        if eh != 0 && ah != 0 && eh != ah {
            return fail(format!("converted height mismatch: expected={eh}, actual={ah}"));
        }
        let ed = meta_float(meta.get("duration"))?;
        if ed != 0.0 && ad != 0.0 && (ed - ad).abs() > 2.0 {
            return fail(format!("converted duration mismatch: expected={ed:.1}s, actual={ad:.1}s"));
        }
    }
    if thumb.msg.document.is_none() || thumb.msg.photo {
        return fail("destination thumbnail is not an image DOCUMENT".into());
    }
    let thumb_name = thumb.msg.file.as_ref().and_then(|f| f.name.clone()).unwrap_or_default();
    let expected_name = expected_given.map(str::to_string).unwrap_or_else(|| video.msg.safe_video_name());
    let empty_name = || ("ValueError".to_string(), format!("{} has an empty name", py_repr_str(&expected_name)));
    if !thumbnail_filename_matches(&expected_name, &thumb_name).ok_or_else(empty_name)? {
        let names: Vec<String> = source_thumbnail_filename_candidates(&expected_name).ok_or_else(empty_name)?.iter().map(|n| py_repr_str(n)).collect();
        let shown = if thumb_name.is_empty() { "[none]" } else { &thumb_name };
        return fail(format!("thumbnail filename mismatch: expected one of=[{}], actual={shown}", names.join(", ")));
    }
    Ok((true, "video + thumbnail pair verified".into()))
}

/// What the checks and copies ask of the app.
pub trait VerifyHost {
    /// `client.get_messages(chan, ids=[...])`: the messages in the order asked (`None` for one that is not there).
    fn get_messages(&self, chan: &Chan, ids: &[i64]) -> Result<Vec<Option<RouterMsg>>, PyError>;
    /// `delete_messages(client, source, ids)`
    fn delete_messages(&self, source: &Chan, ids: &[i64]) -> Result<(), PyError>;
    /// `_download_media_governed(client, thumbnail, file=path, progress_callback=progress_printer("THUMBNAIL DL"))`: where it landed.
    fn download(&self, thumbnail: &RouterMsg, path: &Path) -> Result<Option<PathBuf>, SendError>;
    /// `client.send_file(destination, path, force_document=True, attributes=[DocumentAttributeFilename(name)],
    /// progress_callback=progress_printer("THUMBNAIL UP"))`: the posted message's id.
    fn send_document(&self, destination: &Chan, path: &Path, name: &str) -> Result<i64, SendError>;
    /// `print(line)`
    fn print(&self, line: &str);
    /// `asyncio.sleep(seconds)`
    fn sleep(&self, seconds: i64);
}

/// `int(x)` of a destination id as saved (checked truthy first).
fn id_of(v: &Value) -> Result<i64, PyError> {
    meta_int(Some(v))
}

/// `verify_destination_pair(client, destination, video_id, thumbnail_id, ...)`: both messages read at once, then checked. Python's
/// default for `require_adjacent` here is `True`.
pub fn verify_destination_pair<H: VerifyHost>(host: &H, destination: &Chan, video_id: &Value, thumbnail_id: &Value, o: &VerifyOptions) -> Result<(bool, String), PyError> {
    if !py_truthy(video_id) || !py_truthy(thumbnail_id) {
        return Ok((false, "missing destination message IDs".into()));
    }
    let fetched = id_of(video_id).and_then(|v| Ok((v, id_of(thumbnail_id)?))).and_then(|(v, t)| host.get_messages(destination, &[v, t]));
    let mut fetched = match fetched {
        Ok(f) => f,
        Err((class, text)) => return Ok((false, format!("destination fetch failed: {class}: {text}"))),
    };
    fetched.resize(fetched.len().max(2), None);
    verify_pair_messages(fetched[0].as_ref(), fetched[1].as_ref(), o)
}

/// `delete_source_after_verify(client, source, message_ids)`: the messages deleted, then read again; any still there is an error.
pub fn delete_source_after_verify<H: VerifyHost>(host: &H, source: &Chan, message_ids: &[i64]) -> Result<(), PyError> {
    let ids: Vec<i64> = message_ids.iter().copied().filter(|x| *x != 0).collect();
    if ids.is_empty() {
        return Ok(());
    }
    host.delete_messages(source, &ids)?;
    let runtime = |text: String| ("RuntimeError".to_string(), text);
    match host.get_messages(source, &ids) {
        Ok(left) => {
            let left: Vec<i64> = left.iter().flatten().map(|m| m.msg.id).filter(|id| *id != 0).collect();
            if left.is_empty() {
                Ok(())
            } else {
                Err(runtime(format!(
                    "source deletion could not be confirmed for message IDs: {}",
                    left.iter().map(i64::to_string).collect::<Vec<_>>().join(", ")
                )))
            }
        }
        Err(e) if e.0 == "RuntimeError" => Err(e),
        Err((class, text)) => Err(runtime(format!("could not confirm source deletion: {class}: {text}"))),
    }
}

/// A FloodWait waited out (its seconds and two more), or the error.
fn wait_out<H: VerifyHost>(host: &H, e: SendError) -> Result<(), PyError> {
    let wait = flood_wait_seconds(&e);
    if wait == 0 {
        return Err(e.into());
    }
    host.print(&format!("\nTelegram flood wait detected: {wait}s. Waiting {}s...", wait + 2));
    host.sleep(wait + 2);
    Ok(())
}

/// `copy_thumbnail_as_document_canonical(client, destination, source, thumbnail, video_name, tempdir)` (and
/// `copy_existing_thumbnail`, which is the same): the thumbnail downloaded and posted as a document under its own image name, else the
/// video's thumbnail name; the download is removed afterwards.
pub fn copy_thumbnail_as_document<H: VerifyHost>(host: &H, destination: &Chan, thumbnail: &RouterMsg, video_name: &str, tempdir: &Path) -> Result<i64, PyError> {
    let raw = thumbnail.msg.file.as_ref().and_then(|f| f.name.as_deref()).unwrap_or("");
    let source_name = py_strip(raw);
    let lower = source_name.to_lowercase();
    let target = if [".jpg", ".jpeg", ".png", ".webp"].iter().any(|e| lower.ends_with(e)) { source_name.to_string() } else { thumbnail_name_for_video(video_name) };
    let temp_path = tempdir.join(&target);
    let mut downloaded: Option<PathBuf> = None;
    let result = (|| -> Result<i64, PyError> {
        host.print(&format!("  Downloading source thumbnail temporarily: msg={}", thumbnail.msg.id));
        loop {
            match host.download(thumbnail, &temp_path) {
                Ok(got) => {
                    downloaded = got;
                    break;
                }
                Err(e) => wait_out(host, e)?,
            }
        }
        let Some(path) = downloaded.clone().filter(|p| p.exists()) else {
            return Err(("RuntimeError".into(), "could not download source thumbnail".into()));
        };
        host.print(&format!("\n  Uploading canonical thumbnail DOCUMENT: {target}"));
        loop {
            match host.send_document(destination, &path, &target) {
                Ok(id) => return Ok(id),
                Err(e) => wait_out(host, e)?,
            }
        }
    })();
    if let Some(path) = downloaded.filter(|p| p.exists()) {
        let _ = std::fs::remove_file(path);
    }
    result
}
