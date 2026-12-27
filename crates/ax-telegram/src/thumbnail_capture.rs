//! The thumbnail engine's FFmpeg side (`media_manager/mm_thumbnail_engine.py`: `_ffprobe_remote_video_metadata`,
//! `_ffmpeg_capture_exact_target_file`, `_ffmpeg_capture_target_file`, `_ffmpeg_single_still`, and `delete_messages`): FFprobe's answer
//! about a video served over the range bridge, the commands that capture one snapshot (exactly at a time, or fast from the key frame
//! before it), the one representative still, and what a failed run reports.
//!
//! Running the programs, the range bridge and the JPEG checks stay the caller's; these are the parts whose text and numbers must match.

use std::future::Future;
use std::path::Path;

use ax_config::pyfmt::{is_py_space, py_float_str};
use serde_json::{json, Value};

use crate::send_retry::{flood_wait_seconds, Fault};
use crate::split::{py_float, py_str};

/// The last `n` characters of `text` (`text[-n:]`).
fn last_chars(text: &str, n: usize) -> String {
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(n)).collect()
}

/// What a failed run reports: the last 1200 characters of what it wrote to stderr (read as UTF-8, a bad byte replaced), else
/// `"<program> exited with code N"`.
pub fn failure_text(stderr: &[u8], program: &str, code: i32) -> String {
    let err = String::from_utf8_lossy(stderr);
    let err = err.trim_matches(is_py_space);
    if err.is_empty() {
        format!("{program} exited with code {code}")
    } else {
        last_chars(err, 1200)
    }
}

/// FFprobe's time limit, in seconds.
pub const PROBE_TIMEOUT: u64 = 20;
/// A snapshot capture's time limit, in seconds.
pub const CAPTURE_TIMEOUT: u64 = 45;
/// The representative still's time limit, in seconds.
pub const STILL_TIMEOUT: u64 = 60;

/// How a program's run ended: out of time, or done with its exit code, what it wrote to stderr and the size of the file it was to
/// write (`None` when there is none).
pub enum Run {
    Timeout,
    Done { code: i32, stderr: Vec<u8>, output_size: Option<u64> },
}

/// `_ffprobe_remote_video_metadata`'s command.
pub fn probe_command(ffprobe: &str, url: &str) -> Vec<String> {
    strings(&[ffprobe, "-v", "error", "-print_format", "json", "-show_streams", "-show_format", url])
}

/// `subprocess.TimeoutExpired`'s text: `Command '[...]' timed out after N seconds`.
pub fn timeout_text(cmd: &[String], seconds: u64) -> String {
    let parts: Vec<String> = cmd.iter().map(|c| ax_config::pyfmt::py_repr_str(c)).collect();
    format!("Command '[{}]' timed out after {seconds} seconds", parts.join(", "))
}

/// A Python exception: its class and text.
pub type PyError = (String, String);

fn runtime(text: impl Into<String>) -> PyError {
    ("RuntimeError".into(), text.into())
}

fn no_get(v: &Value) -> PyError {
    ("AttributeError".into(), format!("'{}' object has no attribute 'get'", ax_config::pyfmt::py_type_name(v)))
}

/// `x.get(key)` of a value that must be a dict.
fn get<'a>(v: &'a Value, key: &str) -> Result<Option<&'a Value>, PyError> {
    match v {
        Value::Object(m) => Ok(m.get(key)),
        other => Err(no_get(other)),
    }
}

/// `a or b`
fn or<'a>(a: Option<&'a Value>, b: impl FnOnce() -> Result<Option<&'a Value>, PyError>) -> Result<Option<&'a Value>, PyError> {
    match a {
        Some(v) if ax_config::pyfmt::py_truthy(v) => Ok(Some(v)),
        _ => b(),
    }
}

fn truthy(v: Option<&Value>) -> Option<&Value> {
    v.filter(|v| ax_config::pyfmt::py_truthy(v))
}

/// `float(value or 0.0)`, `None` where Python's `float` raises.
fn float_of(v: Option<&Value>) -> Option<f64> {
    match truthy(v) {
        None => Some(0.0),
        Some(Value::Array(_) | Value::Object(_)) => None,
        Some(other) => py_float(other),
    }
}

/// `int(value or 0)`, with Python's exception where it raises (a width or height that is not a number).
fn int_or0(v: Option<&Value>) -> Result<i64, PyError> {
    match truthy(v) {
        None => Ok(0),
        Some(Value::Number(n)) => Ok(n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0).trunc() as i64)),
        Some(Value::Bool(b)) => Ok(i64::from(*b)),
        Some(Value::String(s)) => {
            ax_config::pyfmt::py_int_str(s).map_err(|_| ("ValueError".into(), format!("invalid literal for int() with base 10: {}", ax_config::pyfmt::py_repr_str(s))))
        }
        Some(other) => Err((
            "TypeError".into(),
            format!("int() argument must be a string, a bytes-like object or a real number, not '{}'", ax_config::pyfmt::py_type_name(other)),
        )),
    }
}

/// What FFprobe says about a video.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoMeta {
    pub width: i64,
    pub height: i64,
    pub codec: String,
    pub fps: f64,
    pub duration: f64,
    pub start_time: f64,
    /// The container FFprobe found (more reliable than the file's name: Telegram uploads are often renamed or have no extension).
    pub format_name: String,
}

/// `_ffprobe_remote_video_metadata`'s reading of FFprobe's run: the video's size, codec, frame rate, duration, start time and container,
/// or the exception Python raises.
pub fn remote_video_metadata(code: i32, stdout: &[u8], stderr: &[u8]) -> Result<VideoMeta, PyError> {
    if code != 0 {
        return Err(runtime(failure_text(stderr, "ffprobe", code)));
    }
    let text = String::from_utf8_lossy(stdout);
    let text = if text.is_empty() { "{}".into() } else { text };
    let data: Value = serde_json::from_str(&text).map_err(|_| runtime("ffprobe returned invalid JSON"))?;
    let empty_list = json!([]);
    let streams = or(get(&data, "streams")?, || Ok(Some(&empty_list)))?.unwrap_or(&empty_list);
    let items: Vec<Value> = match streams {
        Value::Array(items) => items.clone(),
        // a dict gives its keys, a text its letters: texts either way
        Value::Object(m) => m.keys().map(|k| json!(k)).collect(),
        Value::String(t) => t.chars().map(|c| json!(c.to_string())).collect(),
        other => return Err(("TypeError".into(), format!("'{}' object is not iterable", ax_config::pyfmt::py_type_name(other)))),
    };
    let empty = json!({});
    let mut video = &empty;
    for s in &items {
        if get(s, "codec_type")? == Some(&json!("video")) {
            video = s;
            break;
        }
    }
    let video = video.clone();
    let fmt = or(get(&data, "format")?, || Ok(Some(&empty)))?.unwrap_or(&empty).clone();
    let width = int_or0(get(&video, "width")?)?;
    let height = int_or0(get(&video, "height")?)?;
    let codec = truthy(get(&video, "codec_name")?).map(py_str).unwrap_or_else(|| "unknown".into());
    let rate = or(get(&video, "avg_frame_rate")?, || get(&video, "r_frame_rate"))?;
    let rate = truthy(rate).map(py_str).unwrap_or_else(|| "0/1".into());
    let fps = if let Some((a, b)) = rate.split_once('/') {
        let b = if b.is_empty() { Ok(0.0) } else { py_float_str(b) };
        match b {
            Ok(b) if b != 0.0 => py_float_str(a).map(|a| a / b).unwrap_or(0.0),
            _ => 0.0,
        }
    } else if rate.is_empty() {
        0.0
    } else {
        py_float_str(&rate).unwrap_or(0.0)
    };
    // `float(video.get(k) or fmt.get(k) or 0.0)` inside `try`: any failure, a format that is not a dict included, is 0
    let field = |k: &str| or(get(&video, k).ok().flatten(), || get(&fmt, k)).ok().and_then(float_of).unwrap_or(0.0);
    let duration = field("duration");
    let start_time = field("start_time");
    if width <= 0 || height <= 0 || duration <= 0.0 {
        return Err(runtime("ffprobe did not return usable video dimensions/duration"));
    }
    let format_name = truthy(get(&fmt, "format_name")?).map(|v| py_str(v).trim_matches(is_py_space).to_lowercase()).unwrap_or_default();
    Ok(VideoMeta { width, height, codec, fps, duration, start_time, format_name })
}

/// The JPEG quality FFmpeg is asked for: `qscale` when given, else 2 from quality 94, 3 from 90, else 5.
pub fn qscale_for(quality: i64, qscale: Option<&str>) -> String {
    match qscale {
        Some(q) if !q.is_empty() => q.to_string(),
        _ => (if quality >= 94 {
            "2"
        } else if quality >= 90 {
            "3"
        } else {
            "5"
        })
        .to_string(),
    }
}

/// One snapshot to capture: the programs' input, the time, the size and the JPEG quality asked.
pub struct Capture<'a> {
    pub ffmpeg: &'a str,
    pub url: &'a str,
    pub target: f64,
    pub tw: i64,
    pub th: i64,
    pub output: &'a Path,
    pub quality: i64,
    pub qscale: Option<&'a str>,
}

fn strings(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| p.to_string()).collect()
}

/// `_ffmpeg_capture_exact_target_file`'s command: the frame decoded exactly at the time (`seek_timestamp` for MPEG-TS, whose times can
/// start above zero; `input_format` to name the demuxer).
pub fn exact_capture_command(c: &Capture<'_>, seek_timestamp: bool, input_format: Option<&str>) -> Vec<String> {
    let target = c.target.max(0.0);
    let mut cmd = strings(&[c.ffmpeg, "-hide_banner", "-loglevel", "error", "-nostdin"]);
    if let Some(f) = input_format.filter(|f| !f.is_empty()) {
        cmd.extend(strings(&["-f", f]));
    }
    if seek_timestamp {
        cmd.extend(strings(&["-seek_timestamp", "1"]));
    }
    let (at, scale, q, out) = (
        format!("{target:.3}"),
        format!("scale={}:{}:flags=lanczos,format=yuvj420p", c.tw, c.th),
        qscale_for(c.quality, c.qscale),
        c.output.to_string_lossy(),
    );
    cmd.extend(strings(&["-ss", &at, "-i", c.url, "-an", "-sn", "-frames:v", "1", "-vf", &scale, "-q:v", &q, "-y", &out]));
    cmd
}

/// `_ffmpeg_capture_target_file`'s command: a fast snapshot from the key frame before the time (from five seconds before it, key frames
/// only, a small probe).
pub fn fast_capture_command(c: &Capture<'_>) -> Vec<String> {
    let anchor = (c.target.max(0.0) - 5.0).max(0.0);
    let (at, scale, q, out) = (format!("{anchor:.3}"), format!("scale={}:{}:flags=lanczos", c.tw, c.th), qscale_for(c.quality, c.qscale), c.output.to_string_lossy());
    strings(&[
        c.ffmpeg,
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-hwaccel",
        "auto",
        "-ss",
        &at,
        "-skip_frame",
        "nokey",
        "-probesize",
        "1M",
        "-analyzeduration",
        "500000",
        "-i",
        c.url,
        "-an",
        "-sn",
        "-frames:v",
        "1",
        "-vf",
        &scale,
        "-q:v",
        &q,
        "-y",
        &out,
    ])
}

/// `f"FFmpeg timeout at {target:.2f}s"`: a fast capture that ran out of time.
pub fn fast_capture_timeout(target: f64) -> String {
    format!("FFmpeg timeout at {:.2}s", target.max(0.0))
}

/// `_ffmpeg_single_still`'s time: the one asked for, else 35 % of the duration, else one second in.
pub fn single_still_target(target: Option<f64>, duration: f64) -> f64 {
    target.unwrap_or(if duration > 0.0 { duration * 0.35 } else { 1.0 }).max(0.0)
}

/// `_ffmpeg_single_still`'s command: one still at most 640×360.
pub fn single_still_command(ffmpeg: &str, url: &str, target: f64, output: &Path) -> Vec<String> {
    let (at, out) = (format!("{target:.3}"), output.to_string_lossy());
    strings(&[
        ffmpeg,
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-ss",
        &at,
        "-i",
        url,
        "-an",
        "-sn",
        "-frames:v",
        "1",
        "-vf",
        "scale=640:360:force_original_aspect_ratio=decrease",
        "-q:v",
        "5",
        "-y",
        &out,
    ])
}

/// `_ffmpeg_single_still`'s failure: what FFmpeg wrote, else that it made no frame.
pub fn single_still_failure(stderr: &[u8]) -> String {
    let err = String::from_utf8_lossy(stderr);
    let err = err.trim_matches(is_py_space);
    if err.is_empty() {
        "FFmpeg produced no representative frame".into()
    } else {
        last_chars(err, 1200)
    }
}

/// What `delete_messages` asks of the app.
pub trait DeleteHost {
    type Error: Fault;
    /// `client.delete_messages(entity, ids)`
    fn delete(&self, ids: &[i64]) -> impl Future<Output = Result<(), Self::Error>> + Send;
    /// `print(line)`
    fn print(&self, line: &str);
    /// `asyncio.sleep(seconds)`
    fn sleep(&self, seconds: i64) -> impl Future<Output = ()> + Send;
}

/// `delete_messages(client, entity, ids)`: delete, waiting out each FloodWait (its seconds and two more) and trying again; any other
/// error goes back to the caller.
pub async fn delete_messages<H: DeleteHost>(host: &H, ids: &[i64]) -> Result<(), H::Error> {
    loop {
        match host.delete(ids).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                let wait = flood_wait_seconds(&e);
                if wait == 0 {
                    return Err(e);
                }
                host.print(&format!("Telegram flood wait detected: {wait}s. Waiting {}s...", wait.saturating_add(2)));
                host.sleep(wait.saturating_add(2)).await;
            }
        }
    }
}

/// `_ffmpeg_capture_exact_target_file`'s answer to its run: a run out of time raises `TimeoutExpired`, a failed one what FFmpeg wrote.
pub fn exact_capture_result(cmd: &[String], run: &Run) -> Result<(), PyError> {
    match run {
        Run::Timeout => Err(("TimeoutExpired".into(), timeout_text(cmd, CAPTURE_TIMEOUT))),
        Run::Done { code, stderr, .. } if *code != 0 => Err(runtime(failure_text(stderr, "FFmpeg", *code))),
        Run::Done { .. } => Ok(()),
    }
}

/// `_ffmpeg_capture_target_file`'s answer to its run: out of time, failed, or no file (or an empty one) are each a `RuntimeError`.
pub fn fast_capture_result(target: f64, run: &Run) -> Result<(), PyError> {
    match run {
        Run::Timeout => Err(runtime(fast_capture_timeout(target))),
        Run::Done { code, stderr, output_size } if *code != 0 || output_size.unwrap_or(0) == 0 => Err(runtime(failure_text(stderr, "FFmpeg", *code))),
        Run::Done { .. } => Ok(()),
    }
}

/// `_ffmpeg_single_still`'s answer to its run (before the JPEG check): failed, no file or one under 256 bytes is a `RuntimeError`.
pub fn single_still_result(cmd: &[String], run: &Run) -> Result<(), PyError> {
    match run {
        Run::Timeout => Err(("TimeoutExpired".into(), timeout_text(cmd, STILL_TIMEOUT))),
        Run::Done { code, stderr, output_size } if *code != 0 || output_size.unwrap_or(0) < 256 => Err(runtime(single_still_failure(stderr))),
        Run::Done { .. } => Ok(()),
    }
}
