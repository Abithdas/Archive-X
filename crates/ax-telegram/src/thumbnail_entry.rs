//! The thumbnail engine's single still and its per-message entry point (`media_manager/mm_thumbnail_engine.py`:
//! `_ffmpeg_single_still`, `generate_fast_legacy_thumbnail`, `generate_v20_from_stream`, `create_thumbnail_for_message`; and
//! `mm_smart_router.thumbnail_name_for_video`, the file's name).
//!
//! A message's thumbnail always comes from the video's own bytes, never from the preview Telegram embeds, which Telegram may replace
//! with a placeholder. An MP4, MOV or M4V takes the direct MP4 run first (`smart_thumbnail`). Any other container takes one still from
//! FFmpeg over the range bridge first. When the direct run fails for any reason but a Telegram flood, the still is the last resort. A
//! flood stops the video there, so that the same reads are not tried again at once.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::media_manager::path_name;
use crate::snapshot_frames::float_or0;
use crate::thumbnail_capture::{probe_command, remote_video_metadata, single_still_command, single_still_result, single_still_target, PyError, Run, PROBE_TIMEOUT, STILL_TIMEOUT};

fn runtime(text: impl Into<String>) -> PyError {
    ("RuntimeError".into(), text.into())
}

/// `thumbnail_name_for_video(video_name)`: the video's name without its extension, and `.jpg`.
pub fn thumbnail_name_for_video(video_name: &str) -> String {
    let name = video_name.trim_matches(ax_config::pyfmt::is_py_space);
    if name.is_empty() {
        return "thumbnail.jpg".into();
    }
    let (stem, _) = ax_core::split_names::stem_suffix(path_name(name));
    format!("{}.jpg", if stem.is_empty() { name } else { stem })
}

/// What a single still asks of the app.
pub trait StillHost {
    /// `find_app_ffmpeg()`
    fn ffmpeg(&self) -> Option<String>;
    /// `find_app_ffprobe()`
    fn ffprobe(&self) -> Option<String>;
    /// `start_temp_http_server(source)`: the bridge's URL.
    fn start_bridge(&self) -> Result<String, PyError>;
    /// The bridge's `shutdown`, `server_close` and the thread's `join(timeout=2)`.
    fn stop_bridge(&self);
    /// FFprobe's run: its exit code, stdout and stderr (`Err` for what `subprocess.run` raised, a timeout's `TimeoutExpired` included).
    fn probe(&self, cmd: &[String], timeout: u64) -> Result<(i32, Vec<u8>, Vec<u8>), PyError>;
    /// FFmpeg's run: its exit code and stderr, `None` when it ran out of time.
    fn run(&self, cmd: &[String], timeout: u64) -> Result<Option<(i32, Vec<u8>)>, PyError>;
    /// `Image.open(path).verify()`
    fn verify_image(&self, path: &Path) -> Result<(), PyError>;
}

/// `_ffmpeg_single_still(source, display_name, output_path, target_seconds=, metadata=)`: one still of at most 640×360 from FFmpeg
/// over the bridge, at the time asked or at 35% of the video (FFprobe's length when the metadata has none; one second when no length
/// is known). The bridge is stopped whatever happens.
pub fn single_still<H: StillHost>(host: &H, output: &Path, target_seconds: Option<f64>, metadata: Option<&Map<String, Value>>) -> Result<PathBuf, PyError> {
    let mut bridge = false;
    let result = (|| {
        let ffmpeg = host.ffmpeg();
        let ffprobe = if metadata.is_none() { host.ffprobe() } else { None };
        let ffmpeg = ffmpeg.filter(|f| !f.is_empty()).ok_or_else(|| runtime("FFmpeg is required for thumbnail generation"))?;
        let url = host.start_bridge()?;
        bridge = true;
        let mut duration = float_or0(metadata.and_then(|m| m.get("duration")))?;
        if duration <= 0.0 {
            if let Some(ffprobe) = ffprobe.filter(|f| !f.is_empty()) {
                let (code, stdout, stderr) = host.probe(&probe_command(&ffprobe, &url), PROBE_TIMEOUT)?;
                let probed = remote_video_metadata(code, &stdout, &stderr)?;
                duration = probed.duration;
            }
        }
        let target = single_still_target(target_seconds, duration);
        if let Some(parent) = output.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|e| ("OSError".to_string(), e.to_string()))?;
        }
        let cmd = single_still_command(&ffmpeg, &url, target, output);
        let run = match host.run(&cmd, STILL_TIMEOUT)? {
            None => Run::Timeout,
            Some((code, stderr)) => Run::Done { code, stderr, output_size: fs::metadata(output).ok().filter(|m| m.is_file()).map(|m| m.len()) },
        };
        single_still_result(&cmd, &run)?;
        host.verify_image(output)?;
        Ok(output.to_path_buf())
    })();
    if bridge {
        host.stop_bridge();
    }
    result
}

/// What `create_thumbnail_for_message` asks of the app.
pub trait EntryHost {
    /// `THUMBNAILS_UNAVAILABLE_REASON`
    fn unavailable_reason(&self) -> Option<String>;
    /// `source.size`, once the message's range source is made.
    fn size(&self) -> i64;
    /// `safe_video_name(message)`
    fn video_name(&self) -> String;
    /// Whether Pillow loaded (`Image is not None`).
    fn pillow(&self) -> bool;
    /// `_ffmpeg_single_still(source, name, out)` (behind `generate_fast_legacy_thumbnail` and `generate_v20_from_stream` too).
    fn still(&self, name: &str, out: &Path) -> Result<(), PyError>;
    /// `_smart_thumbnail_from_telegram(source, name, out)`
    fn smart(&self, name: &str, out: &Path) -> Result<bool, PyError>;
    /// `print(line)`
    fn print(&self, line: &str);
    /// `source.close()` (what it raises is ignored).
    fn close(&self);
}

/// The error a Telegram flood during the direct run becomes.
pub const FLOOD_STOP: &str = "Telegram rate-limited video byte-range reads; thumbnail generation stopped for this video without using a placeholder";

/// `create_thumbnail_for_message(client, entity, message, tempdir)`: the thumbnail's file in `tempdir`, named after the video.
pub fn create_thumbnail_for_message<H: EntryHost>(host: &H, tempdir: &Path) -> Result<PathBuf, PyError> {
    if let Some(reason) = host.unavailable_reason().filter(|r| !r.is_empty()) {
        return Err(runtime(reason));
    }
    if host.size() <= 0 {
        return Err(runtime("Telegram did not report a usable video size"));
    }
    let out = tempdir.join(thumbnail_name_for_video(&host.video_name()));
    let result = (|| {
        let name = host.video_name();
        let (_, suffix) = ax_core::split_names::stem_suffix(path_name(&name));
        if !matches!(suffix.to_lowercase().as_str(), ".mp4" | ".mov" | ".m4v") {
            host.print("  Using fast sequential thumbnail mode for legacy container...");
            match host.still(&name, &out) {
                Ok(()) => return Ok(out.clone()),
                Err((class, text)) => host.print(&format!("  Fast legacy thumbnail failed: {class}: {text}")),
            }
        }
        if !host.pillow() {
            host.print("  Pillow unavailable; using FFmpeg single-frame fallback...");
            host.still(&name, &out)?;
            return Ok(out.clone());
        }
        let smart_ok = match host.smart(&name, &out) {
            Ok(ok) => ok,
            Err((class, _)) if class == "TelegramRangeFloodError" => return Err(runtime(FLOOD_STOP)),
            Err((class, text)) => {
                host.print(&format!("Smart MP4 path unavailable: {class}: {text}"));
                false
            }
        };
        if smart_ok {
            return Ok(out.clone());
        }
        host.print("Falling back to FFmpeg HTTP-range mode for this video...");
        host.still(&name, &out)?;
        Ok(out.clone())
    })();
    host.close();
    result
}
