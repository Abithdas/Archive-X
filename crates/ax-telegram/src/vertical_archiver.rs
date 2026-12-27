//! The Media Manager's vertical video archiver, its shared parts (`media_manager/mm_vertical_archiver.py`: `get_video_dimensions`,
//! `state_key`, `forward_without_tag_safe`, `upload_thumbnail_document`, `upload_thumbnail_bytes_document`,
//! `_destination_delivery_lock`, `_await_thumbnail_watchdog`, `generate_thumbnail_with_timeout`).
//!
//! A video is vertical when Telegram's own video attribute says it is taller than wide, with a rotation of 90° or 270° turning it. No
//! video is read for this. A video goes to its destination from Telegram's own copy, with no caption. Its thumbnail follows as a JPG
//! document right after it, and Telegram shows it above. One destination takes one delivery at a time, so the two stay next to each
//! other. Every send waits out a FloodWait (its seconds and two more) and tries again.

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ax_config::pyfmt::{is_py_space, py_int_str};
use serde_json::Value;

use crate::cover::{upload_was_refused, CoverReuse};
use crate::media_manager::path_name;
use crate::send_retry::{flood_wait_seconds, Fault};
use crate::thumbnail_capture::PyError;

/// `THUMBNAIL_TIMEOUT_SECONDS`: when the thumbnail watchdog says the work is slow (it never stops it).
pub const THUMBNAIL_TIMEOUT_SECONDS: f64 = 90.0;

/// One of a document's attributes, as far as the archiver reads it (a field the attribute does not have is `None`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RawAttr {
    /// The attribute's type (`DocumentAttributeVideo`, `DocumentAttributeFilename`, …).
    pub class: String,
    pub w: Option<Value>,
    pub h: Option<Value>,
    pub rotation: Option<Value>,
    pub supports_streaming: Option<Value>,
    /// The attribute's length (read by the smart router's media signature).
    pub duration: Option<Value>,
}

/// What `get_video_dimensions` reads of a message.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DimsInput {
    /// `message.document.attributes` (`None` with no document).
    pub document: Option<Vec<RawAttr>>,
    /// `message.file.width` and `.height`.
    pub file_width: Option<Value>,
    pub file_height: Option<Value>,
    /// `message.media.document.attributes`
    pub media_document: Vec<RawAttr>,
}

/// A video's picture: its width and height (`None` when unknown), the rotation (0–359) and whether it streams (as Telegram says).
#[derive(Clone, Debug, PartialEq)]
pub struct Dims {
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub rotation: i64,
    pub supports_streaming: Option<Value>,
}

/// `int(v)`, `None` where Python's `int` raises.
fn py_int(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64)),
        Value::String(s) => py_int_str(s).ok(),
        _ => None,
    }
}

/// `_video_attribute(message)`: the first attribute that is Telegram's video attribute, or any video attribute with a size.
pub fn video_attribute(attrs: &[RawAttr]) -> Option<&RawAttr> {
    attrs.iter().find(|a| {
        let name = a.class.to_lowercase();
        name.contains("documentattributevideo") || (name.contains("video") && a.w.is_some() && a.h.is_some())
    })
}

/// `get_video_dimensions(message)`: from Telegram's video attribute first, then the file's own size, then the media's attributes, with
/// a 90° or 270° rotation swapping width and height.
pub fn get_video_dimensions(m: &DimsInput) -> Dims {
    let (mut width, mut height, mut rotation, mut streaming) = (None, None, None, None);
    if let Some(attr) = m.document.as_deref().and_then(video_attribute) {
        width = attr.w.clone().filter(|v| !v.is_null());
        height = attr.h.clone().filter(|v| !v.is_null());
        rotation = attr.rotation.clone().filter(|v| !v.is_null());
        streaming = attr.supports_streaming.clone().filter(|v| !v.is_null());
    }
    if width.is_none() {
        width = m.file_width.clone().filter(|v| !v.is_null());
    }
    if height.is_none() {
        height = m.file_height.clone().filter(|v| !v.is_null());
    }
    for raw in &m.media_document {
        if width.is_none() && raw.w.is_some() {
            width = raw.w.clone().filter(|v| !v.is_null());
        }
        if height.is_none() && raw.h.is_some() {
            height = raw.h.clone().filter(|v| !v.is_null());
        }
        if rotation.is_none() && raw.rotation.is_some() {
            rotation = raw.rotation.clone().filter(|v| !v.is_null());
        }
        if streaming.is_none() && raw.supports_streaming.is_some() {
            streaming = raw.supports_streaming.clone().filter(|v| !v.is_null());
        }
    }
    let mut width = width.as_ref().and_then(py_int);
    let mut height = height.as_ref().and_then(py_int);
    let rotation = rotation.as_ref().and_then(py_int).unwrap_or(0).rem_euclid(360);
    if matches!(rotation, 90 | 270) && width.is_some_and(|w| w != 0) && height.is_some_and(|h| h != 0) {
        std::mem::swap(&mut width, &mut height);
    }
    Dims { width, height, rotation, supports_streaming: streaming }
}

/// `state_key(source, destination, message_id)`
pub fn state_key(source: i64, destination: i64, message_id: i64) -> String {
    format!("{source}:{destination}:{message_id}")
}

/// A send's failure: Python's exception class and text, and the FloodWait it carries as a number (`exc.seconds`).
#[derive(Clone, Debug, PartialEq)]
pub struct SendError {
    pub class: String,
    pub text: String,
    pub seconds: i64,
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl Fault for SendError {
    fn seconds(&self) -> i64 {
        self.seconds
    }
}

impl From<SendError> for PyError {
    fn from(e: SendError) -> Self {
        (e.class, e.text)
    }
}

/// What a send asks of the app.
pub trait SendHost {
    /// A message a send made (its id, say).
    type Sent;
    /// An uploaded contact sheet's handle.
    type Uploaded;
    /// `client.send_file(destination, message.media, caption=None, force_document=False, supports_streaming=False, allow_cache=True)`
    /// (the first message when Telegram answers several).
    fn send_media(&self, destination: i64, message: i64) -> impl Future<Output = Result<Self::Sent, SendError>> + Send;
    /// `client.send_file(destination, payload, force_document=, progress_callback=progress_printer("THUMBNAIL"))` with the bytes under
    /// `name`.
    fn send_bytes(&self, destination: i64, bytes: &[u8], name: &str, force_document: bool) -> impl Future<Output = Result<Self::Sent, SendError>> + Send;
    /// `client.send_file(destination, uploaded, force_document=True, mime_type="image/jpeg", attributes=[DocumentAttributeFilename(name)])`
    fn send_uploaded(&self, destination: i64, uploaded: &Self::Uploaded, name: &str) -> impl Future<Output = Result<Self::Sent, SendError>> + Send;
    /// `_transfer_timing.TIMER.flood(seconds)`
    fn timer_flood(&self, seconds: i64);
    /// `_transfer_timing.TIMER.reuse(ok)`
    fn timer_reuse(&self, ok: bool);
    /// `print(line)`
    fn print(&self, line: &str);
    /// `asyncio.sleep(seconds)`
    fn sleep(&self, seconds: i64) -> impl Future<Output = ()> + Send;
}

/// The FloodWait to wait out, said and counted; `None` for any other error.
async fn flood<H: SendHost>(host: &H, e: &SendError) -> Option<()> {
    let wait = flood_wait_seconds(e);
    if wait <= 0 {
        return None;
    }
    host.timer_flood(wait);
    host.print(&format!("\nTelegram flood wait detected: {wait}s. Waiting {}s...", wait + 2));
    host.sleep(wait + 2).await;
    Some(())
}

/// `forward_without_tag_safe(client, destination, source, message)`: the video sent again from Telegram's own copy, with no caption.
pub async fn forward_without_tag<H: SendHost>(host: &H, destination: i64, message: i64) -> Result<H::Sent, SendError> {
    loop {
        match host.send_media(destination, message).await {
            Ok(sent) => return Ok(sent),
            Err(e) => {
                if flood(host, &e).await.is_none() {
                    return Err(e);
                }
            }
        }
    }
}

/// The document name of a contact sheet's file: its name without `_contact-sheet.jpg` (then `_telegram_archive_contact_sheet.jpg`),
/// and `.jpg`; `thumbnail.jpg` when nothing is left.
pub fn sheet_document_name(file_name: &str) -> String {
    let stem = file_name.strip_suffix("_contact-sheet.jpg").unwrap_or(file_name);
    let stem = stem.strip_suffix("_telegram_archive_contact_sheet.jpg").unwrap_or(stem);
    if stem.is_empty() {
        "thumbnail.jpg".into()
    } else {
        format!("{stem}.jpg")
    }
}

/// `upload_thumbnail_document(client, destination, path)`: the contact sheet at `path` posted as a JPG document.
pub async fn upload_thumbnail_document<H: SendHost>(host: &H, destination: i64, path: &Path) -> Result<H::Sent, SendError> {
    let missing = || SendError { class: "RuntimeError".into(), text: "Telegram delivery contact sheet is missing or empty".into(), seconds: 0 };
    let bytes = match std::fs::metadata(path) {
        Ok(m) if m.is_file() && m.len() > 0 => std::fs::read(path).map_err(|e| SendError { class: "OSError".into(), text: e.to_string(), seconds: 0 })?,
        _ => return Err(missing()),
    };
    let name = sheet_document_name(&path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    loop {
        match host.send_bytes(destination, &bytes, &name, true).await {
            Ok(sent) => return Ok(sent),
            Err(e) => {
                if flood(host, &e).await.is_none() {
                    return Err(e);
                }
            }
        }
    }
}

/// The document name of a video's thumbnail: the video's name without its extension, and `.jpg`.
pub fn thumbnail_document_name(video_name: &str) -> String {
    if video_name.trim_matches(is_py_space).is_empty() {
        return "thumbnail.jpg".into();
    }
    let (stem, _) = ax_core::split_names::stem_suffix(path_name(video_name));
    format!("{stem}.jpg")
}

/// `upload_thumbnail_bytes_document(client, destination, thumb_bytes, video_name, uploaded=)`: the cover's own bytes posted as a JPG
/// document. A sheet already uploaded for the cover is posted as it is; the first time Telegram refuses it (no message was made), reuse
/// is switched off and the bytes are uploaded again.
pub async fn upload_thumbnail_bytes_document<H: SendHost>(
    host: &H,
    reuse: &CoverReuse,
    destination: i64,
    thumb: &[u8],
    video_name: &str,
    uploaded: Option<&H::Uploaded>,
) -> Result<H::Sent, SendError> {
    if thumb.is_empty() {
        return Err(SendError { class: "RuntimeError".into(), text: "Cannot post an empty thumbnail".into(), seconds: 0 });
    }
    let name = thumbnail_document_name(video_name);
    if let Some(handle) = uploaded.filter(|_| reuse.enabled()) {
        loop {
            match host.send_uploaded(destination, handle, &name).await {
                Ok(sent) => {
                    host.timer_reuse(true);
                    return Ok(sent);
                }
                Err(e) => {
                    if flood(host, &e).await.is_some() {
                        continue;
                    }
                    if !upload_was_refused(&e.class, &e.text) {
                        return Err(e);
                    }
                    reuse.disable();
                    host.timer_reuse(false);
                    break;
                }
            }
        }
    }
    loop {
        match host.send_bytes(destination, thumb, &name, true).await {
            Ok(sent) => return Ok(sent),
            Err(e) => {
                if flood(host, &e).await.is_none() {
                    return Err(e);
                }
            }
        }
    }
}

/// `_destination_delivery_lock(destination)`: one lock a destination, so that a video and its thumbnail stay next to each other.
#[derive(Default)]
pub struct DeliveryLocks(Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>);

impl DeliveryLocks {
    /// The destination's lock (made the first time).
    pub fn lock_for(&self, destination: i64) -> Arc<tokio::sync::Mutex<()>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).entry(destination).or_default().clone()
    }
}

/// `_await_thumbnail_watchdog(awaitable, timeout=, label=)`: the work's answer. Past `timeout` seconds it is said to be slow and awaited
/// on; it is never stopped, so that Telegram's range reads can finish.
pub async fn await_thumbnail_watchdog<F: Future>(work: F, timeout: f64, label: &str, print: impl Fn(&str)) -> F::Output {
    let mut work = std::pin::pin!(work);
    match tokio::time::timeout(Duration::from_secs_f64(timeout.max(0.0)), &mut work).await {
        Ok(out) => out,
        Err(_) => {
            print(&format!(
                "  Thumbnail watchdog reached {}s for {label}; continuing without cancellation so Telegram range requests can settle...",
                py_round0(timeout)
            ));
            work.await
        }
    }
}

/// `f"{x:.0f}"` (rounding half to even, as Python does).
fn py_round0(x: f64) -> String {
    format!("{:.0}", x.round_ties_even())
}

/// What `generate_thumbnail_with_timeout` asks of the app.
pub trait ThumbnailSource {
    /// With the app's database: `ensure_playback_snapshot(db, adapter, channel, message, message=)`'s picture; `None` without one.
    fn playback_snapshot(&self) -> Option<impl Future<Output = Result<Vec<u8>, PyError>> + Send>;
    /// `create_thumbnail_for_message(client, source, message, tempdir)`
    fn create_thumbnail(&self) -> impl Future<Output = Result<std::path::PathBuf, PyError>> + Send;
    /// `safe_video_name(message)`
    fn video_name(&self) -> String;
    /// `print(line, flush=True)`
    fn print(&self, line: &str);
}

/// `generate_thumbnail_with_timeout(client, source, message, tempdir)`: with the app's database, the playback snapshot written to
/// `tempdir` under the video's thumbnail name; else the message's thumbnail made under the watchdog.
pub async fn generate_thumbnail_with_timeout<S: ThumbnailSource>(src: &S, tempdir: &Path) -> Result<std::path::PathBuf, PyError> {
    if let Some(snapshot) = src.playback_snapshot() {
        let bytes = snapshot.await?;
        let out = tempdir.join(crate::thumbnail_entry::thumbnail_name_for_video(&src.video_name()));
        std::fs::write(&out, bytes).map_err(|e| ("OSError".to_string(), e.to_string()))?;
        return Ok(out);
    }
    let label = src.video_name();
    await_thumbnail_watchdog(src.create_thumbnail(), THUMBNAIL_TIMEOUT_SECONDS, &label, |l| src.print(l)).await
}
