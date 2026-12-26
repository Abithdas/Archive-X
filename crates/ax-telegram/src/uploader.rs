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

use ax_config::pyfmt::{py_repr_str, py_truthy, py_type_name};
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
    let absolute = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().map(|d| d.join(path)).unwrap_or_else(|_| path.to_path_buf()) };
    let resolved = crate::local_videos::realpath(&absolute);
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
        Some(code) if cfg!(windows) => format!("[WinError {code}] {reason}: {target}"),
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
pub async fn delete_verified_source_file<P: Pause>(path: &Path, log: Option<&LogFn<'_>>, attempts: i64, delay: f64, pause: &P, token: &dyn Fn() -> String) -> bool {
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
