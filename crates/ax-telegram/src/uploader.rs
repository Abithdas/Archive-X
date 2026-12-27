//! The local uploader's file helpers (`engines/uploader.py`, "Discovery and captions", "FFmpeg preparation", "Pipeline isolation"):
//! which files of a folder are videos to send, when one is still being copied, the name Telegram gets, the probe read from
//! `ffprobe`'s JSON, the orientation viewers see, the even sizes and commands of a re-encode, whether an MP4 already streams,
//! the queue's order, the id the inventory gives a local video, and the source's removal once its delivery is verified.
//!
//! Not yet: `run` and the steps it takes (the manifest prefetch, the catalogue, the delivery commit).

use std::collections::HashSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

use ax_config::pyfmt::{py_repr_str, py_strip, py_truthy, py_type_name};
use ax_db::rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::media_names::VIDEO_EXTENSIONS;
use crate::send_retry::Pause;
use crate::split::{py_float, py_int, py_str};
use crate::transfer_manager::TransferError;
use crate::{TelegramApi, TelegramError};

/// `MAX_UPLOAD_BYTES`: 4 GiB, Telegram Premium's limit.
pub const MAX_UPLOAD_BYTES: i64 = 4 * 1024 * 1024 * 1024;
/// `WORK_DIR_NAME`
pub const WORK_DIR_NAME: &str = ".archivex_upload_work";
/// `STABLE_AFTER_SECONDS`: a file changed this recently may still be copying.
pub const STABLE_AFTER_SECONDS: f64 = 60.0;

/// `Path(name).suffix`: the last part's last dot and what follows (none for a leading or trailing dot).
fn suffix(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => &name[i..],
        _ => "",
    }
}

/// `Path(name).stem`
fn stem(name: &str) -> &str {
    &name[..name.len() - suffix(name).len()]
}

fn name_of(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The path's parts as `PurePath.parts` gives them: the root (and drive) first, then each name.
fn parts(path: &Path) -> Vec<String> {
    path.components()
        .filter(|c| !matches!(c, Component::CurDir))
        .map(|c| match c {
            Component::Prefix(p) => p.as_os_str().to_string_lossy().into_owned(),
            Component::RootDir => std::path::MAIN_SEPARATOR.to_string(),
            other => other.as_os_str().to_string_lossy().into_owned(),
        })
        .collect()
}

/// `_is_app_artifact(path, folder)`: a file this app made itself (in a hidden folder, a hidden file or tombstone, a `_upload` copy,
/// a `._telegram_archive_` temporary), which is never a new video.
pub fn is_app_artifact(path: &Path, folder: &Path) -> bool {
    let rel = match path.strip_prefix(folder) {
        Ok(rel) => parts(rel),
        Err(_) => parts(path),
    };
    if rel.iter().any(|p| p.starts_with('.')) {
        return true;
    }
    let name = name_of(path);
    stem(&name).to_lowercase().ends_with("_upload") || name.to_lowercase().contains("._telegram_archive_")
}

/// How Python orders two paths: by their parts, compared as text (case folded on Windows).
fn path_key(path: &Path) -> Vec<String> {
    let text = path.to_string_lossy().into_owned();
    if cfg!(windows) {
        text.replace('/', "\\").to_lowercase().split('\\').map(str::to_string).collect()
    } else {
        text.split('/').map(str::to_string).collect()
    }
}

fn is_video_name(name: &str) -> bool {
    let ext = suffix(name).to_lowercase();
    ext.strip_prefix('.').is_some_and(|e| VIDEO_EXTENSIONS.contains(&e))
}

fn walk(dir: &Path, recursive: bool, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if recursive && fs::symlink_metadata(&path).map(|m| m.is_dir()).unwrap_or(false) {
            out.push(path.clone());
            walk(&path, true, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}

/// `find_videos(folder, include_subfolders=)`: the videos directly in the folder (or under it), sorted as Python sorts paths,
/// without the app's own files.
pub fn find_videos(folder: &Path, include_subfolders: bool) -> std::io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    walk(folder, include_subfolders, &mut found)?;
    let mut videos: Vec<PathBuf> = found.into_iter().filter(|p| is_video_name(&name_of(p)) && p.is_file() && !is_app_artifact(p, folder)).collect();
    videos.sort_by_key(|p| path_key(p));
    Ok(videos)
}

/// `is_still_changing(path, now=)`: modified less than a minute before `now` (or unreadable), so probably still being copied.
pub fn is_still_changing(path: &Path, now: f64) -> bool {
    let Ok(modified) = fs::metadata(path).and_then(|m| m.modified()) else { return true };
    let mtime = match modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_secs_f64(),
        Err(e) => -e.duration().as_secs_f64(),
    };
    now - mtime < STABLE_AFTER_SECONDS
}

/// `_latest_destination_message_id(client, destination)`: the newest message's id, 0 in an empty channel.
pub async fn latest_destination_message_id<T: TelegramApi>(api: &T, peer: i64) -> Result<i64, TelegramError> {
    Ok(api.history(peer, 0, 1).await?.iter().map(|m| m.id).max().unwrap_or(0))
}

/// `delivered_filename(video)`: the name Telegram receives; anything not MP4 or M4V is sent as `.mp4`.
pub fn delivered_filename(video: &Path) -> String {
    let name = name_of(video);
    if matches!(suffix(&name).to_lowercase().as_str(), ".mp4" | ".m4v") {
        name
    } else {
        format!("{}.mp4", stem(&name))
    }
}

/// `_fix_library_extension(db, channel, message_id, delivered_name)`: a Library row whose name differs from the delivered one only
/// by its extension (a converted container) takes the delivered name; a name the user changed is left.
pub fn fix_library_extension(conn: &Connection, channel: &str, message_id: i64, delivered_name: &str) -> ax_db::rusqlite::Result<()> {
    let row: Option<(i64, Option<String>)> = conn
        .query_row("SELECT id,filename FROM media WHERE source_channel=? AND source_message_id=?", params![channel, message_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let Some((id, current)) = row else { return Ok(()) };
    let current = current.unwrap_or_default();
    if current != delivered_name && stem(&name_of(Path::new(&current))) == stem(&name_of(Path::new(delivered_name))) {
        conn.execute("UPDATE media SET filename=? WHERE id=?", params![delivered_name, id])?;
    }
    Ok(())
}

/// `int(value or 0)`, failing as Python's `int` fails.
fn int_or0(v: Option<&Value>) -> Result<i64, String> {
    match v {
        None => Ok(0),
        Some(v) if !py_truthy(v) => Ok(0),
        Some(v @ (Value::Array(_) | Value::Object(_))) => Err(format!("int() argument must be a string, a bytes-like object or a real number, not '{}'", py_type_name(v))),
        Some(v) => py_int(v).ok_or_else(|| format!("invalid literal for int() with base 10: {}", py_repr_str(&py_str(v)))),
    }
}

fn float_or0(v: Option<&Value>) -> Result<f64, String> {
    match v {
        None => Ok(0.0),
        Some(v) if !py_truthy(v) => Ok(0.0),
        Some(v @ (Value::Array(_) | Value::Object(_))) => Err(format!("float() argument must be a string or a real number, not '{}'", py_type_name(v))),
        Some(v) => py_float(v).ok_or_else(|| format!("could not convert string to float: {}", py_repr_str(&py_str(v)))),
    }
}

/// `'<type>' object has no attribute 'get'`
fn no_get(v: &Value) -> String {
    format!("'{}' object has no attribute 'get'", py_type_name(v))
}

/// What `for s in value` gives: a list's items, a dict's keys, a text's characters; `Err` (Python's `TypeError`) for anything else.
fn py_iter(v: &Value) -> Result<Vec<Value>, String> {
    match v {
        Value::Array(items) => Ok(items.clone()),
        Value::Object(m) => Ok(m.keys().map(|k| json!(k)).collect()),
        Value::String(t) => Ok(t.chars().map(|c| json!(c.to_string())).collect()),
        other => Err(format!("'{}' object is not iterable", py_type_name(other))),
    }
}

/// `value.get(key, default)` of a value that must be a dict.
fn get_or(v: &Value, key: &str, default: Value) -> Result<Value, String> {
    match v {
        Value::Object(m) => Ok(m.get(key).cloned().unwrap_or(default)),
        other => Err(no_get(other)),
    }
}

/// The probe `probe` reads from `ffprobe -show_streams -show_format -of json`: the first video stream's size and codec, the first
/// audio stream's codec, the container's duration, name and bit rate. `Err` is the text Python records as the reason (`ffprobe found
/// no video stream`, or the error of reading a value). Output that is not JSON reads as Python's decoder's first complaint only for
/// an empty or blank text (`Expecting value`); other malformed output gives the Rust decoder's text.
pub fn ffprobe_meta(stdout: &str) -> Result<Value, String> {
    let text = if stdout.is_empty() { "{}" } else { stdout };
    let data: Value = serde_json::from_str(text).map_err(|e| {
        if text.trim().is_empty() {
            format!(
                "Expecting value: line {} column {} (char {})",
                text.matches('\n').count() + 1,
                text.len() - text.rfind('\n').map_or(0, |k| k + 1) + 1,
                text.len()
            )
        } else {
            e.to_string()
        }
    })?;
    let streams = py_iter(&get_or(&data, "streams", json!([]))?)?;
    let first = |kind: &str| -> Result<Value, String> {
        for s in &streams {
            if get_or(s, "codec_type", Value::Null)?.as_str() == Some(kind) {
                return Ok(s.clone());
            }
        }
        Ok(json!({}))
    };
    let video = first("video")?;
    let audio = first("audio")?;
    if !py_truthy(&video) {
        return Err("ffprobe found no video stream".into());
    }
    let int_of = |v: Value| int_or0(Some(&v));
    let width = int_of(get_or(&video, "width", Value::Null)?)?;
    let height = int_of(get_or(&video, "height", Value::Null)?)?;
    let duration = float_or0(Some(&get_or(&get_or(&data, "format", json!({}))?, "duration", Value::Null)?))?;
    let codec = get_or(&video, "codec_name", json!(""))?;
    let audio_codec = get_or(&audio, "codec_name", json!(""))?;
    let format_name = get_or(&get_or(&data, "format", json!({}))?, "format_name", json!(""))?;
    let bitrate = int_of(get_or(&get_or(&data, "format", json!({}))?, "bit_rate", Value::Null)?)?;
    Ok(json!({
        "width": width, "height": height, "duration": duration, "codec": codec.clone(), "video_codec": codec,
        "audio_codec": audio_codec, "format_name": format_name, "bitrate": bitrate,
    }))
}

/// `f"Media probe failed for {path.name}: {detail}"`
pub fn probe_failure(path: &Path, detail: &str) -> String {
    format!("Media probe failed for {}: {}", name_of(path), if detail.is_empty() { "unknown probe error" } else { detail })
}

/// Python's `int(float(value)) % 360`, `None` where Python raises.
fn rotation_of(v: &Value) -> Option<i64> {
    let f = py_float(v)?;
    // `fmod` is exact, so this is Python's whole-number `%` even past `i64`.
    f.is_finite().then(|| f.trunc().rem_euclid(360.0) as i64)
}

/// The rotation `display_rotation` reads from `ffprobe`'s first stream: its side data's `rotation`, else its `rotate` tag; 0 when
/// neither is there, or where Python's reading raises (it catches everything and answers 0).
pub fn ffprobe_rotation(stdout: &str) -> i64 {
    let read = || -> Option<i64> {
        let text = if stdout.is_empty() { "{}" } else { stdout };
        let data: Value = serde_json::from_str(text).ok()?;
        let streams = data.as_object()?.get("streams").cloned().unwrap_or(Value::Null);
        let stream = if py_truthy(&streams) {
            match &streams {
                Value::Array(items) => items[0].clone(),
                Value::String(t) => json!(t.chars().next()?.to_string()),
                _ => return None,
            }
        } else {
            json!({})
        };
        let get = |v: &Value, key: &str| -> Option<Value> { v.as_object().map(|m| m.get(key).cloned().unwrap_or(Value::Null)) };
        let side = get(&stream, "side_data_list")?;
        let side = if py_truthy(&side) { py_iter(&side).ok()? } else { Vec::new() };
        for sd in side {
            let has = match &sd {
                Value::Object(m) => m.contains_key("rotation"),
                Value::String(t) => t.contains("rotation"),
                Value::Array(items) => items.iter().any(|x| x == "rotation"),
                _ => return None,
            };
            if has {
                return rotation_of(sd.as_object()?.get("rotation")?);
            }
        }
        let tags = get(&stream, "tags")?;
        let tags = if py_truthy(&tags) { tags } else { json!({}) };
        let rotate = tags.as_object()?.get("rotate").cloned().unwrap_or(Value::Null);
        if py_truthy(&rotate) {
            return rotation_of(&rotate);
        }
        Some(0)
    };
    read().unwrap_or(0)
}

/// `display_orientation(width, height, rotation)`: `HORIZONTAL` or `VERTICAL` as viewers see it (a quarter turn swaps the sides),
/// `UNKNOWN` without both sides.
pub fn display_orientation(width: &Value, height: &Value, rotation: i64) -> &'static str {
    let (Ok(mut w), Ok(mut h)) = (int_or0(Some(width)), int_or0(Some(height))) else { return "UNKNOWN" };
    if w <= 0 || h <= 0 {
        return "UNKNOWN";
    }
    if rotation.rem_euclid(180) == 90 {
        std::mem::swap(&mut w, &mut h);
    }
    if h > w {
        "VERTICAL"
    } else {
        "HORIZONTAL"
    }
}

/// `scale_even(width, height, target_height)`: the width that keeps the shape at the target height, both made even.
pub fn scale_even(width: i64, height: i64, target_height: i64) -> Result<(i64, i64), String> {
    if width == 0 || height == 0 {
        return Err("video has no usable width/height; cannot encode it".into());
    }
    let ratio = target_height as f64 / height as f64;
    let w = (width as f64 * ratio) as i64;
    let h = target_height;
    Ok((w + w.rem_euclid(2), h + h.rem_euclid(2)))
}

/// `prepare_video(src, ffmpeg, ffprobe)` after its probe: the `_upload.mp4` beside the source and FFmpeg's arguments; an H.264 MP4
/// is only given its index first, anything else is encoded to H.264 and AAC at most 1080 lines tall.
pub fn prepare_video_command(ffmpeg: &str, src: &Path, codec: &str, width: i64, height: i64) -> Result<(PathBuf, Vec<String>), String> {
    let name = name_of(src);
    let out = src.with_file_name(format!("{}_upload.mp4", stem(&name)));
    let s = |x: &str| x.to_string();
    let source = src.to_string_lossy().into_owned();
    let target = out.to_string_lossy().into_owned();
    let h264 = matches!(codec.to_lowercase().as_str(), "h264" | "avc");
    let mp4 = matches!(suffix(&name).to_lowercase().as_str(), ".mp4" | ".m4v");
    if h264 && mp4 {
        return Ok((out, vec![s(ffmpeg), s("-v"), s("error"), s("-y"), s("-i"), source, s("-c"), s("copy"), s("-movflags"), s("+faststart"), target]));
    }
    let (w, h) = scale_even(width, height, height.min(1080))?;
    Ok((
        out,
        vec![
            s(ffmpeg),
            s("-v"),
            s("error"),
            s("-y"),
            s("-i"),
            source,
            s("-c:v"),
            s("libx264"),
            s("-crf"),
            s("23"),
            s("-preset"),
            s("medium"),
            s("-vf"),
            format!("scale={w}:{h}"),
            s("-c:a"),
            s("aac"),
            s("-b:a"),
            s("128k"),
            s("-movflags"),
            s("+faststart"),
            target,
        ],
    ))
}

/// `mp4_index_is_first(path)`: an MP4, M4V or MOV whose `moov` box comes before its `mdat` (it already streams). Only the top-level
/// box headers are read, at most 64; anything that does not read as one is false.
pub fn mp4_index_is_first(path: &Path) -> bool {
    if !matches!(suffix(&name_of(path)).to_lowercase().as_str(), ".mp4" | ".m4v" | ".mov") {
        return false;
    }
    let Ok(mut fh) = fs::File::open(path) else { return false };
    let Ok(total) = fh.metadata().map(|m| m.len()) else { return false };
    let mut offset: u64 = 0;
    for _ in 0..64 {
        if fh.seek(SeekFrom::Start(offset)).is_err() {
            return false;
        }
        let mut header = Vec::with_capacity(16);
        if fh.by_ref().take(16).read_to_end(&mut header).is_err() || header.len() < 8 {
            return false;
        }
        let mut size = u64::from(u32::from_be_bytes(header[0..4].try_into().expect("four bytes")));
        match &header[4..8] {
            b"moov" => return true,
            b"mdat" => return false,
            _ => {}
        }
        if size == 1 && header.len() >= 16 {
            size = u64::from_be_bytes(header[8..16].try_into().expect("eight bytes"));
        }
        if size < 8 || offset.checked_add(size).is_none_or(|end| end > total) {
            return false;
        }
        offset += size;
    }
    false
}

/// `_norm_source_path(path)`: the resolved path with `/` and case folded, so a file is known whichever way it is written.
pub fn norm_source_path(path: &Path) -> String {
    let resolved = crate::local_videos::realpath(&absolute(path));
    ax_core::text::casefold(&resolved.to_string_lossy().replace('\\', "/"))
}

/// `_automation_owned_paths(db)`: the local files Content Automation owns (`automation_items.local_path`), none when the table cannot be read.
pub fn automation_owned_paths(conn: &Connection) -> HashSet<String> {
    let read = || -> ax_db::rusqlite::Result<HashSet<String>> {
        let mut stmt = conn.prepare("SELECT local_path FROM automation_items WHERE local_path IS NOT NULL AND TRIM(local_path) <> ''")?;
        let rows = stmt.query_map([], |r| r.get::<_, ax_db::rusqlite::types::Value>(0))?;
        let mut out = HashSet::new();
        for row in rows {
            let text = match row? {
                ax_db::rusqlite::types::Value::Text(t) => t,
                ax_db::rusqlite::types::Value::Integer(0) => continue,
                ax_db::rusqlite::types::Value::Integer(i) => i.to_string(),
                ax_db::rusqlite::types::Value::Real(0.0) => continue,
                ax_db::rusqlite::types::Value::Real(f) => py_str(&json!(f)),
                ax_db::rusqlite::types::Value::Blob(b) => format!("b{}", py_repr_str(&String::from_utf8_lossy(&b))),
                ax_db::rusqlite::types::Value::Null => continue,
            };
            if !text.is_empty() {
                out.insert(norm_source_path(Path::new(&text)));
            }
        }
        Ok(out)
    };
    read().unwrap_or_default()
}

/// `_sort_local_upload_candidates(videos, manifest)`: smallest file first (by the manifest's size), then by name and path, case folded.
pub fn sort_local_upload_candidates(videos: &[PathBuf], manifest: &Map<String, Value>) -> Result<Vec<PathBuf>, String> {
    let mut keyed = Vec::with_capacity(videos.len());
    for p in videos {
        let text = p.to_string_lossy().into_owned();
        let entry = manifest.get(&text).filter(|e| py_truthy(e)).cloned().unwrap_or(json!({}));
        let size = int_or0(Some(&get_or(&entry, "size", Value::Null)?))?;
        keyed.push(((size, ax_core::text::casefold(&name_of(p)), ax_core::text::casefold(&text)), p.clone()));
    }
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(keyed.into_iter().map(|(_, p)| p).collect())
}

/// `_local_message_id(oshash)`: the id the inventory gives a local video, from its content hash (never 0).
pub fn local_message_id(oshash: &str) -> i64 {
    let digest = Sha256::digest(format!("local_upload:{oshash}").as_bytes());
    let value = u64::from_be_bytes(digest[..8].try_into().expect("eight bytes")) & 0x7FFF_FFFF_FFFF_FFFF;
    if value == 0 {
        1
    } else {
        value as i64
    }
}

/// The log a source removal writes to: `(message, level)`.
pub type LogFn<'a> = dyn Fn(&str, &str) + Sync + 'a;

/// The class Python names an `OSError` by.
fn os_class(e: &std::io::Error) -> &'static str {
    match e.kind() {
        std::io::ErrorKind::PermissionDenied => "PermissionError",
        std::io::ErrorKind::NotFound => "FileNotFoundError",
        _ => "OSError",
    }
}

/// `str(OSError)` as Python prints it: `[Errno 13] Permission denied: 'path'` (`[WinError 32] …` on Windows), with `-> 'dst'` for a rename.
fn os_error(e: &std::io::Error, path: &Path, dst: Option<&Path>) -> String {
    let text = e.to_string();
    let reason = text.rsplit_once(" (os error ").map_or(text.as_str(), |(r, _)| r).trim_end();
    let quoted = |p: &Path| py_repr_str(&p.to_string_lossy());
    let target = match dst {
        Some(d) => format!("{} -> {}", quoted(path), quoted(d)),
        None => quoted(path),
    };
    match e.raw_os_error() {
        // CPython trims the trailing dots of the system's message (`FormatMessageW`'s "… specified.")
        Some(code) if cfg!(windows) => format!("[WinError {code}] {}: {target}", reason.trim_end_matches('.')),
        Some(code) => format!("[Errno {code}] {reason}: {target}"),
        None => text,
    }
}

/// `os.path.exists`-style: false when the path cannot be read.
fn exists(p: &Path) -> bool {
    p.try_exists().unwrap_or(false)
}

/// The PowerShell removal Python tries on Windows for a file the system holds (an antivirus scan, a closing player): at most 8 seconds.
#[cfg(windows)]
async fn powershell_delete(live: &Path) -> Result<(), String> {
    let run = tokio::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", "Remove-Item -LiteralPath $env:AX_DELETE_TARGET -Force -ErrorAction Stop"])
        .env("AX_DELETE_TARGET", live)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status();
    match tokio::time::timeout(std::time::Duration::from_secs(8), run).await {
        Err(_) => Err("Command 'powershell.exe' timed out after 8 seconds".into()),
        Ok(Err(e)) => Err(e.to_string()),
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(format!("Command 'powershell.exe' returned non-zero exit status {}.", status.code().unwrap_or(1))),
    }
}

/// `_delete_verified_source_file(path, log, attempts=, delay=)`: remove a source whose delivery is verified. The file is first
/// renamed to a hidden tombstone beside it (so a locked file is never taken for a removed one), then removed, up to `attempts` times
/// `delay` seconds apart (on Windows its read-only flag cleared first, and PowerShell tried on the 1st, 4th, 10th and last attempt);
/// a failure puts it back under its name. True only once neither name is there. A failure, or a success found only after the last
/// attempt, is logged with both names' state and the last error. `token` names the tombstone (Python's `uuid4().hex`).
pub async fn delete_verified_source_file<P: Pause>(path: &Path, log: Option<&LogFn<'_>>, attempts: i64, delay: f64, pause: &P, token: &(dyn Fn() -> String + Sync)) -> bool {
    let target = path.to_path_buf();
    let say = |m: &str, level: &str| {
        if let Some(log) = log {
            log(m, level);
        }
    };
    match target.try_exists() {
        Ok(false) => return true,
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return true,
        Err(e) => {
            say(&format!("Source cleanup could not inspect {}: {}: {}", target.display(), os_class(&e), os_error(&e, &target, None)), "WARN");
            return false;
        }
        Ok(true) if !target.is_file() => {
            say(&format!("Source cleanup refused because the target is not a file: {}", target.display()), "WARN");
            return false;
        }
        Ok(true) => {}
    }
    let gone = |p: Option<&PathBuf>| p.is_none_or(|p| !exists(p));
    let attempts = attempts.max(1);
    #[cfg(windows)]
    let powershell_attempts = [1, 4, 10, attempts];
    let mut tombstone: Option<PathBuf> = None;
    let mut last_error: Option<String> = None;
    for attempt in 1..=attempts {
        let mut live = match &tombstone {
            Some(t) if exists(t) => t.clone(),
            _ => target.clone(),
        };
        #[cfg(windows)]
        if let Ok(meta) = fs::metadata(&live) {
            let mut perms = meta.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            if let Err(e) = fs::set_permissions(&live, perms) {
                last_error = Some(os_error(&e, &live, None));
            }
        }
        if live == target && exists(&target) {
            let candidate = target.with_file_name(format!(".{}.telegram_delete_{}", name_of(&target), token()));
            match fs::rename(&target, &candidate) {
                Ok(()) => {
                    tombstone = Some(candidate.clone());
                    live = candidate;
                }
                Err(e) => last_error = Some(os_error(&e, &target, Some(&candidate))),
            }
        }
        match fs::remove_file(&live) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                last_error = Some(os_error(&e, &live, None));
                #[cfg(windows)]
                if powershell_attempts.contains(&attempt) && exists(&live) {
                    if let Err(ps) = powershell_delete(&live).await {
                        last_error = Some(ps);
                    }
                }
            }
        }
        if gone(Some(&target)) && gone(tombstone.as_ref()) {
            return true;
        }
        if attempt < attempts {
            pause.sleep(delay).await;
        }
    }
    if let Some(t) = &tombstone {
        if exists(t) && !exists(&target) {
            if let Err(e) = fs::rename(t, &target) {
                last_error = Some(os_error(&e, t, Some(&target)));
            }
        }
    }
    let success = gone(Some(&target)) && gone(tombstone.as_ref());
    let detail = last_error.unwrap_or_else(|| "file remained after deletion attempts".into());
    let py_bool = |b: bool| if b { "True" } else { "False" };
    say(
        &format!(
            "Upload Local Files: source deletion {} for {}; original_exists={}, temporary_exists={}, attempts={attempts}, last_error={detail}",
            if success { "completed" } else { "FAILED" },
            target.display(),
            py_bool(exists(&target)),
            py_bool(!gone(tombstone.as_ref())),
        ),
        if success { "INFO" } else { "WARN" },
    );
    success
}

/// A probe failure as Python raises it.
pub fn probe_error(path: &Path, detail: &str) -> TransferError {
    TransferError::new("RuntimeError", probe_failure(path, detail))
}

/// The class of Python's error for a conversion text `int_or0` or `float_or0` gives.
fn conversion_class(text: &str) -> &'static str {
    if text.starts_with("int() argument") || text.starts_with("float() argument") {
        "TypeError"
    } else {
        "ValueError"
    }
}

fn conversion(text: String) -> TransferError {
    TransferError::new(conversion_class(&text), text)
}

/// `str(meta.get(a) or meta.get(b) or "")`
fn first_text(meta: &Value, keys: &[&str]) -> String {
    keys.iter().filter_map(|k| meta.get(*k)).find(|v| py_truthy(v)).map(py_str).unwrap_or_default()
}

/// `media_utils.is_telegram_direct_streamable_meta(meta, filename=)`: an MP4, M4V or MOV (by the probe's container names or the file's
/// extension) of H.264 or HEVC video with AAC sound or none, with a width, height and duration; false wherever Python's check raises.
pub fn is_telegram_direct_streamable_meta(meta: &Value, filename: Option<&str>) -> bool {
    let check = || -> Option<bool> {
        let format = first_text(meta, &["format_name"]);
        let mut formats: HashSet<String> = format.split(',').map(|x| x.trim().to_lowercase()).filter(|x| !x.is_empty()).collect();
        if let Some(name) = filename.filter(|n| !n.is_empty()) {
            let ext = suffix(&name_of(Path::new(name))).to_lowercase();
            if matches!(ext.as_str(), ".mp4" | ".m4v" | ".mov") {
                formats.insert(ext[1..].to_string());
            }
        }
        if !["mp4", "m4v", "mov"].iter().any(|f| formats.contains(*f)) {
            return Some(false);
        }
        let video = first_text(meta, &["video_codec", "codec"]).to_lowercase();
        let audio = first_text(meta, &["audio_codec", "acodec"]).to_lowercase();
        if !matches!(video.as_str(), "h264" | "avc" | "avc1" | "hevc" | "h265") {
            return Some(false);
        }
        if !audio.is_empty() && !matches!(audio.as_str(), "aac" | "mp4a") {
            return Some(false);
        }
        Some(int_or0(meta.get("width")).ok()? > 0 && int_or0(meta.get("height")).ok()? > 0 && float_or0(meta.get("duration")).ok()? > 0.0)
    };
    check().unwrap_or(false)
}

/// `media_tools._encoder_args(encoder, height, fps)`: the H.264 encoder's arguments for a picture `height` lines tall (at most 1080)
/// at `fps`. `style` is `hw_style(encoder)`: what a hardware encoder was found to accept (`full`, or `plain` and others for fewer options).
pub fn encoder_args(encoder: &str, style: &str, height: i64, fps: f64) -> Vec<String> {
    let src_height = if height == 0 { 1080 } else { height };
    let h = src_height.min(1080);
    let kbps: i64 = if h >= 1000 {
        6000
    } else if h >= 700 {
        3500
    } else {
        2000
    };
    let fps = if fps == 0.0 || fps.is_nan() { 30.0 } else { fps };
    let gop = ((fps.max(10.0)) * 2.0).round_ties_even().to_string();
    let maxrate = format!("{}k", (kbps as f64 * 1.5) as i64);
    let bufsize = format!("{}k", kbps * 2);
    let s = |items: &[&str]| items.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let bitrate = format!("{kbps}k");
    let hardware = matches!(encoder, "h264_nvenc" | "h264_qsv" | "h264_amf");
    if style != "full" && hardware {
        let pix = if encoder == "h264_qsv" { "nv12" } else { "yuv420p" };
        let mut args = s(&["-c:v", encoder, "-pix_fmt", pix]);
        if style == "plain" {
            args.extend(s(&["-b:v", &bitrate]));
        }
        return args;
    }
    let rate = s(&["-b:v", &bitrate, "-maxrate", &maxrate, "-bufsize", &bufsize]);
    let with_rate = |mut head: Vec<String>| {
        head.extend(rate.clone());
        head
    };
    match encoder {
        "h264_nvenc" => with_rate(s(&["-c:v", "h264_nvenc", "-preset", "fast", "-pix_fmt", "yuv420p", "-g", &gop])),
        "h264_qsv" => with_rate(s(&["-c:v", "h264_qsv", "-preset", "faster", "-pix_fmt", "nv12", "-g", &gop])),
        "h264_amf" => with_rate(s(&["-c:v", "h264_amf", "-quality", "speed", "-pix_fmt", "yuv420p", "-g", &gop])),
        _ => {
            let preset = if src_height > 1440 {
                "ultrafast"
            } else if src_height >= 1000 {
                "superfast"
            } else {
                "veryfast"
            };
            s(&["-c:v", "libx264", "-preset", preset, "-tune", "zerolatency", "-crf", "22", "-pix_fmt", "yuv420p", "-g", &gop, "-maxrate", &maxrate, "-bufsize", &bufsize])
        }
    }
}

/// What `prepare_video_async` needs from the job and the machine.
pub trait PrepareHost: Sync {
    /// `probe(ffprobe, src)`, its failure as Python's error.
    fn probe(&self, src: &Path) -> impl std::future::Future<Output = Result<Value, TransferError>> + Send;
    /// `ctx.report(completed=, total=, current_item=, operation=, progress=, force=True)`
    fn report(&self, completed: i64, total: i64, current_item: &str, operation: &str, progress: Option<f64>);
    /// `media_tools.best_h264_encoder()`
    fn encoder(&self) -> impl std::future::Future<Output = String> + Send;
    /// `media_tools.hw_style(encoder)`
    fn encoder_style(&self, encoder: &str) -> String;
    /// FFmpeg's index-first copy (`subprocess.Popen(cmd).communicate(timeout=1800)`): its exit code and error output; `Err` when it
    /// could not run or ran past its time (`FFmpeg faststart remux timed out`).
    fn remux(&self, cmd: &[String]) -> impl std::future::Future<Output = Result<(i64, String), TransferError>> + Send;
    /// FFmpeg's encode (`asyncio.create_subprocess_exec`), each line it writes to its output given to `line` as it comes; its exit code
    /// and error output, or `Err` when it could not start.
    fn encode(&self, cmd: &[String], line: &(dyn Fn(&str) + Sync)) -> impl std::future::Future<Output = Result<(i64, String), TransferError>> + Send;
}

/// `(100.0 * done / max(total, 1))`
fn share(done: f64, total: i64) -> f64 {
    100.0 * done / total.max(1) as f64
}

/// The last `n` characters of a text (`text[-n:]`).
fn last_chars(text: &str, n: usize) -> String {
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(n)).collect()
}

/// `prepare_video_async(ctx, src, ffmpeg, ffprobe, item_index, total, work_dir)`: the file to send. A file Telegram streams as it is
/// (`is_telegram_direct_streamable_meta`) is sent as it is when its index already comes first, else copied with its index moved to the
/// front (`<stem>_faststart.mp4`, the size copied so far reported every 2 seconds); anything else is encoded to H.264 and AAC at most
/// 1080 lines tall (`<stem>_upload.mp4`, the percentage reported as FFmpeg's progress reports it). Both go to `work_dir` when given
/// (made if missing), else beside the source. `ffmpeg` is `None` when it is not installed.
pub async fn prepare_video<H: PrepareHost>(host: &H, src: &Path, ffmpeg: Option<&str>, item_index: i64, total: i64, work_dir: Option<&Path>) -> Result<PathBuf, TransferError> {
    let name = name_of(src);
    let meta = host.probe(src).await.map_err(|e| TransferError::new("RuntimeError", format!("Media preparation probe failed: {}", e.text)))?;
    let duration = float_or0(meta.get("duration")).map_err(conversion)?.max(0.0);
    let ffmpeg = ffmpeg.filter(|f| !f.is_empty());
    let target = |tail: &str| -> Result<PathBuf, TransferError> {
        let file = format!("{}{tail}", stem(&name));
        match work_dir {
            Some(dir) => {
                fs::create_dir_all(dir).map_err(|e| TransferError::new(os_class(&e), os_error(&e, dir, None)))?;
                Ok(dir.join(file))
            }
            None => Ok(src.with_file_name(file)),
        }
    };
    if is_telegram_direct_streamable_meta(&meta, Some(&name)) {
        let Some(ffmpeg) = ffmpeg else {
            return Err(TransferError::new("RuntimeError", "FFmpeg is required to place the MP4 index at the start before uploading"));
        };
        if mp4_index_is_first(src) {
            host.report(item_index, total, &name, &format!("Already ready to stream — {name}"), Some(share(item_index as f64, total)));
            return Ok(src.to_path_buf());
        }
        let out = target("_faststart.mp4")?;
        let s = |x: &str| x.to_string();
        let cmd = vec![
            s(ffmpeg),
            s("-hide_banner"),
            s("-loglevel"),
            s("error"),
            s("-y"),
            s("-i"),
            src.to_string_lossy().into_owned(),
            s("-map"),
            s("0:v"),
            s("-map"),
            s("0:a?"),
            s("-dn"),
            s("-sn"),
            s("-c"),
            s("copy"),
            s("-movflags"),
            s("+faststart"),
            out.to_string_lossy().into_owned(),
        ];
        let size = fs::metadata(src).map(|m| (m.len() as i64).max(1)).unwrap_or(1);
        let remux = async {
            let mut run = std::pin::pin!(host.remux(&cmd));
            let (code, stderr) = loop {
                match tokio::time::timeout(std::time::Duration::from_secs(2), &mut run).await {
                    Ok(done) => break done?,
                    Err(_) => {
                        let written = if exists(&out) { fs::metadata(&out).map(|m| m.len() as f64).unwrap_or(0.0) } else { 0.0 };
                        let pct = (100.0 * written / size as f64).min(99.0);
                        host.report(item_index, total, &name, &format!("Preparing {name} for Telegram (moving its index to the front) · {pct:.0}%"), Some(pct));
                    }
                }
            };
            if code != 0 {
                let text = if stderr.is_empty() { "FFmpeg faststart remux failed".to_string() } else { stderr };
                return Err(TransferError::new("RuntimeError", last_chars(&text, 1200)));
            }
            if !out.is_file() || fs::metadata(&out).map(|m| m.len()).unwrap_or(0) == 0 {
                return Err(TransferError::new("RuntimeError", "FFmpeg faststart remux produced no output"));
            }
            Ok(())
        };
        remux.await.map_err(|e| TransferError::new("RuntimeError", format!("Could not faststart-remux {name}: {}", e.text)))?;
        host.report(item_index, total, &name, &format!("Remuxed with +faststart (stream copy) — {name}"), Some(share(item_index as f64, total)));
        return Ok(out);
    }
    let Some(ffmpeg) = ffmpeg else {
        return Err(TransferError::new("RuntimeError", "FFmpeg is required only for sources that Telegram cannot stream directly"));
    };
    let out = target("_upload.mp4")?;
    let width = int_or0(meta.get("width")).map_err(conversion)?;
    let height = int_or0(meta.get("height")).map_err(conversion)?;
    let tall = match meta.get("height") {
        Some(v) if py_truthy(v) => int_or0(Some(v)).map_err(conversion)?,
        _ => 1080,
    };
    let (w, h) = scale_even(width, height, tall.min(1080)).map_err(|e| TransferError::new("RuntimeError", e))?;
    let encoder = host.encoder().await;
    let fps = match meta.get("fps") {
        Some(v) if py_truthy(v) => float_or0(Some(v)).map_err(conversion)?,
        _ => 30.0,
    };
    let s = |x: &str| x.to_string();
    let mut cmd = vec![s(ffmpeg), s("-v"), s("error"), s("-y"), s("-i"), src.to_string_lossy().into_owned()];
    cmd.extend(encoder_args(&encoder, &host.encoder_style(&encoder), h, fps));
    for x in ["-vf", &format!("scale={w}:{h}"), "-c:a", "aac", "-b:a", "128k", "-movflags", "+faststart", "-progress", "pipe:1", "-nostats"] {
        cmd.push(s(x));
    }
    cmd.push(out.to_string_lossy().into_owned());
    let stage = "Encoding";
    host.report(item_index, total, &name, &format!("{stage} {name} (0%)"), Some(share(item_index as f64, total)));
    let last = std::sync::Mutex::new(-1_i64);
    let line = |raw: &str| {
        if let Some((pct, overall)) = encode_progress(raw, duration, item_index, total) {
            let mut last = last.lock().expect("the last percentage");
            if pct != *last {
                *last = pct;
                host.report(item_index, total, &name, &format!("{stage} {name} ({pct}%)"), Some(overall));
            }
        }
    };
    let (code, stderr) = host.encode(&cmd, &line).await?;
    let stderr = stderr.trim().to_string();
    if code != 0 || !exists(&out) {
        return Err(TransferError::new("RuntimeError", if stderr.is_empty() { format!("FFmpeg failed with exit code {code}") } else { stderr }));
    }
    host.report(item_index, total, &name, &format!("{stage} complete"), Some(share((item_index + 1) as f64, total)));
    Ok(out)
}

/// One line of FFmpeg's `-progress` output: for `out_time_ms=` the whole percentage of `duration` encoded and the job's overall
/// percentage; `None` for any other line or one Python cannot read.
pub fn encode_progress(raw: &str, duration: f64, item_index: i64, total: i64) -> Option<(i64, f64)> {
    let text = raw.trim();
    let value = text.strip_prefix("out_time_ms=")?;
    let micros = py_int(&json!(value))?;
    let pct = if duration > 0.0 { micros as f64 / 1_000_000.0 / duration * 100.0 } else { 0.0 };
    let pct = pct.clamp(0.0, 100.0);
    Some((pct as i64, 100.0 * (item_index as f64 + pct / 100.0) / total.max(1) as f64))
}

/// What the readiness check needs beside the database.
pub trait ReadyHost: Sync {
    /// `thumbnail_cache.local_playback_snapshot_frames_path(video)`
    fn frames_dir(&self, video: &Path) -> PathBuf;
    /// `preview_prefetch.frame_quality_sync(frames)`
    fn frame_quality(&self, frames: &Path) -> Result<Value, TransferError>;
    /// `resource_registry.ensure_resource_tables(db)`
    fn ensure_resource_tables(&self) -> Result<(), TransferError>;
    /// `db.log(message, level)`
    fn log(&self, message: &str, level: &str);
}

fn cell(v: ax_db::rusqlite::types::ValueRef<'_>) -> Value {
    use ax_db::rusqlite::types::ValueRef;
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
        ValueRef::Blob(b) => json!(String::from_utf8_lossy(b)),
    }
}

fn db_error(e: ax_db::rusqlite::Error) -> TransferError {
    TransferError::new("OperationalError", e.to_string())
}

/// `str(value or "")`
fn text_of(v: Option<&Value>) -> String {
    v.filter(|v| py_truthy(v)).map(py_str).unwrap_or_default()
}

fn nonempty_file(p: &Path) -> bool {
    p.is_file() && fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false)
}

/// `_require_local_upload_assets_ready(db, media_id, video_path, log=, ensure=)`: the staged row of a local video (`id`,
/// `source_channel`, `filename`, `catalogue_state`, `snapshot_state`, `representative_path`), refused unless the file is there and
/// not empty, the row is a `local_upload` one with a name, its inventory is `COMPLETE`, its snapshots `READY`, its representative
/// still is a file, and its 36 frames are validated. What is missing is logged as a warning (with `log`) and named in the error.
pub fn require_local_upload_assets_ready<H: ReadyHost>(
    conn: &Connection,
    host: &H,
    media_id: i64,
    video: &Path,
    log: bool,
    ensure: bool,
) -> Result<Map<String, Value>, TransferError> {
    if !nonempty_file(video) {
        return Err(TransferError::new("RuntimeError", format!("Local Upload source is missing or empty: {}", name_of(video))));
    }
    if ensure {
        host.ensure_resource_tables()?;
    }
    let sql = "SELECT m.id,m.source_channel,m.filename,rs.catalogue_state,rs.snapshot_state,\
               (SELECT ar.path FROM asset_registry ar WHERE ar.media_id=m.id \
               AND ar.asset_type='PLAYBACK_REPRESENTATIVE' AND ar.state='READY' \
               ORDER BY ar.updated_at DESC LIMIT 1) representative_path \
               FROM media m LEFT JOIN resource_state rs ON rs.media_id=m.id WHERE m.id=? LIMIT 1";
    let keys = ["id", "source_channel", "filename", "catalogue_state", "snapshot_state", "representative_path"];
    let row = conn
        .query_row(sql, [media_id], |r| {
            let mut m = Map::new();
            for (i, k) in keys.iter().enumerate() {
                m.insert(k.to_string(), cell(r.get_ref(i)?));
            }
            Ok(m)
        })
        .optional()
        .map_err(db_error)?;
    let Some(details) = row else {
        return Err(TransferError::new("RuntimeError", format!("Local Upload staging record {media_id} is missing; refusing to send.")));
    };
    let mut missing: Vec<&str> = Vec::new();
    if text_of(details.get("source_channel")) != "local_upload" {
        missing.push("local upload source record");
    }
    if text_of(details.get("filename")).trim().is_empty() {
        missing.push("saved filename");
    }
    if text_of(details.get("catalogue_state")) != "COMPLETE" {
        missing.push("local inventory record");
    }
    if text_of(details.get("snapshot_state")) != "READY" {
        missing.push("36-frame snapshots");
    }
    let representative = details.get("representative_path").filter(|v| py_truthy(v)).map(|v| PathBuf::from(py_str(v)));
    if !representative.as_deref().is_some_and(nonempty_file) {
        missing.push("representative image");
    }
    let quality = host.frame_quality(&host.frames_dir(video))?;
    // Python's `or` reads the count only for a ready set, so only then can a count it cannot read fail the check
    let incomplete = !quality.get("ready").is_some_and(py_truthy)
        || int_or0(quality.get("frame_count")).map_err(conversion)? != crate::delivery_assets::FRAME_COUNT
        || quality.get("corrupt_frames").is_some_and(py_truthy);
    if incomplete {
        missing.push("36 validated snapshots");
    }
    if !missing.is_empty() {
        let reason = missing.join(", ");
        if log {
            host.log(&format!("Local Upload preparation is incomplete for media_id={media_id}: {reason}"), "WARN");
        }
        return Err(TransferError::new("RuntimeError", format!("Local Upload is waiting for {reason}; scene identification may finish later.")));
    }
    Ok(details)
}

/// `_already_prepared_local_media(db, media_items, counter)`: the videos an earlier run already staged and validated, by their resolved
/// path case folded, each with the record the preparation job would give (`media_id`, `channel_id`, `message_id`, `filename`, `path`,
/// `oshash`, `metadata`, `identity_preflight`). A video is reused only when its row (by the id from its content hash) still has the
/// file's size and every readiness check passes; anything that fails or does not read is left to the preparation job. `done` counts
/// the videos checked.
pub fn already_prepared_local_media<H: ReadyHost>(conn: &Connection, host: &H, items: &[Value], done: &std::sync::atomic::AtomicI64) -> Result<Map<String, Value>, TransferError> {
    host.ensure_resource_tables()?;
    let check = |item: &Value| -> Option<(String, Value)> {
        let oshash = text_of(item.get("oshash")).trim().to_string();
        if oshash.is_empty() {
            return None;
        }
        let path = PathBuf::from(crate::local_scan::pathlib_text(&py_str(item.get("path")?)));
        let message_id = local_message_id(&oshash);
        let row: Option<(i64, Value)> = conn
            .query_row("SELECT id,size FROM media WHERE source_channel='local_upload' AND source_message_id=?", [message_id], |r| {
                Ok((r.get(0)?, cell(r.get_ref(1)?)))
            })
            .optional()
            .ok()?;
        let (media_id, size) = row?;
        let signature = item.get("metadata_signature").filter(|v| py_truthy(v)).cloned().unwrap_or(json!({}));
        let wanted = match get_or(&signature, "size", Value::Null).ok()? {
            v if py_truthy(&v) => int_or0(Some(&v)).ok()?,
            _ => -1,
        };
        if int_or0(Some(&size)).ok()? != wanted {
            return None;
        }
        require_local_upload_assets_ready(conn, host, media_id, &path, false, false).ok()?;
        let metadata = match item.get("metadata") {
            Some(v) if !py_truthy(v) => json!({}),
            None => json!({}),
            Some(v @ Value::Object(_)) => v.clone(),
            Some(_) => return None,
        };
        let filename = match item.get("filename") {
            Some(v) if py_truthy(v) => py_str(v),
            _ => name_of(&path),
        };
        let key = ax_core::text::casefold(&crate::local_videos::realpath(&absolute(&path)).to_string_lossy());
        Some((
            key,
            json!({"media_id": media_id, "channel_id": "local_upload", "message_id": message_id, "filename": filename, "path": path.to_string_lossy(),
                   "oshash": oshash, "metadata": metadata, "identity_preflight": null}),
        ))
    };
    let mut ready = Map::new();
    for item in items {
        let found = check(item);
        done.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some((key, record)) = found {
            ready.insert(key, record);
        }
    }
    Ok(ready)
}

fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map(|d| d.join(path)).unwrap_or_else(|_| path.to_path_buf())
    }
}

/// `_filter_local_upload_candidates(db, videos)`: the videos Local Upload may send, and those Content Automation owns.
pub fn filter_local_upload_candidates(conn: &Connection, videos: &[PathBuf]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let owned = automation_owned_paths(conn);
    videos.iter().cloned().partition(|v| !owned.contains(&norm_source_path(v)))
}

/// What committing a verified local upload needs beside the database and Telegram: the job's saved state, the stores the ledger and
/// the registry are written through, and the job's log (`ReadyHost::log`) and activity.
pub trait CommitHost: ReadyHost {
    /// `ctx.load_state({})`
    fn load_state(&self) -> Value;
    /// `delivery_pipeline.prepare_local_delivery_assets(ctx.db, source, source_oshash=, video_meta=, ctx=ctx)`: the representative still.
    fn prepare_assets(&self, source: &Path, oshash: Option<&str>, meta: &Value) -> impl std::future::Future<Output = Result<PathBuf, TransferError>> + Send;
    /// `build_local_upload_caption(ctx.db, source, meta, oshash_value=, media_id=)`
    fn build_caption(&self, source: &Path, meta: &Value, oshash: Option<&str>, media_id: i64) -> impl std::future::Future<Output = Result<String, TransferError>> + Send;
    /// `thumbnail_cache._store_thumb_sync(ctx.db, channel, video_id, thumb_id, "image/jpeg", 0, 0, image, "playback-snapshot")`
    fn store_thumb(&self, channel: &str, video_id: i64, thumb_id: i64, image: &[u8]) -> Result<(), TransferError>;
    /// `split_files.store_split_group(ctx.db, **group)`
    fn store_split_group(&self, group: &Value) -> Result<(), TransferError>;
    /// `delivery_ledger.record_verified_delivery(ctx.db, **delivery)`: the ledger's record (with its `library_media_id`).
    fn record_verified_delivery(&self, delivery: &Value) -> Result<Value, TransferError>;
    /// `local_upload_bridge.carry_identity(ctx.db, source, media_id)`
    fn carry_identity(&self, source: &Path, media_id: i64) -> Result<(), TransferError>;
    /// `register_verified_playback_assets(ctx.db, client, destination, channel, video_id, **registration, destination_message=)`
    fn register_playback_assets(&self, registration: &Value, message: Option<&crate::Message>) -> impl std::future::Future<Output = Result<(), TransferError>> + Send;
    /// `telegram_registry.register_known_message(ctx.db, channel_id=, message_id=, record=, media_id=, thumbnail_message_id=)`
    fn register_known_message(&self, channel: &str, message_id: i64, record: &Value, media_id: Option<i64>, thumb_id: i64) -> Result<(), TransferError>;
    /// `telegram_registry.mark_prepared(ctx.db, channel_id=, message_id=, prepared=, oshash=, phash=)`
    fn mark_prepared(&self, channel: &str, message_id: i64, prepared: &Value, oshash: &str, phash: &str) -> Result<(), TransferError>;
    /// `INSERT OR IGNORE INTO channels(telegram_id,title,username,updated_at)` (now).
    fn remember_channel(&self, channel: &str, title: &str, username: &str) -> Result<(), TransferError>;
    /// `telegram_registry.advance_channel_high_water(ctx.db, channel, message_id, status=)`
    fn advance_high_water(&self, channel: &str, message_id: i64, status: &str) -> Result<(), TransferError>;
    /// `caption_sync.sync_verified_delivery_caption(ctx.db, ctx.telegram, media_id)`: `{status, ok, detail}`.
    fn sync_caption(&self, media_id: i64) -> impl std::future::Future<Output = Result<Value, TransferError>> + Send;
    /// `ctx.activity(message, operation=, current_item=, level=, event=, details=, progress=True)`
    fn activity(&self, message: &str, operation: &str, current_item: &str, level: &str, event: &str, details: Value);
    /// `split_files.finalize_split_group(ctx.db, group_id, status=)`
    fn finalize_split_group(&self, group_id: &str, status: &str) -> Result<(), TransferError>;
}

/// What `_commit_verified_local_delivery` is given: the verified post (its video and contact-sheet ids, the message when the caller
/// has it, the split checkpoint), the local source and what is known of it.
pub struct LocalCommit<'a> {
    pub destination: &'a crate::transfer_manager::Destination,
    pub destination_channel: &'a str,
    pub source_path: &'a Path,
    pub upload_path: Option<&'a Path>,
    pub prepared_media_id: i64,
    pub source_message_id: i64,
    pub source_oshash: &'a str,
    pub video_id: i64,
    pub thumb_id: i64,
    pub video_meta: &'a Value,
    pub caption: &'a str,
    pub manifest_entry: Option<&'a Value>,
    pub representative_path: Option<&'a Path>,
    pub destination_message: Option<&'a crate::Message>,
    pub split_delivery: Option<&'a Value>,
}

/// `dict(value or {})` of a value that must be a dict when it is truthy.
/// `dict(v or {})`: a dict as it is; a sequence of pairs (a list of two-item lists or two-letter texts, a text read letter by letter)
/// made one; anything else Python's error.
fn dict_or_empty(v: Option<&Value>) -> Result<Map<String, Value>, TransferError> {
    let pairs: Vec<Value> = match v {
        Some(Value::Object(m)) => return Ok(m.clone()),
        Some(v) if !py_truthy(v) => return Ok(Map::new()),
        None => return Ok(Map::new()),
        Some(Value::String(s)) => s.chars().map(|c| json!(c.to_string())).collect(),
        Some(Value::Array(items)) => items.clone(),
        Some(other) => return Err(TransferError::new("TypeError", format!("'{}' object is not iterable", py_type_name(other)))),
    };
    let mut out = Map::new();
    for (i, pair) in pairs.iter().enumerate() {
        let (key, value) = match pair {
            Value::Array(kv) if kv.len() == 2 => (kv[0].clone(), kv[1].clone()),
            Value::String(t) if t.chars().count() == 2 => {
                let mut c = t.chars();
                (json!(c.next().unwrap().to_string()), json!(c.next().unwrap().to_string()))
            }
            Value::Array(kv) => return Err(TransferError::new("ValueError", format!("dictionary update sequence element #{i} has length {}; 2 is required", kv.len()))),
            Value::String(t) => return Err(TransferError::new("ValueError", format!("dictionary update sequence element #{i} has length {}; 2 is required", t.chars().count()))),
            _ => return Err(TransferError::new("TypeError", format!("cannot convert dictionary update sequence element #{i} to a sequence"))),
        };
        match key {
            Value::String(k) => {
                out.insert(k, value);
            }
            other => return Err(TransferError::new("TypeError", format!("a {} key cannot be kept (the manifest is JSON)", py_type_name(&other)))),
        }
    }
    Ok(out)
}

fn mtime_ns(meta: &fs::Metadata) -> i128 {
    match meta.modified().map(|t| t.duration_since(std::time::UNIX_EPOCH)) {
        Ok(Ok(d)) => d.as_nanos() as i128,
        Ok(Err(e)) => -(e.duration().as_nanos() as i128),
        Err(_) => 0,
    }
}

/// `_commit_verified_local_delivery(ctx, ...)`: finish, idempotently, the Library, ledger, caption and registry for a local video whose
/// post Telegram verified. The source must still be there and unchanged since it was prepared (its manifest's size and modified time),
/// its staging row found (by id, else by content hash) and ready to send. The probe is completed from Telegram's message (read when the
/// caller has not got it), the representative still made when missing, the caption built when none is given; then the thumbnail
/// cache, the split group (`PREPARING`), the delivery ledger (whose failure fails the commit), the Library name's extension, the
/// identity carried to the copy, the playback assets (not for a split), the document registry, the caption sync (a failure reported
/// as an activity for a retry) and the split group `VERIFIED`. The carried identity, the playback assets and the registry log a
/// failure as a warning and go on. Returns `{"delivery": the ledger's record, "caption_sync": its answer}`.
pub async fn commit_verified_local_delivery<T: TelegramApi, H: CommitHost>(api: &T, conn: &Connection, host: &H, c: &LocalCommit<'_>) -> Result<Value, TransferError> {
    let source = c.source_path;
    let name = name_of(source);
    let runtime = |text: String| TransferError::new("RuntimeError", text);
    if !nonempty_file(source) {
        return Err(runtime(format!("Verified Telegram post is still pending registration, but its local source is missing: {name}")));
    }
    let mut manifest = dict_or_empty(c.manifest_entry)?;
    if manifest.is_empty() {
        let state = host.load_state();
        let files = state.get("file_manifest").filter(|v| py_truthy(v)).cloned().unwrap_or(json!({}));
        let entry = get_or(&files, &source.to_string_lossy(), Value::Null).map_err(|e| TransferError::new("AttributeError", e))?;
        manifest = dict_or_empty(Some(&entry))?;
    }
    let pick_int = |given: i64, key: &str| -> Result<i64, TransferError> {
        if given != 0 {
            return Ok(given);
        }
        int_or0(manifest.get(key)).map_err(conversion)
    };
    let mut media_id = pick_int(c.prepared_media_id, "media_id")?;
    let oshash = if c.source_oshash.is_empty() { text_of(manifest.get("oshash")) } else { c.source_oshash.to_string() }.trim().to_lowercase();
    let mut source_message_id = c.source_message_id;
    if media_id == 0 && !oshash.is_empty() {
        let row: Option<(Value, Value)> = conn
            .query_row(
                "SELECT id,source_message_id FROM media WHERE source_channel='local_upload' AND (lower(oshash)=? OR lower(identity_key)=?) ORDER BY id DESC LIMIT 1",
                [&oshash, &oshash],
                |r| Ok((cell(r.get_ref(0)?), cell(r.get_ref(1)?))),
            )
            .optional()
            .map_err(db_error)?;
        if let Some((id, smid)) = row {
            media_id = int_or0(Some(&id)).map_err(conversion)?;
            if source_message_id == 0 {
                source_message_id = int_or0(Some(&smid)).map_err(conversion)?;
            }
        }
    }
    if media_id == 0 {
        return Err(runtime(format!("Verified Telegram post for {name} has no local staging record to register.")));
    }
    if source_message_id == 0 {
        let row: Option<Value> = conn
            .query_row("SELECT source_message_id FROM media WHERE id=? LIMIT 1", [media_id], |r| Ok(cell(r.get_ref(0)?)))
            .optional()
            .map_err(db_error)?;
        source_message_id = match row {
            Some(v) => int_or0(Some(&v)).map_err(conversion)?,
            None => 0,
        };
    }
    require_local_upload_assets_ready(conn, host, media_id, source, true, true)?;
    if let Some(Value::Object(signature)) = manifest.get("metadata_signature") {
        if !signature.is_empty() {
            let stat = fs::metadata(source).map_err(|e| runtime(format!("Could not verify the prepared local source {name}: {}", os_error(&e, source, None))))?;
            let size = int_or0(signature.get("size")).map_err(conversion)?;
            if size != stat.len() as i64 || i128::from(int_or0(signature.get("mtime_ns")).map_err(conversion)?) != mtime_ns(&stat) {
                return Err(runtime(format!("Local source changed after delivery was prepared: {name}")));
            }
        }
    }
    let given_meta = if py_truthy(c.video_meta) { Some(c.video_meta) } else { manifest.get("probe") };
    let mut meta = dict_or_empty(given_meta)?;
    let split = dict_or_empty(c.split_delivery)?;
    let is_split = split.get("parts").is_some_and(py_truthy);
    let delivered_path = match c.upload_path {
        Some(p) if p.is_file() => p.to_path_buf(),
        _ => source.to_path_buf(),
    };
    // Python compares the given message's id (0 without one) with the video's, so a video id of 0 and no message reads nothing
    let message = match c.destination_message {
        Some(m) if m.id == c.video_id => Some(m.clone()),
        None if c.video_id == 0 => None,
        _ => api.messages(c.destination.peer, &[c.video_id]).await.ok().and_then(|found| found.into_iter().next().flatten()),
    };
    let document = message.as_ref().and_then(|m| m.document.as_ref());
    let remote = document.map(|d| d.video.clone().unwrap_or(crate::Video { w: 0, h: 0, duration: 0.0 }));
    if !meta.get("duration").is_some_and(py_truthy) {
        let d = remote.as_ref().map_or(0.0, |v| v.duration);
        meta.insert("duration".into(), if d == 0.0 { json!(0) } else { json!(d) });
    }
    if !meta.get("width").is_some_and(py_truthy) {
        meta.insert("width".into(), json!(remote.as_ref().map_or(0, |v| v.w)));
    }
    if !meta.get("height").is_some_and(py_truthy) {
        meta.insert("height".into(), json!(remote.as_ref().map_or(0, |v| v.h)));
    }
    meta.entry("audio_codec").or_insert(json!(""));
    let meta = Value::Object(meta);
    let oshash_arg = (!oshash.is_empty()).then_some(oshash.as_str());
    let representative = match c.representative_path {
        Some(p) if nonempty_file(p) => p.to_path_buf(),
        _ => host.prepare_assets(source, oshash_arg, &meta).await?,
    };
    let mut caption = if c.caption.is_empty() { text_of(manifest.get("caption")) } else { c.caption.to_string() }.trim().to_string();
    if caption.is_empty() {
        caption = host.build_caption(source, &meta, oshash_arg, media_id).await?;
    }
    let channel = c.destination_channel;
    let image = fs::read(&representative).map_err(|e| TransferError::new(os_class(&e), os_error(&e, &representative, None)))?;
    host.store_thumb(channel, c.video_id, c.thumb_id, &image)?;
    let delivered_size = if is_split {
        int_or0(split.get("total_size")).map_err(conversion)?
    } else {
        match document.map(|d| d.size).filter(|s| *s != 0) {
            Some(s) => s,
            None => fs::metadata(&delivered_path).map_err(|e| TransferError::new(os_class(&e), os_error(&e, &delivered_path, None)))?.len() as i64,
        }
    };
    let logical = match split.get("logical_filename") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => name.clone(),
    };
    let parts = match split.get("parts") {
        Some(Value::Array(p)) => p.clone(),
        _ => Vec::new(),
    };
    if is_split {
        let mut metadata = meta.as_object().cloned().unwrap_or_default();
        metadata.insert(
            "mime_type".into(),
            json!(match split.get("mime_type") {
                Some(v) if py_truthy(v) => py_str(v),
                _ => "application/octet-stream".into(),
            }),
        );
        metadata.insert("caption".into(), json!(caption));
        host.store_split_group(&json!({
            "group_id": text_of(split.get("group_id")), "destination_channel": channel, "logical_filename": logical,
            "primary_message_id": c.video_id, "thumbnail_message_id": c.thumb_id, "total_size": delivered_size, "parts": parts,
            "metadata": metadata, "identity_key": oshash, "status": "PREPARING",
        }))?;
    }
    let ledger_message_id = pick_int(source_message_id, "media_message_id")?;
    let delivered_name = delivered_filename(source);
    let codec = first_text(&meta, &["video_codec", "codec"]);
    let record = host.record_verified_delivery(&json!({
        "destination_channel": channel, "destination_video_message_id": c.video_id, "destination_thumbnail_message_id": c.thumb_id,
        "source_channel": "local_upload", "source_message_id": ledger_message_id, "source_media_id": media_id, "identity_key": oshash,
        "filename": delivered_name, "file_path": delivered_path.to_string_lossy(), "file_size": delivered_size,
        "duration": float_or0(meta.get("duration")).map_err(conversion)?, "width": int_or0(meta.get("width")).map_err(conversion)?,
        "height": int_or0(meta.get("height")).map_err(conversion)?, "fps": float_or0(meta.get("fps")).map_err(conversion)?,
        "bitrate": int_or0(meta.get("bitrate")).map_err(conversion)?, "codec": codec, "audio_codec": first_text(&meta, &["audio_codec"]),
        "caption": caption, "action": "UPLOAD_LOCAL",
    }))?;
    if !is_split {
        fix_library_extension(conn, channel, c.video_id, &delivered_name).map_err(db_error)?;
    }
    let library_media_id = || int_or0(record.get("library_media_id")).map_err(conversion);
    let carried = library_media_id().and_then(|id| host.carry_identity(source, id));
    if let Err(e) = carried {
        host.log(&format!("Could not carry the identification of {name} onto its Telegram copy: {}", e.named()), "WARN");
    }
    if !is_split {
        let registration = json!({
            "destination_channel": channel, "video_id": c.video_id, "source_channel": "local_upload", "source_message_id": ledger_message_id,
            "file_path": delivered_path.to_string_lossy(), "original_oshash": oshash, "video_meta": meta,
        });
        if let Err(e) = host.register_playback_assets(&registration, message.as_ref()).await {
            host.log(&format!("Verified local upload playback-cache registration incomplete for {name}: {}", e.named()), "WARN");
        }
    }
    let registry = || -> Result<(), TransferError> {
        let mut entry = match message.as_ref().and_then(crate::transfer_manager::make_record) {
            Some(found) => found,
            None => json!({
                "id": c.video_id, "name": delivered_name, "size": delivered_size, "duration": float_or0(meta.get("duration")).map_err(conversion)?,
                "width": int_or0(meta.get("width")).map_err(conversion)?, "height": int_or0(meta.get("height")).map_err(conversion)?,
                "mime": "video/mp4", "caption": caption,
            }),
        };
        let phash = first_text(&meta, &["video_phash", "phash"]);
        entry["oshash"] = json!(oshash);
        entry["phash"] = json!(phash);
        let id = library_media_id()?;
        let media = (id != 0).then_some(id);
        host.register_known_message(channel, c.video_id, &entry, media, c.thumb_id)?;
        let assets: &[&str] = if is_split {
            &["36_snapshots", "sprite", "contact_sheet", "probe_details", "split_file_group"]
        } else {
            &["36_snapshots", "sprite", "contact_sheet", "mp4_index", "keyframe_index", "probe_details"]
        };
        let mut prepared = json!({
            "source": "verified_local_upload", "media_id": media, "probe": meta, "uploaded_file": name,
            "prepared_assets": assets, "contact_sheet_message_id": c.thumb_id,
        });
        if is_split {
            prepared["split_group_id"] = json!(text_of(split.get("group_id")));
            prepared["logical_filename"] = json!(logical);
            prepared["split_part_count"] = json!(parts.len());
        }
        host.mark_prepared(channel, c.video_id, &prepared, &oshash, &phash)?;
        let d = c.destination;
        let title = d
            .title
            .clone()
            .filter(|t| !t.is_empty())
            .or_else(|| d.username.clone().filter(|u| !u.is_empty()))
            .unwrap_or_else(|| format!("Channel {channel}"));
        host.remember_channel(channel, &title, d.username.as_deref().unwrap_or(""))?;
        host.advance_high_water(channel, c.video_id, "DELIVERY_REGISTERED")
    };
    if let Err(e) = registry() {
        host.log(&format!("Verified local upload for {name} succeeded, but document registry reconciliation needs retry: {}", e.named()), "WARN");
    }
    let mut caption_sync = json!({"status": "not_started", "ok": false});
    let id = library_media_id()?;
    if id != 0 {
        caption_sync = host.sync_caption(id).await?;
        if !caption_sync.get("ok").is_some_and(py_truthy) {
            let detail = match caption_sync.get("detail") {
                Some(Value::String(s)) => s.chars().take(500).collect::<String>(),
                None => String::new(),
                Some(other) => return Err(TransferError::new("TypeError", format!("'{}' object is not subscriptable", py_type_name(other)))),
            };
            host.activity(
                &format!("Telegram caption needs retry for {name}"),
                "Local Upload · caption sync needs retry",
                &name,
                "WARN",
                "local_upload.caption_sync_failed",
                json!({"media_id": id, "status": caption_sync.get("status"), "detail": detail}),
            );
        }
    }
    if is_split {
        host.finalize_split_group(&text_of(split.get("group_id")), "VERIFIED")?;
    }
    Ok(json!({"delivery": record, "caption_sync": caption_sync}))
}

/// `LOCAL_PREFLIGHT_PARALLEL`: the videos the catalogue checks at once in Python (here one after another, in the same groups).
pub const LOCAL_PREFLIGHT_PARALLEL: usize = 8;

/// What the catalogue step needs beside the database and the readiness checks: the job, its state and reports, the preparation job
/// it hands the videos to, and the caption.
pub trait CatalogueHost: ReadyHost {
    /// `ctx.job_id`
    fn job_id(&self) -> String;
    /// `ctx.job`
    fn job(&self) -> Value;
    /// `ctx.report(completed=, total=, current_item=, operation=, progress=, force=)`
    fn report(&self, completed: i64, total: i64, current_item: &str, operation: &str, progress: Option<f64>, force: bool);
    /// `ctx.activity(message, operation=, current_item=, event=, details=, progress=True, force=True)`
    fn activity(&self, message: &str, operation: &str, current_item: &str, event: &str, details: Value);
    /// `ctx.db.log(message, level, event=, job_id=ctx.job_id, details=)` from the job itself (an empty event and null details: none given)
    fn log_event(&self, message: &str, level: &str, event: &str, details: Value);
    /// `ctx.save_state(state)`
    fn save_state(&self, state: &Value);
    /// `fingerprint.oshash_file(path)`
    fn oshash_file(&self, path: &Path) -> Result<String, TransferError>;
    /// `ctx.db.get_job(job_id)`
    fn get_job(&self, job_id: &str) -> Option<Value>;
    /// `ctx.db.create_job(job_type, source, channel, False, detail=, priority=, max_retries=)`: the new job's id.
    fn create_job(&self, job_type: &str, source: &str, channel: &str, detail: &str, priority: i64, max_retries: i64) -> Result<String, TransferError>;
    /// `automation._wait_for_orchestrated_child(ctx, child_id, label="Inventory & snapshots", parent_label="Local Upload",
    /// event_namespace="local_upload", parent_job_type="UPLOAD_LOCAL", allow_completed_with_errors=True)`: the finished child's row.
    fn wait_for_child(&self, child_id: &str) -> impl std::future::Future<Output = Result<Value, TransferError>> + Send;
    /// `build_local_upload_caption(ctx.db, video, meta, oshash_value=, media_id=)`
    fn build_caption(&self, video: &Path, meta: &Value, oshash: &str, media_id: i64) -> impl std::future::Future<Output = Result<String, TransferError>> + Send;
}

/// `str(path.resolve(strict=False))`
fn resolved(path: &Path) -> String {
    crate::local_videos::realpath(&absolute(path)).to_string_lossy().into_owned()
}

/// `f"{n:,}"`
fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// `{resolved path case folded: video}` of the prepared videos that are dicts with a path.
fn prepared_by_path(videos: &[Value]) -> Vec<(String, Value)> {
    let mut out: Vec<(String, Value)> = Vec::new();
    for v in videos {
        if let Some(path) = v.as_object().and_then(|m| m.get("path")).filter(|p| py_truthy(p)) {
            let key = ax_core::text::casefold(&resolved(Path::new(&py_str(path))));
            match out.iter_mut().find(|(k, _)| *k == key) {
                Some(slot) => slot.1 = v.clone(),
                None => out.push((key, v.clone())),
            }
        }
    }
    out
}

/// `_prepare_local_upload_catalogue(ctx, videos, manifest, state, failed)`: every video's inventory record and 36 validated snapshots
/// in place before the upload starts. Each video's size, modified time and content hash are noted in its manifest entry (the hash
/// read when the manifest has none); the videos an earlier run already prepared are reused, the others handed to one preparation job
/// (`METADATA_CHANNEL_PIPELINE`, inventory and snapshots; the job of an earlier run with the same videos is resumed unless it failed),
/// whose finish is awaited. Then each video is checked in groups of `parallel`: a ready one gets its staging id, message id and
/// caption and is marked `upload_ready`; one that is not gets the reason, is noted in `failed` and logged, and the upload goes on
/// without it. The state is saved with the manifest, the failures and the staging ids; the outcome is reported as an activity.
pub async fn prepare_local_upload_catalogue<H: CatalogueHost>(
    conn: &Connection,
    host: &H,
    videos: &[PathBuf],
    manifest: &mut Map<String, Value>,
    state: &mut Map<String, Value>,
    failed: &mut Map<String, Value>,
    parallel: usize,
) -> Result<(), TransferError> {
    if videos.is_empty() {
        return Ok(());
    }
    let mut items: Vec<Value> = Vec::new();
    let mut parts: Vec<Value> = Vec::new();
    for video in videos {
        let key = video.to_string_lossy().into_owned();
        let mut entry = dict_or_empty(manifest.get(&key))?;
        let stat = fs::metadata(video).map_err(|e| TransferError::new("RuntimeError", format!("Cannot prepare local upload source {key}: {}", os_error(&e, video, None))))?;
        let signature = json!({"path": resolved(video), "size": stat.len(), "mtime_ns": mtime_ns(&stat) as i64});
        let mut oshash = text_of(entry.get("oshash")).trim().to_string();
        if oshash.is_empty() {
            oshash = host.oshash_file(video)?;
        }
        entry.insert("oshash".into(), json!(oshash));
        entry.insert("metadata_signature".into(), signature.clone());
        let probe = dict_or_empty(entry.get("probe"))?;
        manifest.insert(key.clone(), Value::Object(entry));
        items.push(json!({"path": key, "filename": name_of(video), "oshash": oshash, "metadata": probe, "metadata_signature": signature}));
        parts.push(json!([ax_core::text::casefold(&resolved(video)), ax_core::text::casefold(&oshash), signature["size"], signature["mtime_ns"]]));
    }
    let count = videos.len() as i64;
    host.report(0, count, "", &format!("Checking which of {} video(s) are already prepared", thousands(videos.len())), None, true);
    let done = std::sync::atomic::AtomicI64::new(0);
    let stop = std::sync::atomic::AtomicBool::new(false);
    // Python checks in worker threads and reports how far it is every 2 seconds (a silent 10 minutes made the watchdog stop the job);
    // here the checks run on this thread and a reporter beside them does the same.
    let reused = std::thread::scope(|s| {
        s.spawn(|| {
            let total = items.len().max(1) as i64;
            let mut waited = 0;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(50));
                waited += 50;
                if waited >= 2000 && !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    waited = 0;
                    let n = done.load(std::sync::atomic::Ordering::Relaxed);
                    host.report(
                        n,
                        total,
                        "",
                        &format!("Checking saved snapshots · {}/{}", thousands(n as usize), thousands(total as usize)),
                        Some(100.0 * n as f64 / total as f64),
                        true,
                    );
                }
            }
        });
        let found = already_prepared_local_media(conn, host, &items, &done);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        found
    })?;
    let keep: Vec<usize> = (0..items.len())
        .filter(|&i| !reused.contains_key(&ax_core::text::casefold(&resolved(Path::new(items[i]["path"].as_str().unwrap_or_default())))))
        .collect();
    let items: Vec<Value> = keep.iter().map(|&i| items[i].clone()).collect();
    let parts: Vec<Value> = keep.iter().map(|&i| parts[i].clone()).collect();
    if !reused.is_empty() {
        host.log_event(
            &format!(
                "Upload Local Files: {} of {} video(s) already have their inventory and 36 snapshots; {} still need preparing.",
                thousands(reused.len()),
                thousands(videos.len()),
                thousands(items.len())
            ),
            "INFO",
            "",
            Value::Null,
        );
    }
    let signature = format!("{:x}", Sha256::digest(serde_json::to_string(&parts).expect("the signature's parts").as_bytes()));
    let state_value = |s: &Map<String, Value>, k: &str| text_of(s.get(k));
    let mut child_id = state_value(state, "metadata_assets_job_id").trim().to_string();
    let child = if items.is_empty() || child_id.is_empty() || state_value(state, "metadata_assets_signature") != signature { None } else { host.get_job(&child_id) };
    let child_status = child.as_ref().map(|c| text_of(c.get("status")).to_uppercase()).unwrap_or_default();
    let child_gone = child.as_ref().is_none_or(|c| !py_truthy(c));
    if !items.is_empty() && (child_gone || matches!(child_status.as_str(), "FAILED" | "CANCELLED" | "INTERRUPTED" | "COMPLETED_WITH_ERRORS")) {
        let job = host.job();
        let job_id = host.job_id();
        let detail = json!({
            "workflow": "local_media", "source_namespace": "local_upload", "parent_job_id": job_id, "parent_automation_item": format!("local-upload:{job_id}"),
            "media_items": items, "force_metadata": false, "force_entity": false, "stages": ["inventory", "snapshots"],
        });
        let channel = ["destination_channel", "channel_id"].iter().filter_map(|k| job.get(*k)).find(|v| py_truthy(v)).map(py_str).unwrap_or_default();
        child_id = host.create_job("METADATA_CHANNEL_PIPELINE", "local_upload", &channel, &serde_json::to_string(&detail).expect("the detail"), 35, 2)?;
        state.insert("metadata_assets_job_id".into(), json!(child_id));
        state.insert("metadata_assets_signature".into(), json!(signature));
        host.save_state(&Value::Object(state.clone()));
    }
    let mut prepared: Vec<Value> = reused.values().cloned().collect();
    if !items.is_empty() {
        host.activity(
            &format!("Local inventory and snapshots queued for {} upload(s)", items.len()),
            "Local Upload · inventory and snapshots before transfer",
            "",
            "local_upload.metadata_assets_started",
            json!({"child_job_id": child_id, "video_count": items.len(), "source_namespace": "local_upload"}),
        );
        let row = host.wait_for_child(&child_id).await?;
        let detail: Value = match row.get("detail") {
            Some(Value::String(s)) if !s.is_empty() => serde_json::from_str(s).unwrap_or(json!({})),
            Some(v) if py_truthy(v) => json!({}),
            _ => json!({}),
        };
        let queue = match get_or(&detail, "channel_queue", Value::Null).map_err(|e| TransferError::new("AttributeError", e))? {
            Value::Array(q) => q,
            _ => Vec::new(),
        };
        if let Some(Value::Object(first)) = queue.first() {
            if let Some(Value::Array(found)) = first.get("videos") {
                prepared.extend(found.iter().cloned());
            }
        }
    }
    let by_path = prepared_by_path(&prepared);
    let total = videos.len();
    for (start, chunk) in videos.chunks(parallel.max(1)).enumerate().map(|(i, c)| (i * parallel.max(1), c)) {
        host.report(start as i64, count, &name_of(&chunk[0]), &format!("Local Upload · checking snapshots {}/{total}", start + 1), None, false);
        for video in chunk {
            let key = video.to_string_lossy().into_owned();
            let mut entry = dict_or_empty(manifest.get(&key))?;
            let wanted = ax_core::text::casefold(&resolved(video));
            let found = by_path.iter().find(|(k, _)| *k == wanted).map(|(_, v)| v.clone());
            let media_id = match found.as_ref().and_then(|p| p.get("media_id")).filter(|v| py_truthy(v)) {
                Some(v) => int_or0(Some(v)).map_err(conversion)?,
                None => int_or0(entry.get("media_id")).map_err(conversion)?,
            };
            let checked = async {
                if media_id == 0 {
                    return Err(TransferError::new("RuntimeError", "Local inventory did not create a staging record"));
                }
                require_local_upload_assets_ready(conn, host, media_id, video, true, true)?;
                let probe = Value::Object(dict_or_empty(entry.get("probe"))?);
                host.build_caption(video, &probe, &text_of(entry.get("oshash")), media_id).await
            }
            .await;
            match checked {
                Err(e) => {
                    let reason = if e.text.is_empty() { format!("Local preflight failed: {}", e.class) } else { format!("Local preflight failed: {}", e.named()) };
                    let cut = |n: usize| reason.chars().take(n).collect::<String>();
                    entry.insert("media_id".into(), json!(media_id));
                    entry.insert("media_channel".into(), json!("local_upload"));
                    entry.insert("upload_ready".into(), json!(false));
                    entry.insert("preparation_error".into(), json!(cut(1000)));
                    manifest.insert(key.clone(), Value::Object(entry));
                    failed.insert(key, json!(reason));
                    host.log_event(
                        &format!("Upload Local Files: {} was not sent because local preparation failed; keeping the source and continuing: {}", name_of(video), cut(600)),
                        "WARN",
                        "telegram_upload.preflight_skipped",
                        json!({"filename": name_of(video), "media_id": media_id, "error": cut(1000)}),
                    );
                }
                Ok(caption) => {
                    let message_id = int_or0(found.as_ref().and_then(|p| p.get("message_id"))).map_err(conversion)?;
                    entry.insert("media_id".into(), json!(media_id));
                    entry.insert("media_channel".into(), json!("local_upload"));
                    entry.insert("media_message_id".into(), json!(message_id));
                    entry.insert("identification_status".into(), json!("PENDING"));
                    entry.insert("caption".into(), json!(caption));
                    entry.insert("upload_ready".into(), json!(true));
                    manifest.insert(key, Value::Object(entry));
                }
            }
        }
    }
    state.insert("file_manifest".into(), Value::Object(manifest.clone()));
    state.insert("failed".into(), Value::Object(failed.clone()));
    let mut ids = Map::new();
    for (k, v) in &by_path {
        ids.insert(k.clone(), json!(int_or0(v.get("media_id")).map_err(conversion)?));
    }
    state.insert("metadata_assets_media_ids".into(), Value::Object(ids));
    host.save_state(&Value::Object(state.clone()));
    let ready = videos.iter().filter(|v| manifest.get(&*v.to_string_lossy()).and_then(|e| e.get("upload_ready")).is_some_and(py_truthy)).count();
    let failures = total - ready;
    host.activity(
        &format!("Local inventory and snapshots ready for {ready} of {total} upload(s)"),
        if failures > 0 { "Local Upload · technical preparation completed with skipped files" } else { "Local Upload · technical preparation ready" },
        "",
        if failures > 0 { "local_upload.metadata_assets_completed_with_errors" } else { "local_upload.metadata_assets_completed" },
        json!({"child_job_id": child_id, "video_count": total, "snapshots_ready": ready, "preparation_failures": failures, "scene_identification_deferred": true}),
    );
    Ok(())
}

/// `LOCAL_PREFETCH_PARALLEL`: the files read at once while their details are prefetched (a few KB of each: the disk is the limit).
pub const LOCAL_PREFETCH_PARALLEL: usize = 6;
/// `PREFETCH_SAVE_EVERY_SECONDS`: the manifest is saved at most this often while it is read.
pub const PREFETCH_SAVE_EVERY_SECONDS: f64 = 3.0;

/// What reading the files' details needs from the job: its reports and state, a monotonic clock, and the probes.
pub trait PrefetchHost: Sync {
    /// `ctx.report(completed=, total=, current_item=, operation=)`
    fn report(&self, completed: i64, total: i64, current_item: &str, operation: &str);
    /// `ctx.save_state(state)`
    fn save_state(&self, state: &Value);
    /// `time.monotonic()`
    fn now(&self) -> f64;
    /// `probe(ffprobe, path)`: the media's details.
    fn probe(&self, ffprobe: Option<&str>, path: &Path) -> Result<Value, TransferError>;
    /// `fingerprint.oshash_file(path)`
    fn oshash_file(&self, path: &Path) -> Result<String, TransferError>;
    /// `display_rotation(path)`
    fn display_rotation(&self, path: &Path) -> Result<i64, TransferError>;
}

/// `media_utils.human_size`: 1024-based, one decimal (bytes too: `5.0 B`).
pub fn media_human_size(size: i64) -> String {
    let mut value = size as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if value.abs() < 1024.0 {
            return format!("{value:.1} {unit}");
        }
        value /= 1024.0;
    }
    format!("{value:.1} TB")
}

/// `os.stat(...).st_mtime`: seconds as Python makes them (`sec + nsec * 1e-9`).
fn st_mtime(meta: &fs::Metadata) -> f64 {
    match meta.modified().map(|t| t.duration_since(std::time::UNIX_EPOCH)) {
        Ok(Ok(d)) => d.as_secs() as f64 + f64::from(d.subsec_nanos()) * 1e-9,
        Ok(Err(e)) => {
            let d = e.duration();
            let (secs, nanos) = if d.subsec_nanos() == 0 { (-(d.as_secs() as f64), 0.0) } else { (-(d.as_secs() as f64) - 1.0, f64::from(1_000_000_000 - d.subsec_nanos())) };
            secs + nanos * 1e-9
        }
        Err(_) => 0.0,
    }
}

/// `matches_resolution_filter(meta.get("width"), meta.get("height"), selection)`: `ANY` keeps all; a tier needs dimensions that read.
fn meta_matches_resolution(meta: &Value, selection: &str) -> bool {
    if selection == "ANY" {
        return true;
    }
    let dim = |k: &str| int_or0(meta.get(k)).ok();
    match (dim("width"), dim("height")) {
        (Some(w), Some(h)) => ax_core::resolution_filter::resolution_tier_for_dimensions(w, h) == Some(selection),
        _ => false,
    }
}

/// What reading one file's details found, in the order Python's `try` sets it: the probe, the content hash (read, failed with its
/// text, or skipped by the resolution filter), the rotation, and the error that stopped it (the steps before it are kept).
#[derive(Default)]
struct PrefetchRead {
    meta: Option<Value>,
    oshash: Option<Result<String, String>>,
    rotation: Option<i64>,
    error: Option<TransferError>,
}

/// One file's details, read beside the others: `Err` is the stat's error text.
fn prefetch_read<H: PrefetchHost>(host: &H, video: &Path, ffprobe: Option<&str>, selection: &str, rotate: bool) -> Result<(fs::Metadata, PrefetchRead), String> {
    let stat = fs::metadata(video).map_err(|e| os_error(&e, video, None))?;
    let mut read = PrefetchRead::default();
    let meta = match host.probe(ffprobe, video) {
        Ok(Value::Object(m)) => Value::Object(m),
        Ok(other) => {
            read.error = Some(TransferError::new("AttributeError", format!("'{}' object has no attribute 'get'", py_type_name(&other))));
            return Ok((stat, read));
        }
        Err(e) => {
            read.error = Some(e);
            return Ok((stat, read));
        }
    };
    if meta_matches_resolution(&meta, selection) {
        read.oshash = Some(host.oshash_file(video).map_err(|e| e.text));
    }
    read.meta = Some(meta);
    if rotate {
        match host.display_rotation(video) {
            Ok(r) => read.rotation = Some(r),
            Err(e) => read.error = Some(e),
        }
    }
    Ok((stat, read))
}

/// The prefetch's arguments beside the job and its state.
#[derive(Clone, Copy)]
pub struct PrefetchOptions<'a> {
    /// The ffprobe the probe runs, when found.
    pub ffprobe: Option<&'a str>,
    /// The count the reports are out of.
    pub total: i64,
    /// The job's resolution filter (`ANY` when none).
    pub resolution_filter: Option<&'a str>,
    /// The job's orientation (`BOTH` when none): any other reads each file's rotation.
    pub orientation: Option<&'a str>,
    /// The files read at once (`LOCAL_PREFETCH_PARALLEL`).
    pub parallel: usize,
}

/// `_prefetch_local_upload_manifest(ctx, videos, ffprobe, state, total=, resolution_filter=, orientation=)`: every file's size, modified
/// time, probe and content hash noted in the job's manifest before the first upload (the hash only for files the resolution filter
/// keeps; the rotation too when an orientation is chosen). A file that cannot be read keeps its error and the others go on. Each file
/// done is reported; the manifest saved at most every few seconds while it is read and when it is done, with a summary.
pub fn prefetch_local_upload_manifest<H: PrefetchHost>(
    host: &H,
    videos: &[PathBuf],
    state: &mut Map<String, Value>,
    o: &PrefetchOptions,
) -> Result<Map<String, Value>, TransferError> {
    let PrefetchOptions { ffprobe, total, resolution_filter, orientation, parallel } = *o;
    let selection = ax_core::resolution_filter::normalize_resolution_filter(resolution_filter).map_err(|e| TransferError::new("ValueError", e))?;
    let rotate = orientation.filter(|o| !o.is_empty()).unwrap_or("BOTH").to_uppercase() != "BOTH";
    let mut manifest = dict_or_empty(state.get("file_manifest"))?;
    // Python points the state's manifest at this one once a file has been read; until then a save keeps the old one.
    let mut linked = false;
    let started = host.now();
    let mut saved_at = started;
    let mut done = 0i64;
    // Python reads every file at once (`gather`): an entry that is not a dict fails its own file, the others still read, then it raises.
    let mut failure: Option<TransferError> = None;
    for chunk in videos.chunks(parallel.max(1)) {
        // A file's earlier entry is read before the file itself (Python reads neither the probe nor the hash of one that is not a dict;
        // a file that cannot be stat'ed never reaches it).
        let entries: Vec<Option<Result<Map<String, Value>, TransferError>>> =
            chunk.iter().map(|v| fs::metadata(v).ok().map(|_| dict_or_empty(manifest.get(&*v.to_string_lossy())))).collect();
        let reads: Vec<_> = std::thread::scope(|s| {
            let selection = selection.as_str();
            let handles: Vec<_> = chunk
                .iter()
                .zip(&entries)
                .map(|(v, entry)| {
                    let skip = matches!(entry, Some(Err(_)));
                    s.spawn(move || if skip { None } else { Some(prefetch_read(host, v, ffprobe, selection, rotate)) })
                })
                .collect();
            handles.into_iter().map(|h| h.join().expect("a file's details")).collect()
        });
        for ((video, read), entry) in chunk.iter().zip(reads).zip(entries) {
            let key = video.to_string_lossy().into_owned();
            let Some(read) = read else {
                if let Some(Err(e)) = entry {
                    failure.get_or_insert(e);
                }
                continue;
            };
            match read {
                Err(text) => {
                    manifest.insert(key.clone(), json!({"path": key, "name": name_of(video), "size": 0, "error": format!("stat: {text}")}));
                }
                Ok((stat, read)) => {
                    let mut entry = match entry {
                        Some(Ok(e)) => e,
                        // stat'ed now but not before: read its entry now, as Python would
                        _ => match dict_or_empty(manifest.get(&key)) {
                            Ok(e) => e,
                            Err(e) => {
                                failure.get_or_insert(e);
                                continue;
                            }
                        },
                    };
                    let status = entry.get("metadata_status").cloned().unwrap_or(json!("PENDING"));
                    let size = stat.len() as i64;
                    for (k, v) in [
                        ("path", json!(key)),
                        ("name", json!(name_of(video))),
                        ("size", json!(size)),
                        ("size_human", json!(media_human_size(size))),
                        ("mtime", json!(st_mtime(&stat))),
                        ("metadata_status", status),
                    ] {
                        entry.insert(k.into(), v);
                    }
                    match &read.oshash {
                        Some(Err(text)) => {
                            entry.insert("oshash_error".into(), json!(text));
                        }
                        None if read.meta.is_some() => {
                            entry.insert("oshash_skipped".into(), json!("source_resolution_filter"));
                        }
                        _ => {}
                    }
                    if let Some(meta) = &read.meta {
                        let mut probe = Map::new();
                        for k in ["width", "height", "duration", "codec", "video_codec", "audio_codec", "format_name", "bitrate"] {
                            probe.insert(k.into(), meta.get(k).cloned().unwrap_or(Value::Null));
                        }
                        if let Some(r) = read.rotation {
                            probe.insert("rotation".into(), json!(r));
                        }
                        entry.insert("probe".into(), Value::Object(probe));
                    }
                    match read.error {
                        Some(e) => {
                            entry.insert("metadata_status".into(), json!("PARTIAL"));
                            entry.insert("metadata_error".into(), json!(e.named()));
                        }
                        None => {
                            entry.insert(
                                "oshash".into(),
                                json!(match read.oshash {
                                    Some(Ok(h)) => h,
                                    _ => String::new(),
                                }),
                            );
                            entry.insert("caption".into(), json!(""));
                            entry.insert("metadata_status".into(), json!("READY"));
                        }
                    }
                    manifest.insert(key, Value::Object(entry));
                    linked = true;
                }
            }
            done += 1;
            host.report(done, total, &name_of(video), &format!("Reading file details {done}/{total}"));
            let now = host.now();
            if now - saved_at >= PREFETCH_SAVE_EVERY_SECONDS {
                saved_at = now;
                let mut snapshot = state.clone();
                snapshot.insert("file_manifest".into(), Value::Object(manifest.clone()));
                host.save_state(&Value::Object(snapshot));
            }
        }
    }
    if linked {
        state.insert("file_manifest".into(), Value::Object(manifest.clone()));
    }
    if let Some(e) = failure {
        return Err(e);
    }
    host.save_state(&Value::Object(state.clone()));
    let elapsed = (host.now() - started).max(0.001);
    state.insert("file_manifest".into(), Value::Object(manifest.clone()));
    let entry = |v: &PathBuf| manifest.get(&*v.to_string_lossy()).cloned().unwrap_or(json!({}));
    let mut bytes = 0i64;
    for v in videos {
        bytes += int_or0(entry(v).get("size")).map_err(conversion)?;
    }
    let prefetched = videos.iter().filter(|v| entry(v).get("metadata_status") == Some(&json!("READY"))).count();
    let elapsed: f64 = format!("{elapsed:.3}").parse().expect("a number");
    state.insert(
        "manifest_summary".into(),
        json!({"files": videos.len(), "total_bytes": bytes, "prefetched": prefetched, "elapsed_seconds": elapsed, "order": "size_ascending"}),
    );
    host.save_state(&Value::Object(state.clone()));
    Ok(manifest)
}

/// What planning a local upload needs from the job beyond the prefetch and catalogue: its saved state, the folder check, the
/// media tools and the wall clock.
pub trait PlanHost: PrefetchHost + CatalogueHost {
    /// `ctx.load_state(default)`
    fn load_state(&self, default: &Value) -> Value;
    /// `workspace_guard.validate_local_upload_folder(db, folder)`: `Err` is why the folder may not be used.
    fn validate_folder(&self, folder: &Path) -> Result<(), String>;
    /// `ffmpeg_tools()`: ffmpeg and ffprobe, when found.
    fn ffmpeg_tools(&self) -> (Option<String>, Option<String>);
    /// `time.time()`
    fn wall_now(&self) -> f64;
}

/// A local upload as planned before the first send: the job's settings, its saved progress, and the videos to send in order.
#[derive(Clone, Debug)]
pub struct UploadPlan {
    pub folder: PathBuf,
    pub destination: crate::transfer_manager::Destination,
    /// `canonical_peer_id(destination)`
    pub dest_id: String,
    pub resolution_filter: String,
    pub max_minutes: Option<f64>,
    /// `HORIZONTAL`, `VERTICAL` or `BOTH`.
    pub orientation: String,
    pub include_subfolders: bool,
    pub delete_local_after_delivery: bool,
    /// `skip`, `optimize` or `split`.
    pub oversized_file_policy: String,
    pub split_upload: bool,
    pub ffmpeg: Option<String>,
    pub ffprobe: Option<String>,
    pub policy: crate::limits::UploadPolicy,
    pub state: Map<String, Value>,
    /// The files already verified on Telegram (by path).
    pub uploaded: HashSet<String>,
    /// The content hashes already delivered (stripped, lower case).
    pub uploaded_hashes: HashSet<String>,
    pub skipped_limit: HashSet<String>,
    pub failed: Map<String, Value>,
    pub pending_delivery: Map<String, Value>,
    /// Every video found (Content Automation's left out).
    pub videos: Vec<PathBuf>,
    pub automation_owned: usize,
    pub manifest: Map<String, Value>,
    /// The videos to send, smallest first.
    pub pending: Vec<PathBuf>,
    pub work_root: PathBuf,
    pub total: usize,
}

/// `set(saved list)`: its texts as they are; anything else kept too (it counts, as in Python's set) under a key no path can be.
fn text_set(v: Option<&Value>) -> HashSet<String> {
    v.and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|x| match x {
                    Value::String(s) => s.clone(),
                    other => format!("{NOT_A_PATH}{other}"),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// What a saved item that is not a text is keyed by in [`text_set`]'s set (a NUL, then its JSON): no path starts with a NUL.
pub const NOT_A_PATH: char = '\0';

/// The probe noted for a video in the manifest (`(manifest.get(path) or {}).get("probe") or {}`).
fn probe_of(manifest: &Map<String, Value>, video: &Path) -> Value {
    manifest.get(&*video.to_string_lossy()).and_then(|e| e.get("probe")).filter(|p| py_truthy(p)).cloned().unwrap_or(json!({}))
}

/// `sum(int((manifest.get(path) or {}).get("size") or 0) for path in videos)`
fn manifest_bytes(manifest: &Map<String, Value>, videos: &[PathBuf]) -> Result<i64, TransferError> {
    let mut total = 0;
    for v in videos {
        total += int_or0(manifest.get(&*v.to_string_lossy()).and_then(|e| e.get("size"))).map_err(conversion)?;
    }
    Ok(total)
}

/// Python's `f"{n:,}"` of a count.
fn count(n: usize) -> String {
    thousands(n)
}

/// `Path(text)`: pathlib's reading of a path, `.` parts and doubled or trailing separators dropped (`.` when nothing is left).
pub fn py_path(text: &str) -> PathBuf {
    let parts: PathBuf = Path::new(text).components().filter(|c| !matches!(c, Component::CurDir)).collect();
    if parts.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        parts
    }
}

/// `path / name` as pathlib makes it: `.` joined to a name is the name alone.
pub fn py_join(path: &Path, name: &str) -> PathBuf {
    if path == Path::new(".") {
        PathBuf::from(name)
    } else {
        path.join(name)
    }
}

fn runtime(text: impl Into<String>) -> TransferError {
    TransferError::new("RuntimeError", text)
}

/// The first part of the uploader's `run(ctx)`, up to the first send: the job's settings read and checked (resolution, duration and
/// orientation filters, folder, destination, oversized-file policy), its saved progress loaded, the folder scanned (Content
/// Automation's videos left out, those already verified skipped, sizes noted, smallest first, files still being copied left for the
/// next run), every file's details prefetched, the filters applied (each noted in the state and logged), the catalogue made and
/// every ready file checked once more; the plan is what the sends then work through.
pub async fn plan_local_upload<T: TelegramApi, H: PlanHost>(api: &T, conn: &Connection, host: &H) -> Result<UploadPlan, TransferError> {
    let job = CatalogueHost::job(host);
    let cfg = match job.get("detail") {
        Some(Value::String(s)) if !s.is_empty() => serde_json::from_str(s).unwrap_or(json!({})),
        _ => json!({}),
    };
    let Value::Object(cfg) = cfg else { return Err(TransferError::new("AttributeError", no_get(&cfg))) };
    let truthy_str = |k: &str| cfg.get(k).filter(|v| py_truthy(v)).map(py_str);
    let value_error = |e: &str| TransferError::new("ValueError", e);
    let resolution_filter = ax_core::resolution_filter::normalize_resolution_filter(truthy_str("resolution_filter").as_deref()).map_err(value_error)?;
    let max_minutes = match cfg.get("max_duration_minutes") {
        None | Some(Value::Null) | Some(Value::Bool(_)) => None,
        Some(v) => ax_core::duration_filter::normalize_max_minutes(Some(&py_str(v))).map_err(|e| value_error(&e))?,
    };
    let mut orientation = truthy_str("orientation").unwrap_or_else(|| "BOTH".into()).to_uppercase();
    if !matches!(orientation.as_str(), "HORIZONTAL" | "VERTICAL" | "BOTH") {
        orientation = "BOTH".into();
    }
    let folder = py_path(&truthy_str("folder").unwrap_or_else(|| ".".into()));
    host.validate_folder(&folder).map_err(runtime)?;
    let dest = job.get("destination_channel").cloned().unwrap_or(json!(""));
    let include_subfolders = cfg.get("include_subfolders").is_some_and(py_truthy);
    if !py_truthy(&dest) {
        return Err(runtime("Uploader job requires a destination channel."));
    }
    if !folder.is_dir() {
        return Err(runtime(format!("Folder not found: {}", folder.to_string_lossy())));
    }
    let channel = api.channel(int_or0(Some(&dest)).map_err(conversion)?).await.map_err(|e| match e {
        // Telethon's `get_entity` of a channel it cannot find
        TelegramError::NotFound(what) => TransferError::new("ValueError", format!("Could not find the input entity for {what}")),
        other => TransferError::from(other),
    })?;
    let destination = crate::transfer_manager::Destination { peer: crate::marked(channel.id), title: Some(channel.title), username: None };
    let dest_id = destination.key();
    let delete_local_after_delivery = cfg.get("delete_local_after_delivery").is_none_or(py_truthy);
    let oversized_file_policy =
        crate::limits::normalize_oversized_file_policy(&truthy_str("oversized_file_policy").unwrap_or_default(), cfg.get("split_upload").is_some_and(py_truthy), "optimize")
            .map_err(value_error)?;
    let split_upload = oversized_file_policy == "split";
    let (ffmpeg, ffprobe) = host.ffmpeg_tools();
    let default = json!({"uploaded": [], "uploaded_hashes": [], "skipped_upload_limit": [], "failed": {}, "pending_delivery": {}, "file_manifest": {}, "manifest_summary": {}});
    let mut state = match host.load_state(&default) {
        Value::Object(m) => m,
        other => return Err(TransferError::new("AttributeError", no_get(&other))),
    };
    let uploaded = text_set(state.get("uploaded"));
    let uploaded_hashes: HashSet<String> = state
        .get("uploaded_hashes")
        .filter(|v| py_truthy(v))
        .and_then(Value::as_array)
        .map(|items| items.iter().map(|x| py_strip(&py_str(x)).to_lowercase()).filter(|x| !x.is_empty()).collect())
        .unwrap_or_default();
    let mut skipped_limit = text_set(state.get("skipped_upload_limit"));
    let mut failed = Map::new();
    if let Some(Value::Object(m)) = state.get("failed") {
        for (k, v) in m {
            failed.insert(k.clone(), json!(py_str(v)));
        }
    }
    let pending_delivery = dict_or_empty(state.get("pending_delivery"))?;
    let policy = crate::limits::UploadPolicyCache::new().get(api, None, 0.0).await;
    CatalogueHost::log_event(host, &format!("Upload Local Files: {}", policy.describe()), "INFO", "", Value::Null);
    CatalogueHost::report(host, 0, 0, "", "Scanning folder for videos", None, true);
    let found = find_videos(&folder, include_subfolders).map_err(|e| TransferError::new(os_class(&e), os_error(&e, &folder, None)))?;
    let (videos, owned) = filter_local_upload_candidates(conn, &found);
    if !owned.is_empty() {
        CatalogueHost::log_event(
            host,
            &format!("Upload Local Files: excluded {} Content Automation-owned video(s); torrent downloads stay in the Content Automation pipeline", owned.len()),
            "INFO",
            "",
            Value::Null,
        );
    }
    let key = |v: &PathBuf| v.to_string_lossy().into_owned();
    let mut candidates: Vec<PathBuf> = videos
        .iter()
        .filter(|v| !uploaded.contains(&key(v)) && (oversized_file_policy != "skip" || !skipped_limit.contains(&key(v))))
        .cloned()
        .collect();
    if oversized_file_policy != "skip" {
        for v in &candidates {
            skipped_limit.remove(&key(v));
        }
        let mut kept: Vec<&String> = skipped_limit.iter().collect();
        kept.sort();
        state.insert("skipped_upload_limit".into(), json!(kept));
        CatalogueHost::save_state(host, &Value::Object(state.clone()));
    }
    let mut manifest = dict_or_empty(state.get("file_manifest"))?;
    CatalogueHost::report(host, 0, candidates.len() as i64, "", &format!("Reading the size of {} file(s)", count(candidates.len())), None, true);
    for v in &candidates {
        let size = fs::metadata(v).map(|m| m.len() as i64).unwrap_or(0);
        let mut entry = dict_or_empty(manifest.get(&key(v)))?;
        for (k, val) in [("path", json!(key(v))), ("name", json!(name_of(v))), ("size", json!(size)), ("size_human", json!(media_human_size(size)))] {
            entry.insert(k.into(), val);
        }
        manifest.insert(key(v), Value::Object(entry));
    }
    state.insert("file_manifest".into(), Value::Object(manifest.clone()));
    state.insert(
        "manifest_summary".into(),
        json!({"files": candidates.len(), "total_bytes": manifest_bytes(&manifest, &candidates)?, "order": "size_ascending", "captured_before_upload": true}),
    );
    CatalogueHost::save_state(host, &Value::Object(state.clone()));
    candidates = sort_local_upload_candidates(&candidates, &manifest).map_err(conversion)?;
    let now = host.wall_now();
    let busy: Vec<PathBuf> = candidates.iter().filter(|v| is_still_changing(v, now)).cloned().collect();
    let mut pending: Vec<PathBuf> = candidates.iter().filter(|v| !busy.contains(v)).cloned().collect();
    for k in ["resolution_filter_summary", "orientation_filter_summary", "duration_filter_summary"] {
        state.remove(k);
    }
    let mut summary = dict_or_empty(state.get("manifest_summary"))?;
    for k in ["resolution_filter", "orientation_filter", "duration_filter"] {
        summary.remove(k);
    }
    state.insert("manifest_summary".into(), Value::Object(summary));
    if !busy.is_empty() {
        let names: Vec<String> = busy.iter().take(5).map(|v| name_of(v)).collect();
        CatalogueHost::log_event(
            host,
            &format!(
                "Upload Local Files: {} file(s) changed in the last {STABLE_AFTER_SECONDS}s (probably still copying) and were left for the next run: {}{}",
                busy.len(),
                names.join(", "),
                if busy.len() > 5 { " ..." } else { "" }
            ),
            "WARN",
            "",
            Value::Null,
        );
    }
    if !pending.is_empty() {
        CatalogueHost::report(host, 0, pending.len() as i64, "", "Prefetching file metadata before upload", None, true);
        let options = PrefetchOptions {
            ffprobe: ffprobe.as_deref(),
            total: pending.len() as i64,
            resolution_filter: Some(&resolution_filter),
            orientation: Some(&orientation),
            parallel: LOCAL_PREFETCH_PARALLEL,
        };
        prefetch_local_upload_manifest(host, &pending, &mut state, &options)?;
        manifest = dict_or_empty(state.get("file_manifest"))?;
        pending = sort_local_upload_candidates(&pending, &manifest).map_err(conversion)?;
        let summarize = |state: &mut Map<String, Value>, name: &str, filter: Value, files_scanned: Option<usize>, pending: &[PathBuf]| -> Result<(), TransferError> {
            let mut summary = dict_or_empty(state.get("manifest_summary"))?;
            if let Some(n) = files_scanned {
                summary.insert("files_scanned".into(), json!(n));
            }
            summary.insert("files".into(), json!(pending.len()));
            summary.insert("total_bytes".into(), json!(manifest_bytes(&manifest, pending)?));
            summary.insert(name.into(), filter.clone());
            state.insert(format!("{name}_summary"), filter);
            state.insert("manifest_summary".into(), Value::Object(summary));
            Ok(())
        };
        if resolution_filter != "ANY" {
            let checked = pending.len();
            let mut unknown = 0;
            let mut kept = Vec::new();
            for v in &pending {
                let probe = probe_of(&manifest, v);
                if meta_matches_resolution(&probe, &resolution_filter) {
                    kept.push(v.clone());
                } else {
                    let dim = |k: &str| int_or0(probe.get(k)).ok();
                    let tier = match (dim("width"), dim("height")) {
                        (Some(w), Some(h)) => ax_core::resolution_filter::resolution_tier_for_dimensions(w, h),
                        _ => None,
                    };
                    if tier.is_none() {
                        unknown += 1;
                    }
                }
            }
            pending = kept;
            let filter = json!({"selection": resolution_filter, "checked": checked, "selected": pending.len(), "excluded": checked - pending.len(), "unknown_dimensions": unknown});
            summarize(&mut state, "resolution_filter", filter, Some(checked), &pending)?;
            CatalogueHost::log_event(
                host,
                &format!(
                    "Upload Local Files: source-resolution filter {resolution_filter} kept {}/{} video(s); {} had unknown dimensions.",
                    count(pending.len()),
                    count(checked),
                    count(unknown)
                ),
                "INFO",
                "",
                Value::Null,
            );
        }
        if orientation != "BOTH" {
            let checked = pending.len();
            let mut unknown = 0;
            let mut kept = Vec::new();
            for v in &pending {
                let probe = probe_of(&manifest, v);
                let rotation = int_or0(probe.get("rotation")).map_err(conversion)?;
                match display_orientation(probe.get("width").unwrap_or(&Value::Null), probe.get("height").unwrap_or(&Value::Null), rotation) {
                    "UNKNOWN" => unknown += 1,
                    actual if actual == orientation => kept.push(v.clone()),
                    _ => {}
                }
            }
            pending = kept;
            let filter = json!({"selection": orientation, "checked": checked, "selected": pending.len(), "excluded": checked - pending.len(), "unknown_dimensions": unknown});
            summarize(&mut state, "orientation_filter", filter, None, &pending)?;
            CatalogueHost::log_event(
                host,
                &format!(
                    "Upload Local Files: orientation filter {} kept {}/{} video(s); {} had unknown dimensions.",
                    orientation.to_lowercase(),
                    count(pending.len()),
                    count(checked),
                    count(unknown)
                ),
                "INFO",
                "",
                Value::Null,
            );
        }
        if max_minutes.is_some() {
            let checked = pending.len();
            let mut unknown = 0;
            let mut kept = Vec::new();
            for v in &pending {
                let seconds = float_or0(probe_of(&manifest, v).get("duration")).ok();
                if seconds.is_some_and(|s| ax_core::duration_filter::within_limit(Some(s), max_minutes)) {
                    kept.push(v.clone());
                } else if !seconds.is_some_and(|s| ax_core::duration_filter::known(Some(s))) {
                    unknown += 1;
                }
            }
            pending = kept;
            let described = ax_core::duration_filter::describe(max_minutes);
            let filter = json!({"selection": described, "checked": checked, "selected": pending.len(), "excluded": checked - pending.len(), "unknown_duration": unknown});
            summarize(&mut state, "duration_filter", filter, None, &pending)?;
            CatalogueHost::log_event(
                host,
                &format!(
                    "Upload Local Files: duration filter ({described}) kept {}/{} video(s); {} had no duration and were left out.",
                    count(pending.len()),
                    count(checked),
                    count(unknown)
                ),
                "INFO",
                "",
                Value::Null,
            );
        }
        if !pending.is_empty() {
            CatalogueHost::log_event(
                host,
                &format!(
                    "Upload Local Files: technical preflight captured {} file(s); local inventory and validated snapshots will finish before the first send. Scene and performer/studio identification may complete later.",
                    count(pending.len())
                ),
                "INFO",
                "",
                Value::Null,
            );
            prepare_local_upload_catalogue(conn, host, &pending, &mut manifest, &mut state, &mut failed, LOCAL_PREFLIGHT_PARALLEL).await?;
        }
        state.insert("file_manifest".into(), Value::Object(manifest.clone()));
        CatalogueHost::save_state(host, &Value::Object(state.clone()));
        if !pending.is_empty() {
            // Each ready file checked once more just before the sends: one that lost its readiness stays local, the others go on.
            let mut to_check: Vec<(PathBuf, Map<String, Value>)> = Vec::new();
            for v in &pending {
                let entry = dict_or_empty(manifest.get(&key(v)))?;
                if entry.get("upload_ready").is_some_and(py_truthy) {
                    to_check.push((v.clone(), entry));
                }
            }
            if !to_check.is_empty() {
                CatalogueHost::report(host, 0, to_check.len() as i64, "", &format!("Local Upload · last check before sending {} video(s)", count(to_check.len())), None, false);
                for (v, entry) in &mut to_check {
                    let checked = (|| {
                        let media_id = int_or0(entry.get("media_id")).map_err(conversion)?;
                        if media_id == 0 {
                            return Err(runtime("Local inventory did not create a staging record"));
                        }
                        require_local_upload_assets_ready(conn, host, media_id, v, true, true).map(|_| ())
                    })();
                    let Err(e) = checked else { continue };
                    let reason = if e.text.is_empty() { format!("Local preflight failed: {}", e.class) } else { format!("Local preflight failed: {}", e.named()) };
                    let cut = |n: usize| reason.chars().take(n).collect::<String>();
                    entry.insert("upload_ready".into(), json!(false));
                    entry.insert("preparation_error".into(), json!(cut(1000)));
                    manifest.insert(key(v), Value::Object(entry.clone()));
                    failed.insert(key(v), json!(reason));
                    let media_id = int_or0(entry.get("media_id")).map_err(conversion)?;
                    CatalogueHost::log_event(
                        host,
                        &format!("Upload Local Files: {} lost snapshot readiness before sending; keeping the source and continuing: {}", name_of(v), cut(600)),
                        "WARN",
                        "telegram_upload.preflight_skipped",
                        json!({"filename": name_of(v), "media_id": media_id, "error": cut(1000)}),
                    );
                }
            }
            state.insert("file_manifest".into(), Value::Object(manifest.clone()));
            state.insert("failed".into(), Value::Object(failed.clone()));
            CatalogueHost::save_state(host, &Value::Object(state.clone()));
        }
    }
    let work_root = py_join(&folder, WORK_DIR_NAME);
    let total = pending.len();
    if !failed.is_empty() {
        CatalogueHost::log_event(
            host,
            &format!("Upload Local Files: resuming {} previously failed file(s); failure state is not treated as successful upload.", failed.len()),
            "INFO",
            "",
            Value::Null,
        );
    }
    let scope = if include_subfolders { "including subfolders" } else { "selected folder only" };
    CatalogueHost::log_event(
        host,
        &format!(
            "Upload Local Files: {total} local videos to upload from {} ({scope}; {} previously verified, {} skipped by size, {} delivered fingerprints, {} pending deliveries, {} Content Automation-owned excluded)",
            folder.to_string_lossy(),
            uploaded.len(),
            skipped_limit.len(),
            uploaded_hashes.len(),
            pending_delivery.len(),
            owned.len()
        ),
        "INFO",
        "",
        Value::Null,
    );
    let checked = |name: &str| state.get(name).and_then(|s| s.get("checked")).map(|c| int_or0(Some(c)).unwrap_or(0)).unwrap_or(0) > 0;
    let mut empty = "No videos found".to_string();
    if total == 0 && resolution_filter != "ANY" && checked("resolution_filter_summary") {
        empty = format!("No videos matched {resolution_filter}");
    }
    if total == 0 && orientation != "BOTH" && checked("orientation_filter_summary") {
        empty = format!("No {} videos found", orientation.to_lowercase());
    }
    if total == 0 && max_minutes.is_some() && checked("duration_filter_summary") {
        empty = format!("No videos {}", ax_core::duration_filter::describe(max_minutes));
    }
    CatalogueHost::report(host, 0, total as i64, "", if total > 0 { "Preparing first file" } else { &empty }, None, true);
    Ok(UploadPlan {
        folder,
        destination,
        dest_id,
        resolution_filter,
        max_minutes,
        orientation,
        include_subfolders,
        delete_local_after_delivery,
        oversized_file_policy,
        split_upload,
        ffmpeg,
        ffprobe,
        policy,
        state,
        uploaded,
        uploaded_hashes,
        skipped_limit,
        failed,
        pending_delivery,
        videos,
        automation_owned: owned.len(),
        manifest,
        pending,
        work_root,
        total,
    })
}

/// `list(a_set)` written back to the state: the texts sorted (Python's order is the set's own), the items that were not texts as
/// they were saved.
fn set_values(set: &HashSet<String>) -> Value {
    let mut items: Vec<&String> = set.iter().collect();
    items.sort();
    json!(items
        .into_iter()
        .map(|x| match x.strip_prefix(NOT_A_PATH) {
            Some(saved) => serde_json::from_str(saved).unwrap_or_else(|_| json!(saved)),
            None => json!(x),
        })
        .collect::<Vec<_>>())
}

/// `f"{type(e).__name__}: {e}" if str(e) else type(e).__name__`
fn reason_of(e: &TransferError) -> String {
    if e.text.is_empty() {
        e.class.clone()
    } else {
        format!("{}: {}", e.class, e.text)
    }
}

/// `dict((state.get("file_manifest") or {}).get(str(video)) or {})`
fn manifest_entry_of(state: &Map<String, Value>, video: &Path) -> Result<Map<String, Value>, TransferError> {
    match state.get("file_manifest").filter(|m| py_truthy(m)) {
        None => Ok(Map::new()),
        Some(Value::Object(m)) => dict_or_empty(m.get(&*video.to_string_lossy())),
        Some(other) => Err(TransferError::new("AttributeError", no_get(other))),
    }
}

/// `int(entry.get(a) or entry.get(b) or 0)` of the first truthy value.
fn first_int(maps: &[(&Map<String, Value>, &str)]) -> Result<i64, TransferError> {
    int_or0(maps.iter().filter_map(|(m, k)| m.get(*k)).find(|v| py_truthy(v))).map_err(conversion)
}

/// What `send_local_video` answered: the (first) video message, and a split delivery's record.
#[derive(Clone, Debug)]
pub struct SentVideo {
    pub message: crate::Message,
    /// `SplitDeliveryResult.to_dict()`, for a video sent in volumes.
    pub split: Option<Value>,
}

/// Why `send_local_video` did not answer.
#[derive(Clone, Debug)]
pub enum SendFailure {
    /// `LocalVideoCoverError`: the video message it made (0 when none), and the error.
    Cover {
        message_id: i64,
        error: TransferError,
    },
    /// A flood wait of this many seconds (`flood_wait_seconds(e)`).
    FloodWait(i64),
    Other(TransferError),
}

/// What one send of a local video is given.
#[derive(Clone, Debug)]
pub struct VideoSend<'a> {
    pub video: &'a Path,
    pub contact_sheet: &'a Path,
    pub caption: &'a str,
    pub meta: &'a Value,
    pub file_name: &'a str,
    pub split_upload: bool,
    pub message_random_id: i64,
    pub baseline_message_id: i64,
}

/// What the sends of a local upload need from the job beyond its plan: its checkpoints and transfer telemetry, the video lock,
/// the media steps (size optimization, the stream-ready copy, snapshots and contact sheets), Telegram's send, publish and checks, the
/// delivery's record and the source's removal.
pub trait SendHost: PlanHost {
    /// `ctx.checkpoint()`: `Err` of class `JobSkipped` skips the file, any other stops it.
    fn checkpoint(&self) -> impl std::future::Future<Output = Result<(), TransferError>> + Send;
    /// `ctx.cancel_requested()`, `ctx.pause_requested()`, `ctx.skip_requested()`: `Cancel`, `Pause` or `Skip`, the first asked.
    fn requested(&self) -> Option<&'static str>;
    /// `ctx.report(..., progress=True, force=True)`
    fn report_status(&self, completed: i64, total: i64, current_item: &str, operation: &str);
    /// `ctx.activity(message, operation=, current_item=, level=, event=, details=)`
    fn activity_at(&self, message: &str, operation: &str, current_item: &str, level: &str, event: &str, details: Value);
    /// `ctx.db.set_job_transfer_telemetry(ctx.job_id, telemetry, min_interval=)` (its errors are the host's).
    fn telemetry(&self, telemetry: Value, min_interval: f64);
    /// `uuid.uuid4().hex[:12]`
    fn unique_name(&self) -> String;
    /// `secrets.randbits(63) or 1`
    fn random_id(&self) -> i64;
    /// `asyncio.sleep(seconds)` (stoppable).
    fn sleep(&self, seconds: i64) -> impl std::future::Future<Output = Result<(), TransferError>> + Send;
    /// `video_operation_lock(identity_key=, file_path=).__aenter__()`
    fn lock_video(&self, identity: &str, video: &Path) -> impl std::future::Future<Output = Result<(), TransferError>> + Send;
    /// Its `__aexit__` (its errors are the host's).
    fn unlock_video(&self, video: &Path) -> impl std::future::Future<Output = ()> + Send;
    /// `optimize_for_limit(ffmpeg, video, out_dir, limit, probe, ffprobe=, report=)`: the smaller copy and how it was made.
    fn optimize(
        &self,
        ffmpeg: &str,
        video: &Path,
        out_dir: &Path,
        limit: i64,
        ffprobe: Option<&str>,
        report: &(dyn Fn(&str) + Sync),
    ) -> impl std::future::Future<Output = Result<(PathBuf, Value), TransferError>> + Send;
    /// `prepare_video_async(ctx, src, ffmpeg, ffprobe, i, total, work_dir=)`: the file to send, `None` when none was made.
    fn prepare_video(
        &self,
        src: &Path,
        ffmpeg: Option<&str>,
        ffprobe: Option<&str>,
        index: i64,
        total: i64,
        work_dir: &Path,
    ) -> impl std::future::Future<Output = Result<Option<PathBuf>, TransferError>> + Send;
    /// `prepare_local_delivery_assets(ctx.db, video, source_oshash=, video_meta=, ctx=ctx, display_filename=)`: the representative
    /// still and the contact sheet.
    fn delivery_assets(
        &self,
        video: &Path,
        source_oshash: Option<&str>,
        meta: &Value,
        display_filename: Option<&str>,
    ) -> impl std::future::Future<Output = Result<(PathBuf, PathBuf), TransferError>> + Send;
    /// `thumbnail_cache.local_playback_snapshot_path(video)`
    fn playback_snapshot_path(&self, video: &Path) -> PathBuf;
    /// `send_local_video(client, destination, ...)`, with its progress (bytes sent, size) and status (message, wait) callbacks.
    fn send_video(
        &self,
        send: &VideoSend<'_>,
        progress: &(dyn Fn(i64, i64) + Sync),
        status: &(dyn Fn(&str, i64) + Sync),
    ) -> impl std::future::Future<Output = Result<SentVideo, SendFailure>> + Send;
    /// `publish_snapshot(client, destination, sheet, file_name=, message_random_id=, baseline_message_id=)`: the message's id (0 when
    /// none came back).
    fn publish_snapshot(&self, sheet: &Path, file_name: &str, random_id: i64, baseline: i64) -> impl std::future::Future<Output = Result<i64, TransferError>> + Send;
    /// `verify_delivery(client, destination, video_id, thumb_id, expected_name=)`
    fn verify_delivery(&self, video_id: i64, thumb_id: i64, expected_name: &str) -> impl std::future::Future<Output = Result<(bool, String), TransferError>> + Send;
    /// `verify_split_delivery(client, destination, split)`
    fn verify_split(&self, split: &Value) -> impl std::future::Future<Output = Result<(bool, String), TransferError>> + Send;
    /// `client.get_messages(destination, ids=message_id)`
    fn get_message(&self, message_id: i64) -> impl std::future::Future<Output = Result<Option<crate::Message>, TransferError>> + Send;
    /// `verify_destination_pair(client, destination, video_id, thumb_id, expected_video_name=, require_native_video=True)`
    fn verify_pair(&self, video_id: i64, thumb_id: i64, expected_name: &str) -> impl std::future::Future<Output = Result<(bool, String), TransferError>> + Send;
    /// `ensure_local_video_cover(client, destination, message_id, cover_bytes)`
    fn ensure_cover(&self, message_id: i64, cover: &[u8]) -> impl std::future::Future<Output = Result<(), TransferError>> + Send;
    /// `split_files.finalize_split_group(ctx.db, group_id, status=)` (its errors are ignored).
    fn finalize_split_group(&self, group_id: &str, status: &str) -> Result<(), TransferError>;
    /// `_commit_verified_local_delivery(ctx, ...)` ([`commit_verified_local_delivery`]).
    fn commit(&self, commit: &LocalCommit<'_>) -> impl std::future::Future<Output = Result<Value, TransferError>> + Send;
    /// `_delete_verified_source_file(video, ctx.db.log)`
    fn delete_source(&self, video: &Path) -> impl std::future::Future<Output = bool> + Send;
    /// `thumbnail_cache.cleanup_local_delivery_artifacts(video)`
    fn cleanup_delivery_artifacts(&self, video: &Path) -> Result<(), TransferError>;
    /// `thumbnail_cache.cleanup_local_generated_snapshot_set(ctx.db, upload_video)`
    fn cleanup_generated_snapshots(&self, upload_video: &Path) -> Result<(), TransferError>;
}

/// `_publish_checkpointed_contact_sheet(ctx, client, destination, sheet, file_name=, video_key=, pending=, ...)`: the companion image's
/// request identity (kept from an earlier try, else new) and the destination's last message id are saved before it is published.
#[allow(clippy::too_many_arguments)]
pub async fn publish_checkpointed_contact_sheet<T: TelegramApi, H: SendHost>(
    api: &T,
    host: &H,
    peer: i64,
    sheet: &Path,
    file_name: &str,
    video_key: &str,
    pending: &Map<String, Value>,
    pending_delivery: &mut Map<String, Value>,
    state: &mut Map<String, Value>,
) -> Result<i64, TransferError> {
    let mut pending = pending.clone();
    let mut request_id = int_or0(pending.get("thumbnail_random_id")).map_err(conversion)?;
    if request_id == 0 {
        request_id = host.random_id();
    }
    let baseline = match pending.get("thumbnail_baseline_message_id") {
        None | Some(Value::Null) => latest_destination_message_id(api, peer).await?,
        Some(v) => int_or0(Some(v)).map_err(conversion)?,
    };
    pending.insert("stage".into(), json!("thumbnail_send_started"));
    pending.insert("thumbnail_random_id".into(), json!(request_id));
    pending.insert("thumbnail_baseline_message_id".into(), json!(baseline));
    pending_delivery.insert(video_key.into(), Value::Object(pending));
    state.insert("pending_delivery".into(), Value::Object(pending_delivery.clone()));
    PrefetchHost::save_state(host, &Value::Object(state.clone()));
    match host.publish_snapshot(sheet, file_name, request_id, baseline).await {
        Ok(id) => Ok(id),
        Err(e) if e.class == "JobCancelled" || e.class == "JobSkipped" => Err(e),
        Err(e) => Err(runtime(format!("Companion-image upload failed for {}: {}", name_of(Path::new(file_name)), reason_of(&e)))),
    }
}

/// How one upload's progress is reported: when it was last shown, the bytes then, and what has been logged.
struct UploadProgress {
    last: f64,
    last_sent: i64,
    last_logged_percent: i64,
    completion_logged: bool,
    meter: crate::transfer::RollingTransferProgress,
}

/// What the loop does with a file after its gate: carry on with the next one.
enum Next {
    Done,
}

/// The sends of the uploader's `run(ctx)`, after [`plan_local_upload`]: each planned video in turn is skipped when its preparation
/// was not verified or (policy Skip) it is over the account's safe limit, recognised when the same content was already delivered,
/// else locked, optimized when oversized, made stream-ready, given its snapshots and contact sheet, sent (its checkpoint saved before
/// and after, flood waits waited out), paired with its contact sheet, verified, recorded and removed (when the job says so). A file
/// that fails is noted and the queue goes on; a job with failures ends in an error naming them.
pub async fn send_planned_uploads<T: TelegramApi, H: SendHost>(api: &T, host: &H, plan: &mut UploadPlan) -> Result<(), TransferError> {
    let total = plan.total;
    let pending_videos = plan.pending.clone();
    for (i, video) in pending_videos.iter().enumerate() {
        let key = video.to_string_lossy().into_owned();
        let name = name_of(video);
        let entry = manifest_entry_of(&plan.state, video)?;
        if !entry.get("upload_ready").is_some_and(py_truthy) {
            let reason = match plan.failed.get(&key).filter(|v| py_truthy(v)) {
                Some(v) => v.clone(),
                None => json!(entry
                    .get("preparation_error")
                    .filter(|v| py_truthy(v))
                    .map(py_str)
                    .unwrap_or_else(|| "Required local upload preparation was not verified; source retained".into())),
            };
            plan.failed.insert(key.clone(), reason);
            plan.state.insert("failed".into(), Value::Object(plan.failed.clone()));
            PrefetchHost::save_state(host, &Value::Object(plan.state.clone()));
            CatalogueHost::report(host, i as i64 + 1, total as i64, &name, &format!("Skipped {name} — local preparation is not ready; continuing"), None, true);
            continue;
        }
        let mut item_work: Option<PathBuf> = None;
        let mut optimizer_dir: Option<PathBuf> = None;
        let mut locked = false;
        let outcome = match send_one(api, host, plan, i, video, &mut item_work, &mut optimizer_dir, &mut locked).await {
            Err(e) if e.class == "JobSkipped" => {
                CatalogueHost::log_event(host, &format!("Upload Local Files: skipped current file {name}"), "INFO", "", Value::Null);
                CatalogueHost::report(host, i as i64, total as i64, &name, &format!("Skipped {name} — continuing queue"), Some(share(i as f64, total as i64)), true);
                Ok(())
            }
            other => other.map(|Next::Done| ()),
        };
        // `finally`: the lock released, this file's work folders removed, the work root too when it is empty.
        if locked {
            host.unlock_video(video).await;
        }
        for dir in [&item_work, &optimizer_dir].into_iter().flatten() {
            let _ = fs::remove_dir_all(dir);
        }
        let _ = fs::remove_dir(&plan.work_root);
        outcome?;
    }
    if !plan.failed.is_empty() {
        let n = plan.failed.len();
        let mut summary = plan.failed.iter().take(5).map(|(k, v)| format!("{}: {}", name_of(Path::new(k)), py_str(v))).collect::<Vec<_>>().join("; ");
        if n > 5 {
            summary += &format!("; +{} more", n - 5);
        }
        let done = total.saturating_sub(n);
        CatalogueHost::report(
            host,
            done as i64,
            total as i64,
            "",
            &format!("Upload incomplete — {n} file(s) failed verification/upload"),
            Some(share(done as f64, total as i64)),
            true,
        );
        return Err(runtime(format!("Upload Local Files incomplete: {n} file(s) were not verified in Telegram. {summary}")));
    }
    let skipped = plan.videos.iter().filter(|v| plan.skipped_limit.contains(&*v.to_string_lossy())).collect::<HashSet<_>>().len();
    let final_op = if skipped > 0 { format!("Upload queue completed with {skipped} size-limited skip(s)") } else { "Upload queue completed".into() };
    CatalogueHost::report(host, total as i64, total as i64, "", &final_op, Some(100.0), true);
    Ok(())
}

/// `state[...] = ...; ctx.save_state(state)` of the sets and maps a delivery changes.
fn save_progress<H: SendHost>(host: &H, plan: &mut UploadPlan, keys: &[&str]) {
    for k in keys {
        let v = match *k {
            "uploaded" => set_values(&plan.uploaded),
            "uploaded_hashes" => set_values(&plan.uploaded_hashes),
            "skipped_upload_limit" => set_values(&plan.skipped_limit),
            "failed" => Value::Object(plan.failed.clone()),
            "pending_delivery" => Value::Object(plan.pending_delivery.clone()),
            _ => unreachable!("only these are saved"),
        };
        plan.state.insert((*k).into(), v);
    }
    PrefetchHost::save_state(host, &Value::Object(plan.state.clone()));
}

/// The source's removal after a verified delivery, logged as Python logs it: `deleted`, `deleted_failed` or `kept` of `messages`.
async fn remove_source<H: SendHost>(host: &H, plan: &UploadPlan, video: &Path, messages: [(&str, &str); 3]) {
    let deleted = if plan.delete_local_after_delivery { host.delete_source(video).await } else { false };
    let (message, level) = if deleted {
        messages[0]
    } else if plan.delete_local_after_delivery {
        messages[1]
    } else {
        messages[2]
    };
    CatalogueHost::log_event(host, message, level, "", Value::Null);
}

/// One planned video's send, from its first checkpoint to its source's removal; the caller releases its lock and work folders.
#[allow(clippy::too_many_arguments)]
async fn send_one<T: TelegramApi, H: SendHost>(
    api: &T,
    host: &H,
    plan: &mut UploadPlan,
    i: usize,
    video: &Path,
    item_work: &mut Option<PathBuf>,
    optimizer_dir: &mut Option<PathBuf>,
    locked: &mut bool,
) -> Result<Next, TransferError> {
    let total = plan.total;
    let (ii, tt) = (i as i64, total as i64);
    let key = video.to_string_lossy().into_owned();
    let name = name_of(video);
    host.checkpoint().await?;
    CatalogueHost::report(host, ii, tt, &name, &format!("Preparing {name}"), None, true);
    let file_size = match fs::metadata(video) {
        Ok(m) => m.len() as i64,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(runtime(format!("Upload source disappeared: {}", video.display()))),
        Err(e) => return Err(TransferError::new("OSError", e.to_string())),
    };
    let safe_limit = plan.policy.safe_limit_bytes;
    let oversized = file_size > safe_limit;
    if oversized && plan.oversized_file_policy == "skip" {
        plan.skipped_limit.insert(key.clone());
        plan.failed.shift_remove(&key);
        save_progress(host, plan, &["skipped_upload_limit", "failed"]);
        let reason = format!(
            "Skipped {name}: {} exceeds the {} safe Telegram upload limit; oversized-file policy is Skip. Source retained.",
            media_human_size(file_size),
            media_human_size(safe_limit)
        );
        CatalogueHost::log_event(
            host,
            &format!("Upload Local Files: {reason}"),
            "WARN",
            "telegram_upload.oversized_skipped",
            json!({"filename": name, "size_bytes": file_size, "safe_limit_bytes": safe_limit}),
        );
        CatalogueHost::report(host, ii + 1, tt, &name, "Skipped oversized file", None, true);
        return Ok(Next::Done);
    }
    let pending = match plan.pending_delivery.get(&key).filter(|v| py_truthy(v)) {
        None => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(other) => return Err(TransferError::new("AttributeError", no_get(other))),
    };
    let entry = manifest_entry_of(&plan.state, video)?;
    if pending.get("video_id").is_some_and(py_truthy) && pending.get("split_delivery").is_some_and(Value::is_object) {
        recover_split_delivery(api, host, plan, video, pending.clone(), &entry).await?;
        return Ok(Next::Done);
    }
    if pending.get("video_id").is_some_and(py_truthy) {
        if recover_pair_delivery(api, host, plan, i, video, pending.clone(), &entry).await? {
            return Ok(Next::Done);
        }
        if pending.get("stage").filter(|v| py_truthy(v)).map(py_str).unwrap_or_default() != "send_started" {
            plan.pending_delivery.shift_remove(&key);
            save_progress(host, plan, &["pending_delivery"]);
        }
    }
    let entry_text = |k: &str| entry.get(k).filter(|v| py_truthy(v)).map(py_str).unwrap_or_default();
    let mut source_oshash: Option<String> = Some(py_strip(&entry_text("oshash")).to_string()).filter(|s| !s.is_empty());
    if source_oshash.is_none() {
        match PrefetchHost::oshash_file(host, video) {
            Ok(h) => source_oshash = Some(h).filter(|h| !h.is_empty()),
            Err(e) => CatalogueHost::log_event(host, &format!("Upload Local Files: OSHASH unavailable for {name}: {}", e.text), "WARN", "", Value::Null),
        }
    }
    if let Some(h) = &source_oshash {
        if plan.uploaded_hashes.contains(&py_strip(h).to_lowercase()) {
            plan.uploaded.insert(key.clone());
            plan.failed.shift_remove(&key);
            save_progress(host, plan, &["uploaded", "uploaded_hashes", "failed"]);
            let done = format!("Upload Local Files: duplicate fingerprint already delivered for {name}; source deleted.");
            let failed = format!("Upload Local Files: duplicate fingerprint already delivered for {name}; source retained because deletion failed.");
            let kept = format!("Upload Local Files: duplicate fingerprint already delivered for {name}; source retained by setting.");
            remove_source(host, plan, video, [(&done, "INFO"), (&failed, "WARN"), (&kept, "INFO")]).await;
            return Ok(Next::Done);
        }
    }
    host.lock_video(source_oshash.as_deref().unwrap_or(""), video).await?;
    *locked = true;
    let mut upload_source = video.to_path_buf();
    if oversized && !plan.split_upload {
        let Some(ffmpeg) = plan.ffmpeg.clone() else {
            return Err(runtime(format!("{name} exceeds the {} safe limit and FFmpeg is unavailable for size optimization", media_human_size(safe_limit))));
        };
        let dir = py_join(&plan.work_root, &host.unique_name());
        *optimizer_dir = Some(dir.clone());
        let report = |message: &str| CatalogueHost::report(host, ii, tt, &name, message, Some(share(i as f64, total as i64)), true);
        let optimized = match host.optimize(&ffmpeg, video, &dir, safe_limit, plan.ffprobe.as_deref(), &report).await {
            Ok((path, how)) => match fs::metadata(&path) {
                Ok(m) => Ok((path, how, m.len() as i64)),
                Err(e) => Err(missing_error(e, &path)),
            },
            Err(e) => Err(e),
        };
        match optimized {
            Ok((path, how, size)) => {
                let field = |k: &str| how.get(k).map(py_str).unwrap_or_else(|| "None".into());
                CatalogueHost::log_event(
                    host,
                    &format!(
                        "Upload Local Files: optimized oversized {name} from {} to {} using {} in {} pass(es); source preserved.",
                        media_human_size(file_size),
                        media_human_size(size),
                        field("encoder"),
                        field("attempts")
                    ),
                    "INFO",
                    "",
                    Value::Null,
                );
                upload_source = path;
            }
            Err(e) if e.class == "JobSkipped" || e.class == "CancelledError" => return Err(e),
            Err(e) => {
                let reason = reason_of(&e);
                plan.failed.insert(key.clone(), json!(reason));
                save_progress(host, plan, &["failed"]);
                CatalogueHost::log_event(
                    host,
                    &format!("Upload Local Files: compressing {name} failed: {}", reason.chars().take(600).collect::<String>()),
                    "ERROR",
                    "telegram_upload.optimize_failed",
                    Value::Null,
                );
                CatalogueHost::report(host, ii + 1, tt, &name, &format!("FAILED — could not compress {name}"), None, true);
                return Ok(Next::Done);
            }
        }
    }
    let delivered = deliver(api, host, plan, i, video, &upload_source, &entry, source_oshash.as_deref(), item_work).await;
    match delivered {
        Ok(()) => Ok(Next::Done),
        Err(e) if e.class == "JobSkipped" => Err(e),
        Err(e) if e.class == "UploadLimitExceeded" => {
            plan.skipped_limit.insert(key.clone());
            plan.failed.shift_remove(&key);
            save_progress(host, plan, &["skipped_upload_limit", "failed"]);
            CatalogueHost::log_event(host, &format!("Upload Local Files: {}", e.text), "WARN", "", Value::Null);
            CatalogueHost::report(host, ii + 1, tt, &name, &e.text, Some(share(i as f64 + 1.0, total as i64)), true);
            Ok(Next::Done)
        }
        Err(e) => {
            let reason = reason_of(&e);
            plan.failed.insert(key.clone(), json!(reason));
            save_progress(host, plan, &["failed"]);
            CatalogueHost::log_event(host, &format!("Upload failed for {name}: {reason}"), "ERROR", "", Value::Null);
            CatalogueHost::report(host, ii, tt, &name, &format!("FAILED — {name}: {reason}"), Some(share(i as f64, total as i64)), true);
            Ok(Next::Done)
        }
    }
}

/// Python's `FileNotFoundError` (or `OSError`) of a file that could not be read.
fn missing_error(e: std::io::Error, path: &Path) -> TransferError {
    if e.kind() == std::io::ErrorKind::NotFound {
        TransferError::new("FileNotFoundError", format!("[Errno 2] No such file or directory: {}", py_repr_str(&path.to_string_lossy())))
    } else {
        TransferError::new("OSError", e.to_string())
    }
}

/// The checkpoint of a send as `run` saves it, the stage and the delivery's identity.
fn checkpoint_fields(stage: &str, oshash: Option<&str>, entry: &Map<String, Value>, name: &str, caption: &str) -> Result<Vec<(String, Value)>, TransferError> {
    Ok(vec![
        ("stage".into(), json!(stage)),
        ("oshash".into(), json!(oshash.unwrap_or(""))),
        ("thumbnail_source".into(), json!("playback-contact-sheet-36")),
        ("media_id".into(), json!(first_int(&[(entry, "media_id")])?)),
        ("source_message_id".into(), json!(first_int(&[(entry, "media_message_id")])?)),
        ("filename".into(), json!(name)),
        ("caption".into(), json!(caption)),
    ])
}

/// A new delivery of one video, within `run`'s per-file `try`: made stream-ready, its snapshots and contact sheet made, sent, paired,
/// verified, recorded, its delivery-only files cleaned up and its source removed.
#[allow(clippy::too_many_arguments)]
async fn deliver<T: TelegramApi, H: SendHost>(
    api: &T,
    host: &H,
    plan: &mut UploadPlan,
    i: usize,
    video: &Path,
    upload_source: &Path,
    entry: &Map<String, Value>,
    source_oshash: Option<&str>,
    item_work: &mut Option<PathBuf>,
) -> Result<(), TransferError> {
    let total = plan.total;
    let (ii, tt) = (i as i64, total as i64);
    let key = video.to_string_lossy().into_owned();
    let name = name_of(video);
    let peer = plan.destination.peer;
    host.checkpoint().await?;
    CatalogueHost::report(host, ii, tt, &name, &format!("Checking Telegram stream compatibility: {name}"), None, false);
    let work = py_join(&plan.work_root, &host.unique_name());
    *item_work = Some(work.clone());
    let Some(upload_video) = host.prepare_video(upload_source, plan.ffmpeg.as_deref(), plan.ffprobe.as_deref(), ii, tt, &work).await? else {
        return Err(runtime(format!("Could not prepare {name}: no uploadable media was produced")));
    };
    host.checkpoint().await?;
    let meta = PrefetchHost::probe(host, plan.ffprobe.as_deref(), &upload_video)?;
    let prefetched_caption = py_strip(&entry.get("caption").filter(|v| py_truthy(v)).map(py_str).unwrap_or_default()).to_string();
    let same_file = resolved(&upload_video) == resolved(video);
    let mut source_meta = dict_or_empty(entry.get("probe"))?;
    if source_meta.is_empty() && same_file {
        source_meta = meta.as_object().cloned().unwrap_or_default();
    }
    let snapshot = host.playback_snapshot_path(video);
    let before_snapshot = snapshot.is_file().then_some(snapshot);
    let source_meta = if source_meta.is_empty() { meta.clone() } else { Value::Object(source_meta) };
    let (source_thumb, _source_sheet) = host.delivery_assets(video, source_oshash, &source_meta, None).await?;
    let operation = match &before_snapshot {
        Some(before) if resolved(&source_thumb) == resolved(before) => format!("Reusing existing Archive X snapshots: {name}"),
        _ => format!("Prepared Archive X snapshots: {name}"),
    };
    CatalogueHost::report(host, ii, tt, &name, &operation, Some(share(i as f64, total as i64)), true);
    let file_name = delivered_filename(video);
    let (delivery_rep, delivery_sheet) = host.delivery_assets(&upload_video, if same_file { source_oshash } else { None }, &meta, Some(&file_name)).await?;
    host.checkpoint().await?;
    let caption = if prefetched_caption.is_empty() {
        let media_id = first_int(&[(entry, "media_id")])?;
        CatalogueHost::build_caption(host, video, &meta, source_oshash.unwrap_or(""), media_id).await?
    } else {
        prefetched_caption
    };
    fs::read(&delivery_sheet).map_err(|e| missing_error(e, &delivery_sheet))?;
    let size_of = |p: &Path| fs::metadata(p).map(|m| m.len() as i64).map_err(|e| missing_error(e, p));
    let mut shown = Map::new();
    for k in ["video_codec", "audio_codec", "codec", "width", "height", "fps", "duration", "bitrate"] {
        if let Some(v) = meta.get(k) {
            shown.insert(k.into(), v.clone());
        }
    }
    let details = json!({
        "source_path": key, "upload_path": upload_video.to_string_lossy(), "upload_bytes": size_of(&upload_video)?,
        "representative_path": delivery_rep.to_string_lossy(), "contact_sheet_path": delivery_sheet.to_string_lossy(),
        "contact_sheet_bytes": size_of(&delivery_sheet)?, "snapshot_frames": 36, "contact_sheet_rows": 6, "contact_sheet_columns": 6,
        "metadata": shown, "caption": caption.chars().take(2000).collect::<String>(),
    });
    CatalogueHost::activity(
        host,
        &format!("Prepared local upload payload for {name}"),
        "Local upload · video and contact sheet ready",
        &name,
        "local_upload.payload_ready",
        details,
    );
    let mut checkpoint = dict_or_empty(plan.pending_delivery.get(&key))?;
    let mut message_random_id = int_or0(checkpoint.get("message_random_id")).map_err(conversion)?;
    if message_random_id == 0 {
        message_random_id = host.random_id();
    }
    let baseline = match checkpoint.get("baseline_message_id") {
        None | Some(Value::Null) => latest_destination_message_id(api, peer).await?,
        Some(v) => int_or0(Some(v)).map_err(conversion)?,
    };
    checkpoint.insert("stage".into(), json!("send_started"));
    checkpoint.insert("message_random_id".into(), json!(message_random_id));
    checkpoint.insert("baseline_message_id".into(), json!(baseline));
    for (k, v) in checkpoint_fields("send_started", source_oshash, entry, &name, &caption)? {
        checkpoint.insert(k, v);
    }
    plan.pending_delivery.insert(key.clone(), Value::Object(checkpoint.clone()));
    save_progress(host, plan, &["pending_delivery"]);

    let progress = std::sync::Mutex::new(UploadProgress {
        last: 0.0,
        last_sent: 0,
        last_logged_percent: -5,
        completion_logged: false,
        meter: {
            let _started = PrefetchHost::now(host);
            crate::transfer::RollingTransferProgress::new(10.0, 2.0, PrefetchHost::now(host))
        },
    });
    let on_progress = |sent: i64, size: i64| upload_progress(host, &progress, &name, i, total, sent, size);
    let on_status = |message: &str, wait: i64| upload_status(host, &progress, &name, upload_source, i, total, message, wait);
    let send = VideoSend {
        video: &upload_video,
        contact_sheet: &delivery_sheet,
        caption: &caption,
        meta: &meta,
        file_name: &file_name,
        split_upload: plan.split_upload,
        message_random_id,
        baseline_message_id: baseline,
    };
    let sent = loop {
        match host.send_video(&send, &on_progress, &on_status).await {
            Ok(sent) => break sent,
            Err(SendFailure::Cover { message_id, error }) => {
                if message_id > 0 {
                    checkpoint.insert("stage".into(), json!("cover_verification_pending"));
                    checkpoint.insert("video_id".into(), json!(message_id));
                    checkpoint.insert("thumb_id".into(), json!(0));
                    plan.pending_delivery.insert(key.clone(), Value::Object(checkpoint.clone()));
                    save_progress(host, plan, &["pending_delivery"]);
                }
                return Err(error);
            }
            Err(SendFailure::FloodWait(seconds)) => host.sleep(seconds + 2).await?,
            Err(SendFailure::Other(e)) => return Err(e),
        }
    };
    let video_id = sent.message.id;
    if video_id == 0 {
        return Err(runtime("Telegram accepted the video but did not return a video message ID; source file was kept."));
    }
    let staged = |checkpoint: &mut Map<String, Value>, stage: &str, thumb_id: i64| -> Result<(), TransferError> {
        let fields = checkpoint_fields(stage, source_oshash, entry, &name, &caption)?;
        checkpoint.insert("stage".into(), json!(stage));
        checkpoint.insert("video_id".into(), json!(video_id));
        checkpoint.insert("thumb_id".into(), json!(thumb_id));
        for (k, v) in fields.into_iter().skip(1) {
            checkpoint.insert(k, v);
        }
        if let Some(split) = &sent.split {
            checkpoint.insert("split_delivery".into(), split.clone());
        }
        Ok(())
    };
    staged(&mut checkpoint, "video_sent", 0)?;
    plan.pending_delivery.insert(key.clone(), Value::Object(checkpoint.clone()));
    save_progress(host, plan, &["pending_delivery"]);
    let stem = video.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let thumb_id =
        publish_checkpointed_contact_sheet(api, host, peer, &delivery_sheet, &format!("{stem}.jpg"), &key, &checkpoint, &mut plan.pending_delivery, &mut plan.state).await?;
    if thumb_id == 0 {
        return Err(runtime("Upload completed but Telegram did not return both video and thumbnail message IDs; source file was kept."));
    }
    staged(&mut checkpoint, "pair_sent", thumb_id)?;
    plan.pending_delivery.insert(key.clone(), Value::Object(checkpoint.clone()));
    save_progress(host, plan, &["pending_delivery"]);
    let (verified, why) = match &sent.split {
        Some(split) => {
            let (mut ok, mut why) = host.verify_split(split).await?;
            if ok && host.get_message(thumb_id).await?.is_none() {
                (ok, why) = (false, "The split upload contact sheet is missing".into());
            }
            (ok, why)
        }
        None => host.verify_delivery(video_id, thumb_id, &name).await?,
    };
    if !verified {
        return Err(runtime(format!("Destination verification failed: {why}; source file was kept.")));
    }
    let entry_value = Value::Object(entry.clone());
    let commit = LocalCommit {
        destination: &plan.destination,
        destination_channel: &plan.dest_id,
        source_path: video,
        upload_path: Some(&upload_video),
        prepared_media_id: first_int(&[(entry, "media_id")])?,
        source_message_id: first_int(&[(entry, "media_message_id")])?,
        source_oshash: source_oshash.unwrap_or(""),
        video_id,
        thumb_id,
        video_meta: &meta,
        caption: &caption,
        manifest_entry: Some(&entry_value),
        representative_path: Some(&delivery_rep),
        destination_message: Some(&sent.message),
        split_delivery: sent.split.as_ref(),
    };
    host.commit(&commit)
        .await
        .map_err(|e| runtime(format!("Verified upload could not be recorded in delivery history and Library: {}", reason_of(&e))))?;
    plan.uploaded.insert(key.clone());
    if let Some(h) = source_oshash {
        plan.uploaded_hashes.insert(py_strip(h).to_lowercase());
    }
    plan.pending_delivery.shift_remove(&key);
    plan.failed.shift_remove(&key);
    save_progress(host, plan, &["uploaded", "uploaded_hashes", "pending_delivery", "failed"]);
    let cleaned =
        host.cleanup_delivery_artifacts(video)
            .and_then(|()| if resolved(&upload_video) != resolved(video) { host.cleanup_generated_snapshots(&upload_video) } else { Ok(()) });
    if let Err(e) = cleaned {
        CatalogueHost::log_event(
            host,
            &format!("Upload Local Files: verified delivery but auxiliary-file cleanup was incomplete for {name}: {}", reason_full(&e)),
            "WARN",
            "",
            Value::Null,
        );
    }
    let done = format!("Upload Local Files: verified destination for {name}; source deleted.");
    let failed = format!("Upload Local Files: destination verified but source could not be deleted; source kept: {}", video.display());
    let kept = format!("Upload Local Files: verified destination for {name}; source retained by setting.");
    remove_source(host, plan, video, [(&done, "INFO"), (&failed, "WARN"), (&kept, "INFO")]).await;
    Ok(())
}

/// `f"{type(e).__name__}: {e}"`
fn reason_full(e: &TransferError) -> String {
    format!("{}: {}", e.class, e.text)
}

/// `_upload_progress(sent, size)`: Telegram's progress of one upload, shown about 4 times a second (and at its last part), its
/// telemetry noted, every 5% logged as activity and its completion logged once.
fn upload_progress<H: SendHost>(host: &H, progress: &std::sync::Mutex<UploadProgress>, name: &str, i: usize, total: usize, sent: i64, size: i64) {
    let mut p = progress.lock().unwrap_or_else(|e| e.into_inner());
    let now = PrefetchHost::now(host);
    let pct = if size != 0 { 100.0 * sent as f64 / size as f64 } else { 0.0 };
    let is_final = size != 0 && sent >= size;
    let sample = p.meter.update(sent, size, now);
    let rate = sample.rate_mib_per_second().unwrap_or(0.0);
    if !is_final && now - p.last < 0.25 {
        return;
    }
    p.last = now;
    p.last_sent = sent;
    host.telemetry(
        json!({"stage": "Uploading local file", "current_item": name, "file_name": name, "direction": "upload", "bytes_done": sent,
               "bytes_total": size, "rate_bytes_per_second": sample.rate_bytes_per_second, "eta_seconds": sample.eta_seconds,
               "transfer_state": if sample.rate_bytes_per_second.is_some() { "active" } else { "warming_up" }}),
        if is_final { 0.25 } else { 1.0 },
    );
    let op = match host.requested() {
        Some("Cancel") => format!("Cancel requested — stopping {name}"),
        Some(asked) => format!("{asked} requested — finishing {name}"),
        None => format!("Uploading {name} ({pct:.0}%) · {rate:.1} MB/s · ETA {}", sample.eta_label()),
    };
    let moved = if size != 0 { sent as f64 / size as f64 } else { 0.0 };
    CatalogueHost::report(host, i as i64, total as i64, name, &op, Some(share(i as f64 + moved, total as i64)), false);
    let percent = pct as i64;
    if is_final || (size != 0 && percent >= p.last_logged_percent + 5) {
        p.last_logged_percent = percent;
        CatalogueHost::activity(
            host,
            &format!("Local upload {percent}% · {}/{} bytes · {name}", thousands_i(sent), thousands_i(size)),
            &format!("Local Upload · {name} · {percent}%"),
            &format!("{name} · {percent}%"),
            "local_upload.video_upload_progress",
            json!({"filename": name, "percent": percent, "bytes_sent": sent, "bytes_total": size, "bytes_remaining": (size - sent).max(0),
                   "rate_mib_per_second": crate::transfer::py_round(rate, 2), "eta_seconds": sample.eta_seconds, "file_index": i, "file_count": total}),
        );
    }
    if is_final && !p.completion_logged {
        p.completion_logged = true;
        let finished = p.meter.finish(Some(sent), Some(size), PrefetchHost::now(host));
        let elapsed = finished.elapsed_seconds.max(0.001);
        let average = finished.average_mib_per_second;
        let message = format!("Local upload complete: {name} — {} in {elapsed:.0} s ({average:.1} MB/s)", crate::transfer::format_size(size as f64));
        let details = json!({"filename": name, "bytes_total": size, "elapsed_seconds": crate::transfer::py_round(elapsed, 2),
                             "average_rate_mib_per_second": crate::transfer::py_round(average, 2)});
        CatalogueHost::log_event(host, &message, "SUCCESS", "local_upload.video_upload_complete", details.clone());
        host.telemetry(
            json!({"stage": "Upload complete", "current_item": name, "file_name": name, "direction": "upload",
                   "bytes_done": if size != 0 { size } else { sent }, "bytes_total": size, "rate_bytes_per_second": null, "eta_seconds": null,
                   "transfer_state": "complete"}),
            0.25,
        );
        CatalogueHost::activity(host, &message, &format!("Local Upload · {name} · complete"), &format!("{name} · complete"), "local_upload.video_upload_complete", details);
    }
}

/// `_upload_status(message, wait_seconds)`: a status of the send (a wait Telegram asked for is a warning).
#[allow(clippy::too_many_arguments)]
fn upload_status<H: SendHost>(host: &H, progress: &std::sync::Mutex<UploadProgress>, name: &str, upload_source: &Path, i: usize, total: usize, message: &str, wait: i64) {
    let (event, level) = if wait > 0 { ("local_upload.upload_wait", "WARN") } else { ("local_upload.transfer_status", "INFO") };
    let item = format!("{name} · {message}");
    host.report_status(i as i64, total as i64, &item, message);
    let last_sent = progress.lock().unwrap_or_else(|e| e.into_inner()).last_sent;
    let size = || fs::metadata(upload_source).map(|m| m.len() as i64).unwrap_or(0);
    host.telemetry(
        json!({"stage": "Uploading local file", "current_item": name, "file_name": name, "direction": "upload", "bytes_done": last_sent,
               "bytes_total": size(), "rate_bytes_per_second": null, "eta_seconds": null,
               "transfer_state": if wait > 0 { "paused" } else { "active" }}),
        0.25,
    );
    host.activity_at(message, message, &item, level, event, json!({"filename": name, "wait_seconds": wait, "bytes_sent": last_sent, "bytes_total": size()}));
    CatalogueHost::log_event(host, message, level, event, Value::Null);
}

/// Python's `f"{n:,}"`
fn thousands_i(n: i64) -> String {
    if n < 0 {
        format!("-{}", thousands(n.unsigned_abs() as usize))
    } else {
        thousands(n as usize)
    }
}

/// `str(manifest_entry.get(k) or pending.get(k) or "")`
fn entry_or_pending(entry: &Map<String, Value>, pending: &Map<String, Value>, k: &str) -> String {
    entry.get(k).filter(|v| py_truthy(v)).or_else(|| pending.get(k).filter(|v| py_truthy(v))).map(py_str).unwrap_or_default()
}

/// `str(pending.get(k) or "")`
fn pending_text(pending: &Map<String, Value>, k: &str) -> String {
    pending.get(k).filter(|v| py_truthy(v)).map(py_str).unwrap_or_default()
}

/// A recovered delivery recorded as verified: the file, its content hash, its checkpoint cleared and its failure forgotten.
fn record_recovered<H: SendHost>(host: &H, plan: &mut UploadPlan, key: &str, oshash: &str) {
    plan.uploaded.insert(key.to_string());
    if !oshash.is_empty() {
        plan.uploaded_hashes.insert(oshash.to_string());
    }
    plan.pending_delivery.shift_remove(key);
    plan.failed.shift_remove(key);
    save_progress(host, plan, &["uploaded", "uploaded_hashes", "pending_delivery", "failed"]);
}

/// `"source deleted." / "source retained by setting." / "source could not be deleted."` and its level, after the source's removal.
async fn removal_note<H: SendHost>(host: &H, plan: &UploadPlan, video: &Path) -> (&'static str, &'static str) {
    let deleted = if plan.delete_local_after_delivery { host.delete_source(video).await } else { false };
    if deleted {
        ("source deleted.", "INFO")
    } else if !plan.delete_local_after_delivery {
        ("source retained by setting.", "INFO")
    } else {
        ("source could not be deleted.", "WARN")
    }
}

/// The recovery of a split delivery a crash interrupted (`run`): its volumes are checked again, its primary volume and its contact
/// sheet found (the sheet published again when missing; it must follow every volume), and the delivery recorded, without uploading
/// a volume again. Anything that does not verify keeps the source and checkpoint and stops the job.
async fn recover_split_delivery<T: TelegramApi, H: SendHost>(
    api: &T,
    host: &H,
    plan: &mut UploadPlan,
    video: &Path,
    mut pending: Map<String, Value>,
    entry: &Map<String, Value>,
) -> Result<(), TransferError> {
    let key = video.to_string_lossy().into_owned();
    let name = name_of(video);
    let split = pending.get("split_delivery").cloned().unwrap_or(json!({}));
    let attempt: Result<(), TransferError> = async {
        let (valid, reason) = host.verify_split(&split).await?;
        if !valid {
            if crate::delivery_pipeline::split_verification_is_definite_failure(&reason) {
                let group = split.get("group_id").filter(|v| py_truthy(v)).map(py_str).unwrap_or_default();
                let _ = host.finalize_split_group(&group, "INCOMPLETE");
            }
            return Err(runtime(format!("Saved split-volume sequence is not currently verifiable: {reason}")));
        }
        let primary_id = int_or0(pending.get("video_id")).map_err(conversion)?;
        let Some(primary) = host.get_message(primary_id).await? else {
            return Err(runtime("The primary split volume disappeared during recovery"));
        };
        let recover_hash = Some(py_strip(&pending_text(&pending, "oshash")).to_string()).filter(|h| !h.is_empty());
        let recover_meta = Value::Object(dict_or_empty(entry.get("probe"))?);
        let meta_arg = if py_truthy(&recover_meta) { recover_meta.clone() } else { Value::Null };
        let (rep, sheet) = host.delivery_assets(video, recover_hash.as_deref(), &meta_arg, None).await?;
        let mut thumb_id = int_or0(pending.get("thumb_id")).map_err(conversion)?;
        let found = if thumb_id != 0 { host.get_message(thumb_id).await? } else { None };
        if found.is_none() {
            let stem = video.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let peer = plan.destination.peer;
            thumb_id = publish_checkpointed_contact_sheet(api, host, peer, &sheet, &format!("{stem}.jpg"), &key, &pending, &mut plan.pending_delivery, &mut plan.state).await?;
        }
        if thumb_id == 0 || host.get_message(thumb_id).await?.is_none() {
            return Err(runtime("Telegram split-upload contact sheet could not be verified during recovery"));
        }
        let parts = split.get("parts").map(|p| py_iter(p).map_err(|e| TransferError::new("TypeError", e))).transpose()?.unwrap_or_default();
        let mut last = None;
        for part in &parts {
            let id = int_or0(part.get("message_id")).map_err(conversion)?;
            last = Some(last.map_or(id, |m: i64| m.max(id)));
        }
        let Some(last) = last else { return Err(TransferError::new("ValueError", "max() arg is an empty sequence")) };
        if thumb_id <= last {
            return Err(runtime("Recovered contact sheet must follow all split volumes"));
        }
        let caption = entry_or_pending(entry, &pending, "caption");
        for (k, v) in [
            ("stage", json!("pair_sent")),
            ("video_id", json!(primary_id)),
            ("thumb_id", json!(thumb_id)),
            ("split_delivery", split.clone()),
            ("filename", json!(name)),
            ("caption", json!(caption)),
        ] {
            pending.insert(k.into(), v);
        }
        plan.pending_delivery.insert(key.clone(), Value::Object(pending.clone()));
        save_progress(host, plan, &["pending_delivery"]);
        let oshash = py_strip(&pending_text(&pending, "oshash")).to_lowercase();
        let entry_value = Value::Object(entry.clone());
        let commit = LocalCommit {
            destination: &plan.destination,
            destination_channel: &plan.dest_id,
            source_path: video,
            upload_path: None,
            prepared_media_id: first_int(&[(entry, "media_id"), (&pending, "media_id")])?,
            source_message_id: first_int(&[(entry, "media_message_id"), (&pending, "source_message_id")])?,
            source_oshash: &oshash,
            video_id: primary_id,
            thumb_id,
            video_meta: &recover_meta,
            caption: &caption,
            manifest_entry: Some(&entry_value),
            representative_path: Some(&rep),
            destination_message: Some(&primary),
            split_delivery: Some(&split),
        };
        host.commit(&commit).await?;
        record_recovered(host, plan, &key, &oshash);
        let (note, level) = removal_note(host, plan, video).await;
        CatalogueHost::log_event(host, &format!("Upload Local Files: recovered verified split upload for {name}; {note}"), level, "", Value::Null);
        let _ = host.cleanup_delivery_artifacts(video);
        Ok(())
    }
    .await;
    if let Err(e) = attempt {
        plan.failed.insert(key.clone(), json!(format!("Split upload recovery pending: {}", reason_full(&e))));
        save_progress(host, plan, &["failed", "pending_delivery"]);
        CatalogueHost::log_event(
            host,
            &format!("Upload Local Files: could not safely recover split delivery for {name}; retaining its local source and checkpoint: {}", reason_full(&e)),
            "WARN",
            "",
            Value::Null,
        );
        return Err(runtime(format!(
            "Split upload for {name} has a saved Telegram checkpoint but could not be verified. Its source and checkpoint were retained to avoid duplicate delivery. Check the destination channel and retry."
        )));
    }
    Ok(())
}

/// The recovery of a delivery a crash interrupted after Telegram took its video (`run`'s two-phase recovery): a saved pair has its
/// cover repaired and is verified; a video without its contact sheet has the sheet published and the pair verified; either is then
/// recorded without sending the video again (`true`). A saved message that is not a video, or a recovery that fails before anything
/// on Telegram is known, lets the file be sent again (`false`); one whose state on Telegram is uncertain, or that verified but could
/// not be recorded, keeps the source and checkpoint and stops the job.
async fn recover_pair_delivery<T: TelegramApi, H: SendHost>(
    api: &T,
    host: &H,
    plan: &mut UploadPlan,
    i: usize,
    video: &Path,
    pending: Map<String, Value>,
    entry: &Map<String, Value>,
) -> Result<bool, TransferError> {
    let key = video.to_string_lossy().into_owned();
    let name = name_of(video);
    let total = plan.total;
    let mut verified = false;
    let mut uncertain = true;
    let attempt: Result<bool, TransferError> = async {
        let video_id = int_or0(pending.get("video_id")).map_err(conversion)?;
        let thumb_id = int_or0(pending.get("thumb_id")).map_err(conversion)?;
        let recover_hash = Some(py_strip(&pending_text(&pending, "oshash")).to_string()).filter(|h| !h.is_empty());
        let recover_meta = Value::Object(dict_or_empty(entry.get("probe"))?);
        let meta_arg = if py_truthy(&recover_meta) { recover_meta.clone() } else { Value::Null };
        let caption = entry_or_pending(entry, &pending, "caption");
        let oshash = py_strip(&pending_text(&pending, "oshash")).to_lowercase();
        let entry_value = Value::Object(entry.clone());
        if video_id != 0 && thumb_id != 0 {
            let (_rep, sheet) = host.delivery_assets(video, recover_hash.as_deref(), &meta_arg, None).await?;
            let cover = fs::read(&sheet).map_err(|e| missing_error(e, &sheet))?;
            host.ensure_cover(video_id, &cover).await?;
            let (ok, why) = host.verify_pair(video_id, thumb_id, &name).await?;
            if !ok {
                return Err(runtime(format!("Existing Telegram pair is not yet verifiable ({why}); keeping its recovery checkpoint to avoid a duplicate.")));
            }
            uncertain = false;
            verified = true;
            let commit = LocalCommit {
                destination: &plan.destination,
                destination_channel: &plan.dest_id,
                source_path: video,
                upload_path: None,
                prepared_media_id: first_int(&[(entry, "media_id"), (&pending, "media_id")])?,
                source_message_id: first_int(&[(entry, "media_message_id"), (&pending, "source_message_id")])?,
                source_oshash: &oshash,
                video_id,
                thumb_id,
                video_meta: &recover_meta,
                caption: &caption,
                manifest_entry: Some(&entry_value),
                representative_path: None,
                destination_message: None,
                split_delivery: None,
            };
            host.commit(&commit).await?;
            record_recovered(host, plan, &key, &oshash);
            let (note, level) = removal_note(host, plan, video).await;
            CatalogueHost::log_event(host, &format!("Upload Local Files: recovered verified upload for {name}; {note}"), level, "", Value::Null);
            return Ok(true);
        }
        if video_id == 0 {
            return Ok(false);
        }
        let remote = host.get_message(video_id).await?;
        let Some(remote) = remote.filter(crate::cover::is_video_message) else {
            uncertain = false;
            CatalogueHost::log_event(host, &format!("Upload Local Files: pending video message {video_id} was not found as a video; it can be retried."), "WARN", "", Value::Null);
            return Ok(false);
        };
        CatalogueHost::report(
            host,
            i as i64,
            total as i64,
            &name,
            &format!("Preparing 36-frame Telegram contact sheet: {name}"),
            Some(share(i as f64, total as i64)),
            true,
        );
        let (rep, sheet) = host.delivery_assets(video, recover_hash.as_deref(), &meta_arg, None).await?;
        if fs::metadata(&sheet).map(|m| m.len() == 0).unwrap_or(true) {
            return Err(runtime("Could not prepare recovery contact sheet"));
        }
        let cover = fs::read(&sheet).map_err(|e| missing_error(e, &sheet))?;
        host.ensure_cover(video_id, &cover).await?;
        let stem = video.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let peer = plan.destination.peer;
        let thumb_id = publish_checkpointed_contact_sheet(api, host, peer, &sheet, &format!("{stem}.jpg"), &key, &pending, &mut plan.pending_delivery, &mut plan.state).await?;
        if thumb_id == 0 {
            return Err(runtime("Telegram did not return a thumbnail message ID during recovery"));
        }
        let thumbnail_source = Some(pending_text(&pending, "thumbnail_source")).filter(|s| !s.is_empty()).unwrap_or_else(|| "recovered".into());
        let record = json!({
            "video_id": video_id, "thumb_id": thumb_id, "oshash": pending_text(&pending, "oshash"), "thumbnail_source": thumbnail_source,
            "media_id": first_int(&[(entry, "media_id"), (&pending, "media_id")])?,
            "source_message_id": first_int(&[(entry, "media_message_id"), (&pending, "source_message_id")])?,
            "filename": name, "caption": caption,
        });
        plan.pending_delivery.insert(key.clone(), record);
        save_progress(host, plan, &["pending_delivery"]);
        let (ok, why) = host.verify_pair(video_id, thumb_id, &name).await?;
        if !ok {
            return Err(runtime(format!("Recovered video exists but destination verification failed: {why}")));
        }
        uncertain = false;
        verified = true;
        let commit = LocalCommit {
            destination: &plan.destination,
            destination_channel: &plan.dest_id,
            source_path: video,
            upload_path: None,
            prepared_media_id: first_int(&[(entry, "media_id"), (&pending, "media_id")])?,
            source_message_id: first_int(&[(entry, "media_message_id"), (&pending, "source_message_id")])?,
            source_oshash: &oshash,
            video_id,
            thumb_id,
            video_meta: &recover_meta,
            caption: &caption,
            manifest_entry: Some(&entry_value),
            representative_path: Some(&rep),
            destination_message: Some(&remote),
            split_delivery: None,
        };
        host.commit(&commit).await?;
        record_recovered(host, plan, &key, &oshash);
        let (note, level) = removal_note(host, plan, video).await;
        CatalogueHost::log_event(host, &format!("Upload Local Files: recovered previously sent video {name}; {note}"), level, "", Value::Null);
        Ok(true)
    }
    .await;
    match attempt {
        Ok(done) => Ok(done),
        Err(e) if verified => {
            plan.failed.insert(key.clone(), json!(format!("Verified Telegram delivery is awaiting Library registration: {}", reason_full(&e))));
            save_progress(host, plan, &["failed", "pending_delivery"]);
            CatalogueHost::log_event(
                host,
                &format!(
                    "Upload Local Files: {name} exists and verifies on Telegram, but Library/ledger registration did not finish; keeping its pending checkpoint and local source for safe retry: {}",
                    reason_full(&e)
                ),
                "ERROR",
                "",
                Value::Null,
            );
            Err(runtime(format!(
                "{name} is already on Telegram and verified, but Archive X registration is pending. The local source and recovery checkpoint were kept; retry this job to finish registration."
            )))
        }
        Err(e) if uncertain => {
            plan.failed.insert(key.clone(), json!(format!("Telegram delivery status is uncertain: {}", reason_full(&e))));
            save_progress(host, plan, &["failed", "pending_delivery"]);
            CatalogueHost::log_event(
                host,
                &format!(
                    "Upload Local Files: could not safely reconcile pending Telegram delivery for {name}; keeping the checkpoint and source rather than risking a duplicate: {}",
                    reason_full(&e)
                ),
                "WARN",
                "",
                Value::Null,
            );
            Err(runtime(format!(
                "Could not verify the existing Telegram post for {name}; the local source and recovery checkpoint were kept to avoid uploading a duplicate. Retry after the connection recovers."
            )))
        }
        Err(e) => {
            CatalogueHost::log_event(
                host,
                &format!("Upload Local Files: pending delivery recovery failed for {name}: {}; retrying upload.", reason_full(&e)),
                "WARN",
                "",
                Value::Null,
            );
            Ok(false)
        }
    }
}
