//! The preparation of a local folder's videos (`engines/local_videos.py`: `file_of`, `probe`, `_frame`, `build_snapshots`, `workers_for`,
//! `_prepare_one`, `process`, `running_work`, `progress`): each video probed once, and its 36 playback snapshots made, so the Library can
//! show it. [`seed`] (`engines/local_upload_bridge.py`) then puts a prepared video's frames where the upload job looks for them.
//!
//! The programs (FFprobe, FFmpeg) and the parts of Phase 5 this needs (the sprite and saved preview result, `ensure_local_preview_assets_sync`;
//! the card picture, `_store_thumb_sync`) are the [`PrepareHost`]'s. FFprobe's answer is read as `media_tools.summarize_probe` reads it.
//!
//! Python prepares a folder's videos on up to four threads; here they are prepared one after another on the one connection (the count of
//! workers is still reported). [`PrepareBoard`] is Python's module state: one run per folder at a time, and each folder's progress.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use ax_config::pyfmt::{py_truthy, py_type_name};
use ax_db::resource_state::{self, States};
use ax_db::rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

use crate::local_videos::{resolution_category, source_id_of};
use crate::split::{py_float, py_int, py_str};

/// `preview_prefetch.FRAME_COUNT`
pub const FRAME_COUNT: usize = 36;
/// `preview_prefetch.REPRESENTATIVE_FRAME_INDEX`: the frame shown on the video's card.
pub const REPRESENTATIVE_FRAME_INDEX: usize = 2;
/// `preview_prefetch.MIN_FRAME_BYTES`: a frame file this small is no frame.
pub const MIN_FRAME_BYTES: u64 = 256;
/// `FRAME_WIDTH`: as wide as the upload pipeline asks of reusable frames (or the video's own width when that is less).
pub const FRAME_WIDTH: i64 = 960;

/// What preparing a folder's videos asks of the app.
pub trait PrepareHost: Sync {
    /// `media_tools.find_ffmpeg()`
    fn ffmpeg(&self) -> Option<String>;
    /// `media_tools.find_ffprobe()`
    fn ffprobe(&self) -> Option<String>;
    /// `subprocess.run(cmd, capture_output=True, timeout=...)`: the exit code and what it wrote, `None` when it could not run or timed out.
    fn run(&self, cmd: &[String], timeout: f64) -> Option<(i32, Vec<u8>)>;
    /// The player cache, under which the snapshot folders lie (`config.PLAYER_CACHE_DIR`).
    fn player_cache(&self) -> PathBuf;
    /// `preview_prefetch.ensure_local_preview_assets_sync(db, channel, message)`: the sprite and the saved preview result.
    fn ensure_preview_assets(&self, channel: i64, message_id: i64) -> bool;
    /// `thumbnail_cache._store_thumb_sync(db, channel, message, None, "image/jpeg", 0, 0, picture, "playback-snapshot")`
    fn store_thumb(&self, channel: i64, message_id: i64, picture: &[u8]);
    /// `config.now_iso()`
    fn now_iso(&self) -> String;
    /// `time.time()`
    fn time(&self) -> f64;
    /// `db.setting("local_prepare_workers")`
    fn workers_setting(&self) -> Option<Value>;
}

/// A step that raised in Python: its class and text.
#[derive(Debug, Clone, PartialEq)]
pub struct PrepareError {
    pub class: String,
    pub text: String,
}

impl PrepareError {
    fn new(class: &str, text: impl Into<String>) -> Self {
        Self { class: class.into(), text: text.into() }
    }
}

impl From<ax_db::rusqlite::Error> for PrepareError {
    fn from(e: ax_db::rusqlite::Error) -> Self {
        Self::new("OperationalError", e.to_string())
    }
}

/// `os.path.normpath(os.path.abspath(p))`: absolute against the working folder, `.` and `..` taken out by their text.
fn abspath(p: &Path) -> PathBuf {
    let joined = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) };
    let mut out: Vec<Component> = Vec::new();
    for c in joined.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.last(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            other => out.push(other),
        }
    }
    out.iter().collect()
}

/// `os.path.relpath(path, start)`
pub fn relpath(path: &Path, start: &Path) -> PathBuf {
    let (p, s) = (abspath(path), abspath(start));
    let (pc, sc): (Vec<Component>, Vec<Component>) = (p.components().collect(), s.components().collect());
    let common = pc.iter().zip(&sc).take_while(|(a, b)| a == b).count();
    let mut out = PathBuf::new();
    for _ in common..sc.len() {
        out.push("..");
    }
    for c in &pc[common..] {
        out.push(c.as_os_str());
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// `local_scanner.root_of(db, channel)`: the folder of a local channel.
pub fn root_of(conn: &Connection, channel: &str) -> Result<Option<PathBuf>, PrepareError> {
    let Some(sid) = source_id_of(channel) else { return Ok(None) };
    let row: Option<String> = conn.query_row("SELECT path FROM local_sources WHERE id=?", [sid], |r| r.get(0)).optional()?;
    Ok(row.map(PathBuf::from))
}

/// `file_of(db, channel, message_id)`: the file behind a local video, only when its folder still holds it.
pub fn file_of(conn: &Connection, channel: &str, message_id: i64) -> Result<Option<PathBuf>, PrepareError> {
    let row: Option<String> = conn
        .query_row("SELECT path FROM local_video_files WHERE channel_id=? AND message_id=?", params![channel, message_id], |r| r.get(0))
        .optional()?;
    let Some(path) = row else { return Ok(None) };
    let Some(root) = root_of(conn, channel)? else { return Ok(None) };
    let found = ax_core::safe_paths::inside(&root, [relpath(Path::new(&path), &root)]).ok();
    Ok(found.filter(|f| f.is_file()))
}

/// `preview_prefetch.frame_times(duration)`: when the 36 snapshots are taken, from 2 % to 98 % of the video.
pub fn frame_times(duration: f64) -> Vec<f64> {
    let d = duration.max(0.0);
    if d <= 0.0 {
        return Vec::new();
    }
    (0..FRAME_COUNT).map(|i| d * (0.02 + 0.96 * i as f64 / (FRAME_COUNT - 1) as f64)).collect()
}

/// `round(x, 3)`
fn round3(x: f64) -> f64 {
    format!("{x:.3}").parse().unwrap_or(x)
}

/// `str(value)`, as Python shows it (`None`, `True`, a number).
fn shown(v: &Value) -> String {
    py_str(v)
}

/// `int(value or 0)`, Python's error when it does not convert.
fn int_or0(v: Option<&Value>) -> Result<i64, PrepareError> {
    match v {
        Some(v) if py_truthy(v) => match v {
            Value::Array(_) | Value::Object(_) => {
                Err(PrepareError::new("TypeError", format!("int() argument must be a string, a bytes-like object or a real number, not '{}'", py_type_name(v))))
            }
            _ => py_int(v).ok_or_else(|| PrepareError::new("ValueError", format!("invalid literal for int() with base 10: {}", ax_config::pyfmt::py_repr_str(&shown(v))))),
        },
        _ => Ok(0),
    }
}

/// `str(value).isdigit()` (ASCII digits).
fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_digit())
}

/// `x.get(key)` of a value that must be a dict (or `{}` when it is falsy).
fn obj<'a>(v: Option<&'a Value>, empty: &'a Map<String, Value>) -> Result<&'a Map<String, Value>, PrepareError> {
    match v {
        Some(Value::Object(m)) => Ok(m),
        Some(v) if py_truthy(v) => Err(PrepareError::new("AttributeError", format!("'{}' object has no attribute 'get'", py_type_name(v)))),
        _ => Ok(empty),
    }
}

/// `value or ""`
fn or_empty(v: Option<&Value>) -> Value {
    v.filter(|v| py_truthy(v)).cloned().unwrap_or(json!(""))
}

/// `media_tools.summarize_probe(raw)`: FFprobe's JSON read as the duration, the container, the first video stream (not a cover picture)
/// and the first audio stream. `now` is `time.time()`.
pub fn summarize_probe(raw: &Value, now: f64) -> Result<Value, PrepareError> {
    let empty = Map::new();
    let Value::Object(raw) = raw else { return Err(PrepareError::new("AttributeError", format!("'{}' object has no attribute 'get'", py_type_name(raw)))) };
    let fmt = obj(raw.get("format"), &empty)?;
    let mut v: Option<&Map<String, Value>> = None;
    let mut a: Option<&Map<String, Value>> = None;
    let no_get = |t: &str| PrepareError::new("AttributeError", format!("'{t}' object has no attribute 'get'"));
    let streams: Vec<&Value> = match raw.get("streams") {
        Some(Value::Array(items)) => items.iter().collect(),
        // a dict gives its keys and a text its letters: texts either way
        Some(Value::Object(m)) if !m.is_empty() => return Err(no_get("str")),
        Some(Value::String(t)) if !t.is_empty() => return Err(no_get("str")),
        Some(s) if py_truthy(s) => return Err(PrepareError::new("TypeError", format!("'{}' object is not iterable", py_type_name(s)))),
        _ => Vec::new(),
    };
    for s in streams {
        let Value::Object(s) = s else { return Err(no_get(py_type_name(s))) };
        let kind = s.get("codec_type");
        if kind == Some(&json!("video")) && v.is_none() {
            let disposition = obj(s.get("disposition"), &empty)?;
            if !disposition.get("attached_pic").is_some_and(py_truthy) {
                v = Some(s);
                continue;
            }
        }
        if kind == Some(&json!("audio")) && a.is_none() {
            a = Some(s);
        }
    }
    let v = v.unwrap_or(&empty);
    let a = a.unwrap_or(&empty);
    let first = |m: &Map<String, Value>, k: &str| m.get(k).filter(|x| py_truthy(x)).cloned();
    let duration = match first(fmt, "duration").or_else(|| first(v, "duration")) {
        Some(Value::Array(_) | Value::Object(_)) => 0.0,
        Some(x) => py_float(&x).unwrap_or(0.0),
        None => 0.0,
    };
    let rate = first(v, "avg_frame_rate").map(|x| shown(&x)).unwrap_or_else(|| "0/1".into());
    let fps = match rate.split('/').collect::<Vec<_>>().as_slice() {
        [num, den] => match (py_float(&json!(num)), py_float(&json!(den))) {
            (Some(n), Some(d)) if d != 0.0 => n / d,
            (Some(_), Some(_)) => 0.0,
            _ => 0.0,
        },
        _ => 0.0,
    };
    let bit_rate_text = first(fmt, "bit_rate").map(|x| shown(&x)).unwrap_or_default();
    let bit_rate = if is_digits(&bit_rate_text) { int_or0(fmt.get("bit_rate"))? } else { 0 };
    let level_text = first(v, "level").map(|x| shown(&x)).unwrap_or_default();
    let vlevel = if is_digits(level_text.trim_start_matches('-')) { int_or0(v.get("level"))? } else { 0 };
    Ok(json!({
        "duration": round3(duration),
        "format": or_empty(fmt.get("format_name")),
        "bit_rate": bit_rate,
        "vcodec": or_empty(v.get("codec_name")),
        "vprofile": or_empty(v.get("profile")),
        "vlevel": vlevel,
        "pix_fmt": or_empty(v.get("pix_fmt")),
        "width": int_or0(v.get("width"))?,
        "height": int_or0(v.get("height"))?,
        "fps": round3(fps),
        "acodec": or_empty(a.get("codec_name")),
        "aprofile": or_empty(a.get("profile")),
        "achannels": int_or0(a.get("channels"))?,
        "probed_at": now as i64,
    }))
}

/// `probe(path)`: FFprobe's summary of a file, `{}` when there is no FFprobe or it fails.
pub fn probe<H: PrepareHost>(host: &H, path: &Path) -> Result<Value, PrepareError> {
    let Some(ffprobe) = host.ffprobe() else { return Ok(json!({})) };
    let cmd: Vec<String> = [ffprobe.as_str(), "-v", "error", "-print_format", "json", "-show_format", "-show_streams", &path.to_string_lossy()]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let Some((code, stdout)) = host.run(&cmd, 60.0) else { return Ok(json!({})) };
    if code != 0 {
        return Ok(json!({}));
    }
    let text = String::from_utf8_lossy(&stdout);
    let text = if text.is_empty() { "{}".into() } else { text };
    let Ok(raw) = serde_json::from_str::<Value>(&text) else { return Ok(json!({})) };
    match summarize_probe(&raw, host.time()) {
        // Python's `except (OSError, SubprocessError, ValueError)` around the whole probe
        Err(e) if e.class == "ValueError" => Ok(json!({})),
        other => other,
    }
}

/// The two FFmpeg commands `_frame` tries for one snapshot: seeking before the input (fast), then after it (decodes from the start, but
/// lands where it was asked, where a file with few key frames gives nothing the first way).
pub fn frame_commands(ffmpeg: &str, path: &Path, t: f64, out: &Path) -> [Vec<String>; 2] {
    let at = format!("{:.3}", t.max(0.0));
    let path = path.to_string_lossy().into_owned();
    let scale = ["-frames:v", "1", "-an", "-sn", "-vf", &format!("scale='min({FRAME_WIDTH},iw)':-2"), "-q:v", "3", &out.to_string_lossy()].map(|s| s.to_string());
    let head = |rest: &[&str]| rest.iter().map(|s| s.to_string()).chain(scale.iter().cloned()).collect::<Vec<_>>();
    [head(&[ffmpeg, "-v", "error", "-y", "-ss", &at, "-i", &path]), head(&[ffmpeg, "-v", "error", "-y", "-i", &path, "-ss", &at])]
}

/// `_frame(ffmpeg, path, t, out)`: one snapshot made now (an older file never stands in for it).
fn frame<H: PrepareHost>(host: &H, ffmpeg: &str, path: &Path, t: f64, out: &Path) -> bool {
    let _ = fs::remove_file(out);
    frame_commands(ffmpeg, path, t, out)
        .iter()
        .any(|cmd| host.run(cmd, 45.0).is_some_and(|(code, _)| code == 0 && fs::metadata(out).is_ok_and(|m| m.is_file() && m.len() > MIN_FRAME_BYTES)))
}

/// `preview_prefetch.preview_frame_path(channel, message, i)`
pub fn preview_frame_path(player_cache: &Path, channel: &str, message_id: i64, index: usize) -> Option<PathBuf> {
    ax_db::upgrade::preview_frames_path(player_cache, channel, message_id).map(|d| d.join(format!("frame_{:02}.jpg", index + 1)))
}

/// `build_snapshots(db, channel, message_id, path, duration, force=...)`: the 36 frames, the sprite and the saved result of one file, then
/// the card picture and the "ready" marks. `true` when the set is complete; `force` makes every frame again.
pub fn build_snapshots<H: PrepareHost>(conn: &Connection, host: &H, channel: &str, message_id: i64, path: &Path, duration: f64, force: bool) -> Result<bool, PrepareError> {
    let ffmpeg = host.ffmpeg();
    let times = frame_times(duration);
    let Some(ffmpeg) = ffmpeg.filter(|_| !times.is_empty()) else { return Ok(false) };
    let cid: i64 =
        py_int(&json!(channel)).ok_or_else(|| PrepareError::new("ValueError", format!("invalid literal for int() with base 10: {}", ax_config::pyfmt::py_repr_str(channel))))?;
    let cache = host.player_cache();
    let cid_text = cid.to_string();
    let folder = ax_db::upgrade::preview_frames_path(&cache, &cid_text, message_id).expect("a whole number");
    fs::create_dir_all(&folder).map_err(|e| PrepareError::new("OSError", e.to_string()))?;
    for (i, t) in times.iter().enumerate() {
        let target = preview_frame_path(&cache, &cid_text, message_id, i).expect("a whole number");
        if !force && fs::metadata(&target).is_ok_and(|m| m.is_file() && m.len() > MIN_FRAME_BYTES) {
            continue;
        }
        // a frame at the very end of a short file can come back empty; step back a little and try again
        if !(frame(host, &ffmpeg, path, *t, &target) || frame(host, &ffmpeg, path, (t - 1.0).max(0.0), &target) || frame(host, &ffmpeg, path, 0.0, &target)) {
            return Ok(false);
        }
    }
    if !host.ensure_preview_assets(cid, message_id) {
        return Ok(false);
    }
    let card = preview_frame_path(&cache, &cid_text, message_id, REPRESENTATIVE_FRAME_INDEX).expect("a whole number");
    let picture = fs::read(&card).map_err(|e| PrepareError::new(crate::photo_upload::os_error_kind(&e), e.to_string()))?;
    host.store_thumb(cid, message_id, &picture);
    let row: Option<i64> = conn
        .query_row("SELECT id FROM media WHERE source_channel=? AND source_message_id=?", params![channel, message_id], |r| r.get(0))
        .optional()?;
    if let Some(media_id) = row {
        let states = States { catalogue: Some("COMPLETE"), snapshot: Some("READY"), reason: Some("LOCAL_FOLDER_PREPARED"), ..Default::default() };
        resource_state::sync_media_state(conn, &host.now_iso(), media_id, &states).map_err(|e| PrepareError::new("OperationalError", e.to_string()))?;
    }
    Ok(true)
}

/// `workers_for(db)`: how many videos are prepared at once, 2 by default, 1 to 4 by the person's choice (`local_prepare_workers`).
pub fn workers_for(setting: Option<&Value>) -> i64 {
    match setting {
        Some(v @ (Value::Bool(_) | Value::Number(_) | Value::String(_))) if py_truthy(v) => py_int(v).map(|n| n.clamp(1, 4)).unwrap_or(2),
        Some(v) if py_truthy(v) => 2,
        _ => 2,
    }
}

/// A sqlite value of a JSON one, as Python binds it.
fn sql_value(v: &Value) -> ax_db::rusqlite::types::Value {
    use ax_db::rusqlite::types::Value as S;
    match v {
        Value::Null => S::Null,
        Value::Bool(b) => S::Integer(i64::from(*b)),
        Value::Number(n) => n.as_i64().map(S::Integer).unwrap_or_else(|| S::Real(n.as_f64().unwrap_or(0.0))),
        Value::String(s) => S::Text(s.clone()),
        other => S::Text(other.to_string()),
    }
}

/// `_prepare_one(db, channel, item)`: probe one video (once) and build its snapshots. `true` when it ended up ready.
pub fn prepare_one<H: PrepareHost>(conn: &Connection, host: &H, channel: &str, item: &Map<String, Value>) -> Result<bool, PrepareError> {
    let mid = int_or0(item.get("message_id"))?;
    let Some(path) = file_of(conn, channel, mid)? else { return Ok(false) };
    let mut info = json!({});
    if !item.get("probed").is_some_and(py_truthy) {
        info = probe(host, &path)?;
        let tx = conn.unchecked_transaction()?;
        if info.as_object().is_some_and(|m| !m.is_empty()) {
            let (w, h) = (info["width"].as_i64().unwrap_or(0), info["height"].as_i64().unwrap_or(0));
            let values = [
                sql_value(&info["duration"]),
                sql_value(&info["width"]),
                sql_value(&info["height"]),
                sql_value(&info["fps"]),
                sql_value(&info["bit_rate"]),
                sql_value(&info["vcodec"]),
                sql_value(&info["acodec"]),
                sql_value(&json!(if h > w { "portrait" } else { "landscape" })),
                sql_value(&json!(resolution_category(h))),
                sql_value(&json!(host.now_iso())),
                sql_value(&json!(channel)),
                sql_value(&json!(mid)),
            ];
            tx.execute(
                "UPDATE media SET duration=?,width=?,height=?,fps=?,bitrate=?,codec=?,audio_codec=?,orientation=?,resolution_category=?,updated_at=? WHERE source_channel=? AND source_message_id=?",
                ax_db::rusqlite::params_from_iter(values),
            )?;
        }
        let probed = if info.as_object().is_some_and(|m| !m.is_empty()) { 1 } else { 2 };
        tx.execute("UPDATE local_video_files SET probed=? WHERE channel_id=? AND message_id=?", params![probed, channel, mid])?;
        tx.commit()?;
    }
    if item.get("snapshots").is_some_and(py_truthy) {
        return Ok(true);
    }
    let row: Option<Option<f64>> = conn
        .query_row("SELECT duration FROM media WHERE source_channel=? AND source_message_id=?", params![channel, mid], |r| r.get(0))
        .optional()?;
    let from_info = info.get("duration").filter(|v| py_truthy(v)).and_then(Value::as_f64);
    let duration = from_info.or_else(|| row.flatten().filter(|d| *d != 0.0)).unwrap_or(0.0);
    // a new or changed file: whatever frames exist belong to something else
    let ok = duration > 0.0 && build_snapshots(conn, host, channel, mid, &path, duration, true)?;
    conn.execute("UPDATE local_video_files SET snapshots=? WHERE channel_id=? AND message_id=?", params![if ok { 1 } else { 2 }, channel, mid])?;
    Ok(ok)
}

/// Python's module state of the preparations: which folders run now, and each folder's progress (`_working`, `_state`).
#[derive(Default)]
pub struct PrepareBoard {
    working: Mutex<HashSet<i64>>,
    state: Mutex<HashMap<i64, Map<String, Value>>>,
}

impl PrepareBoard {
    pub fn new() -> Self {
        Self::default()
    }

    fn update(&self, sid: i64, f: impl FnOnce(&mut Map<String, Value>)) {
        let mut state = self.state.lock().unwrap();
        f(state.entry(sid).or_default());
    }

    /// `process(db, channel)`: probe every unprobed video of a folder, then build snapshots for the ones that have none. Safe to run again;
    /// a second run of a folder that is running answers its progress. A video whose preparation fails counts as failed (Python's
    /// swallowed note).
    pub fn process<H: PrepareHost>(&self, conn: &Connection, host: &H, channel: &str) -> Result<Map<String, Value>, PrepareError> {
        let sid = py_int(&json!(channel))
            .ok_or_else(|| PrepareError::new("ValueError", format!("invalid literal for int() with base 10: {}", ax_config::pyfmt::py_repr_str(channel))))?;
        {
            let mut working = self.working.lock().unwrap();
            if working.contains(&sid) {
                return Ok(self.state.lock().unwrap().get(&sid).cloned().unwrap_or_default());
            }
            working.insert(sid);
        }
        let result = self.run(conn, host, channel, sid);
        self.update(sid, |s| {
            s.insert("running".into(), json!(false));
        });
        self.working.lock().unwrap().remove(&sid);
        result
    }

    fn run<H: PrepareHost>(&self, conn: &Connection, host: &H, channel: &str, sid: i64) -> Result<Map<String, Value>, PrepareError> {
        let mut st =
            conn.prepare("SELECT channel_id,message_id,path,probed,snapshots FROM local_video_files WHERE channel_id=? AND (probed=0 OR snapshots=0) ORDER BY message_id")?;
        let todo: Vec<Map<String, Value>> = st
            .query_map([channel], |r| {
                let mut m = Map::new();
                m.insert("channel_id".into(), json!(r.get::<_, Option<String>>(0)?));
                m.insert("message_id".into(), json!(r.get::<_, Option<i64>>(1)?));
                m.insert("path".into(), json!(r.get::<_, Option<String>>(2)?));
                m.insert("probed".into(), json!(r.get::<_, Option<i64>>(3)?));
                m.insert("snapshots".into(), json!(r.get::<_, Option<i64>>(4)?));
                Ok(m)
            })?
            .collect::<Result<_, _>>()?;
        drop(st);
        let workers = workers_for(host.workers_setting().as_ref());
        let fresh: Map<String, Value> =
            [("running", json!(true)), ("total", json!(todo.len())), ("done", json!(0)), ("failed", json!(0)), ("workers", json!(workers)), ("started", json!(host.time()))]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect();
        self.state.lock().unwrap().insert(sid, fresh);
        for item in &todo {
            let ok = prepare_one(conn, host, channel, item).unwrap_or(false);
            self.update(sid, |s| {
                let done = s.get("done").and_then(Value::as_i64).unwrap_or(0) + 1;
                s.insert("done".into(), json!(done));
                if !ok {
                    let failed = s.get("failed").and_then(Value::as_i64).unwrap_or(0) + 1;
                    s.insert("failed".into(), json!(failed));
                }
            });
        }
        Ok(self.state.lock().unwrap().get(&sid).cloned().unwrap_or_default())
    }

    /// `running_work()`: the folders whose videos are being prepared now, by source id.
    pub fn running_work(&self) -> HashMap<i64, Map<String, Value>> {
        self.state.lock().unwrap().iter().filter(|(_, v)| v.get("running").is_some_and(py_truthy)).map(|(k, v)| (*k, v.clone())).collect()
    }

    /// `progress(channel)`: a folder's progress, `{}` when it has none or the channel is not a whole number.
    pub fn progress(&self, channel: &str) -> Map<String, Value> {
        match py_int(&json!(channel)) {
            Some(sid) => self.state.lock().unwrap().get(&sid).cloned().unwrap_or_default(),
            None => Map::new(),
        }
    }
}

/// What seeding a folder video for the upload job asks of the app beside [`PrepareHost`] (Phase 5's snapshot store).
pub trait SeedHost: PrepareHost {
    /// `config.THUMBNAIL_DIR`, under which a local file's reusable frames are kept.
    fn thumbnail_dir(&self) -> PathBuf;
    /// `thumbnail_cache._snapshot_frames_meet_min_width(frames, width)`: all 36 frames there and at least that wide.
    fn frames_meet_min_width(&self, frames: &Path, width: i64) -> bool;
    /// `thumbnail_cache.record_local_playback_snapshot_sync(db, video, fingerprint, snapshot, metadata)`
    fn record_snapshot(&self, video: &Path, fingerprint: &str, snapshot: &Path, metadata: &Value);
}

/// `local_upload_bridge.required_width(video_width)`: the least width the upload pipeline accepts for reusable frames: 960, or the
/// video's own width when it is narrower (640 when it is not known).
pub fn required_width(video_width: i64) -> i64 {
    if video_width > 0 {
        video_width.clamp(1, FRAME_WIDTH)
    } else {
        640
    }
}

/// `fingerprint.oshash_file(path)`: the OpenSubtitles hash of a file.
pub fn oshash_file(path: &Path) -> Result<String, PrepareError> {
    use std::io::{Read, Seek, SeekFrom};
    let os = |e: std::io::Error| PrepareError::new(crate::photo_upload::os_error_kind(&e), e.to_string());
    let size = fs::metadata(path).map_err(os)?.len() as i64;
    let want = size.clamp(0, 64 * 1024) as u64;
    let mut f = fs::File::open(path).map_err(os)?;
    let mut head = Vec::new();
    f.by_ref().take(want).read_to_end(&mut head).map_err(os)?;
    f.seek(SeekFrom::Start((size as u64).saturating_sub(want))).map_err(os)?;
    let mut tail = Vec::new();
    f.take(want).read_to_end(&mut tail).map_err(os)?;
    ax_core::scene_parser::oshash_from_parts(size, &head, &tail).map_err(|e| PrepareError::new("ValueError", e))
}

/// `int(value or 0)` and `float(value or 0)` of a database cell.
fn cell_int(v: &Value) -> Result<i64, PrepareError> {
    match v {
        Value::Number(n) if n.as_i64().is_none() => Ok(n.as_f64().unwrap_or(0.0).trunc() as i64),
        other => int_or0(Some(other)),
    }
}

fn cell_float(v: &Value) -> Result<f64, PrepareError> {
    if !py_truthy(v) {
        return Ok(0.0);
    }
    py_float(v).ok_or_else(|| PrepareError::new("ValueError", format!("could not convert string to float: {}", ax_config::pyfmt::py_repr_str(&shown(v)))))
}

/// `local_upload_bridge.seed(db, channel, message_id)`: make one folder video ready for the upload job, its 36 frames recorded where the
/// job looks for them (and made again first when they are missing or too narrow), so it finds them ready and builds nothing. Answers
/// `"seeded"`, `"rebuilt"` or `"skipped: why"`.
pub fn seed<H: SeedHost>(conn: &Connection, host: &H, channel: &str, message_id: i64) -> Result<String, PrepareError> {
    let row: Option<[Value; 6]> = conn
        .query_row(
            "SELECT m.id,m.duration,m.width,m.height,m.codec,m.fps FROM media m JOIN local_video_files l ON l.channel_id=m.source_channel AND l.message_id=m.source_message_id \
             WHERE m.source_channel=? AND m.source_message_id=?",
            params![channel, message_id],
            |r| {
                let c = |i: usize| -> ax_db::rusqlite::Result<Value> {
                    use ax_db::rusqlite::types::ValueRef;
                    Ok(match r.get_ref(i)? {
                        ValueRef::Null => Value::Null,
                        ValueRef::Integer(n) => json!(n),
                        ValueRef::Real(f) => json!(f),
                        ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
                        ValueRef::Blob(b) => json!(String::from_utf8_lossy(b)),
                    })
                };
                Ok([c(0)?, c(1)?, c(2)?, c(3)?, c(4)?, c(5)?])
            },
        )
        .optional()?;
    let Some([id, duration, width, height, codec, fps]) = row else { return Ok("skipped: not in the library".into()) };
    let Some(path) = file_of(conn, channel, message_id)? else { return Ok("skipped: the file is not in its folder any more".into()) };
    let cid =
        py_int(&json!(channel)).ok_or_else(|| PrepareError::new("ValueError", format!("invalid literal for int() with base 10: {}", ax_config::pyfmt::py_repr_str(channel))))?;
    let cid_text = cid.to_string();
    let source = ax_db::upgrade::preview_frames_path(&host.player_cache(), &cid_text, message_id).expect("a whole number");
    let mut verdict = "seeded";
    let need = required_width(cell_int(&width)?);
    if !(source.is_dir() && host.frames_meet_min_width(&source, need)) {
        let d = cell_float(&duration)?;
        if d <= 0.0 || !build_snapshots(conn, host, channel, message_id, &path, d, true)? {
            return Ok("skipped: snapshots could not be made".into());
        }
        verdict = "rebuilt";
    }
    let os = |e: std::io::Error| PrepareError::new(crate::photo_upload::os_error_kind(&e), e.to_string());
    let thumbs = host.thumbnail_dir();
    let frames = ax_db::upgrade::delivery::local_frames_path(&thumbs, &path);
    let assets = frames.parent().expect("under the thumbnail folder").to_path_buf();
    let _ = fs::remove_dir_all(&frames);
    fs::create_dir_all(&frames).map_err(os)?;
    for i in 1..=FRAME_COUNT {
        let name = format!("frame_{i:02}.jpg");
        fs::copy(source.join(&name), frames.join(&name)).map_err(os)?;
    }
    // the representative of a local file is its middle frame
    let middle = fs::read(frames.join("frame_19.jpg")).map_err(os)?;
    fs::write(assets.join("representative.jpg"), &middle).map_err(os)?;
    let snapshot = assets.join("snapshot.jpg");
    fs::write(&snapshot, &middle).map_err(os)?;
    let fingerprint = oshash_file(&path)?;
    conn.execute("UPDATE media SET oshash=? WHERE id=?", params![fingerprint, cell_int(&id)?])?;
    let codec = if py_truthy(&codec) { codec } else { json!("") };
    let metadata = json!({"duration": cell_float(&duration)?, "width": cell_int(&width)?, "height": cell_int(&height)?, "video_codec": codec, "fps": cell_float(&fps)?});
    host.record_snapshot(&path, &fingerprint, &snapshot, &metadata);
    Ok(verdict.into())
}
