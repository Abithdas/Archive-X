//! Copying one source message to the transfer's destination (`media_manager/mm_vertical_mover.py`: `copy_media_to_destination`).
//!
//! A destination of files gets a Telegram-side copy of the media as a document (with the cover as its thumbnail when there is one).
//! A destination of videos needs a cover: a source video is sent again with it, and a source file becomes a native video by uploading a
//! prepared local MP4, or, without one, by downloading the file once and uploading it. A FloodWait is waited out, 2 seconds longer than
//! asked, and the send is tried again; any other failure is raised.

use std::path::Path;

use serde_json::Value;

use crate::media_manager::{human_size, path_name};
use crate::mover_scan::PyFault;
use crate::send_retry::flood_wait_seconds;
use crate::smart_router::RouterMsg;

/// What the copy asks of the app.
pub trait CopyHost {
    /// The message a send gives back.
    type Sent;
    /// `print(line)`
    fn print(&self, line: &str);
    /// `_transfer_timing.TIMER.flood(seconds)`
    fn flood(&self, seconds: i64);
    /// `asyncio.sleep(seconds)`
    fn sleep(&self, seconds: f64);
    /// `client.send_file(destination, message.media, caption=, parse_mode="html", force_document=True, allow_cache=True, thumb=)`,
    /// with the cover and its file name as the thumbnail. A single message is a list of one.
    fn send_document(&self, thumb: Option<(&[u8], &str)>, caption: &str) -> Result<Vec<Self::Sent>, PyFault>;
    /// `send_existing_video_with_cover(client, destination, message, cover, caption=, cover_upload=)`
    fn send_existing_video(&self, cover: &[u8], caption: &str) -> Result<Self::Sent, PyFault>;
    /// `send_local_video_with_cover(client, destination, path, cover, caption=, supports_streaming=True, ...)`; `prepared` is the
    /// prepared video's metadata and display name (with the upload's progress lines), `None` for the downloaded file.
    fn send_local_video(&self, path: &str, cover: &[u8], caption: &str, prepared: Option<(&Value, &str)>) -> Result<Self::Sent, PyFault>;
    /// The file's size, `None` when it does not exist.
    fn file_size(&self, path: &str) -> Option<u64>;
    /// `_download_media_governed(client, message, file=path, ...)`: where it saved the file.
    fn download(&self, path: &str) -> Result<Option<String>, PyFault>;
    /// `Path(path).unlink()`
    fn unlink(&self, path: &str) -> Result<(), PyFault>;
}

/// What the caller prepared upstream (`copy_media_to_destination`'s keyword arguments).
#[derive(Clone, Debug, Default)]
pub struct CopyInput<'a> {
    /// `"FILE"` for documents; anything else is a destination of videos.
    pub destination_mode: &'a str,
    pub tempdir: &'a str,
    pub cover: Option<&'a [u8]>,
    pub caption: &'a str,
    pub prepared_local_video: Option<&'a str>,
    pub prepared_video_meta: Option<&'a Value>,
    pub prepared_display_name: Option<&'a str>,
}

fn runtime(text: &str) -> PyFault {
    PyFault { class: "RuntimeError".into(), text: text.into(), seconds: 0 }
}

const NEEDS_COVER: &str = "Telegram Media Manager requires a custom cover for every destination video";

/// Runs `send`, waiting out each FloodWait (2 seconds longer than asked) and trying again.
fn with_flood_retry<H: CopyHost, T>(host: &H, mut send: impl FnMut() -> Result<T, PyFault>) -> Result<T, PyFault> {
    loop {
        match send() {
            Ok(sent) => return Ok(sent),
            Err(e) => {
                let wait = flood_wait_seconds(&e);
                if wait == 0 {
                    return Err(e);
                }
                host.flood(wait);
                let longer = wait.saturating_add(2);
                host.print(&format!("\nTelegram flood wait: {wait}s. Waiting {longer}s..."));
                host.sleep(longer as f64);
            }
        }
    }
}

/// `copy_media_to_destination(client, destination, source, message, destination_mode, tempdir, ...)`
pub fn copy_media_to_destination<H: CopyHost>(host: &H, message: &RouterMsg, input: &CopyInput<'_>) -> Result<H::Sent, PyFault> {
    let name = message.msg.safe_video_name();
    let cover = input.cover.filter(|c| !c.is_empty());
    let caption = input.caption;
    if input.destination_mode == "FILE" {
        let thumb_name = format!("{name}.jpg");
        let mut sent = with_flood_retry(host, || host.send_document(cover.map(|c| (c, thumb_name.as_str())), caption))?;
        if sent.is_empty() {
            return Err(PyFault { class: "IndexError".into(), text: "list index out of range".into(), seconds: 0 });
        }
        return Ok(sent.swap_remove(0));
    }
    if message.msg.video {
        let cover = cover.ok_or_else(|| runtime(NEEDS_COVER))?;
        return host.send_existing_video(cover, caption);
    }
    let cover = cover.ok_or_else(|| runtime(NEEDS_COVER))?;
    if let Some(path) = input.prepared_local_video {
        let size = host.file_size(path).filter(|s| *s > 0).ok_or_else(|| runtime(&format!("prepared FILE->VIDEO output is missing: {path}")))?;
        let display = input.prepared_display_name.filter(|n| !n.is_empty()).map(str::to_string).unwrap_or_else(|| path_name(path).to_string());
        host.print(&format!("  FILE -> VIDEO HIFI: uploading prepared streamable MP4 {} ({})", path_name(path), human_size(size as f64)));
        let meta = input.prepared_video_meta.cloned().unwrap_or(Value::Null);
        return with_flood_retry(host, || host.send_local_video(path, cover, caption, Some((&meta, &display))));
    }
    host.print("  FILE -> VIDEO: HIFI temporary download + normalize + VIDEO upload.");
    let temp_path = Path::new(input.tempdir).join(&name).to_string_lossy().into_owned();
    let mut downloaded: Option<String> = None;
    let result = (|| {
        downloaded = host.download(&temp_path)?.filter(|p| !p.is_empty());
        let path = downloaded.clone().filter(|p| host.file_size(p).is_some()).ok_or_else(|| runtime("source file download failed"))?;
        with_flood_retry(host, || host.send_local_video(&path, cover, caption, None))
    })();
    // The temporary download is removed whatever happened; a failure to remove it is ignored, as in Python.
    if let Some(path) = downloaded.filter(|p| host.file_size(p).is_some()) {
        let _ = host.unlink(&path);
    }
    result
}
