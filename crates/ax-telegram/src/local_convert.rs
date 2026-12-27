//! The media manager's local conversion to a streamable MP4 (`media_manager/telegram_media_manager.py`: `convert_to_streamable_mp4`,
//! `_run_ffmpeg_with_progress_sync`, `run_ffmpeg_with_progress`, `_ffprobe_local_sync`, `ffprobe_local`).
//!
//! A video already in MP4 with H.264/H.265 and AAC is remuxed losslessly with `+faststart`; H.264/H.265 with other audio keeps its
//! video and gets AAC; anything else is transcoded to H.264 + AAC. The internal engine is tried first and external FFmpeg is the
//! fallback (it alone can add a silent AAC track). The result must probe as MP4 with H.264/H.265 and AAC, or it is refused.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

use ax_config::pyfmt::{py_float_str, py_int_str, py_strip, py_truthy, py_type_name};
use serde_json::{json, Value};

use crate::media_manager::ffmpeg_time_seconds;
use crate::router_delivery::py_str;
use crate::thumbnail_capture::PyError;

const STOPPING: [&str; 4] = ["CancelledError", "KeyboardInterrupt", "SystemExit", "GeneratorExit"];
const VIDEO_CODECS: [&str; 4] = ["h264", "avc1", "hevc", "h265"];
const AUDIO_CODECS: [&str; 2] = ["aac", "mp4a"];

fn runtime(text: impl Into<String>) -> PyError {
    ("RuntimeError".into(), text.into())
}

/// One line of FFmpeg's `-progress pipe:1` output: the fraction to record on the tracked process and the fraction to report, if any.
/// `last_reported` is the last fraction reported; a new one is reported once it has moved 1%. `progress=end` reports 1.0.
pub fn ffmpeg_progress_line(line: &str, duration: f64, last_reported: &mut f64) -> (Option<f64>, Option<f64>) {
    let stripped = py_strip(line);
    let (key, value) = stripped.split_once('=').unwrap_or((stripped, ""));
    if ["out_time_us", "out_time_ms", "out_time"].contains(&key) && duration > 0.0 {
        let fraction = (ffmpeg_time_seconds(value) / duration).clamp(0.0, 1.0);
        if fraction - *last_reported >= 0.01 {
            *last_reported = fraction;
            return (Some(fraction), Some(fraction));
        }
        return (Some(fraction), None);
    }
    if key == "progress" && value == "end" {
        return (None, Some(1.0));
    }
    (None, None)
}

/// The failure of an FFmpeg run that exited with `returncode`: the last six lines of its error output that are not empty, or the code.
pub fn ffmpeg_failure(label: &str, returncode: i32, stderr_lines: &[String]) -> PyError {
    let tail = &stderr_lines[stderr_lines.len().saturating_sub(6)..];
    let detail = tail.iter().filter(|l| !l.is_empty()).cloned().collect::<Vec<_>>().join(" | ");
    let detail = if detail.is_empty() { format!("exit code {returncode}") } else { detail };
    runtime(format!("Local media preparation failed ({label}): FFmpeg {detail}"))
}

/// `_run_ffmpeg_with_progress_sync(cmd, duration, label, on_progress)`: runs FFmpeg, reading its progress from standard output and
/// keeping its error output for the failure. Without `on_progress` the progress is not read. `set_progress` is the tracked process's
/// own fraction.
pub fn run_ffmpeg_with_progress(
    cmd: &[String],
    duration: f64,
    label: &str,
    mut on_progress: Option<&mut dyn FnMut(f64)>,
    set_progress: &mut dyn FnMut(f64),
) -> Result<(), PyError> {
    let (program, args) = cmd.split_first().ok_or_else(|| ("IndexError".to_string(), "list index out of range".to_string()))?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| ("FileNotFoundError".to_string(), e.to_string()))?;
    let stderr = child.stderr.take().expect("piped");
    let drain = std::thread::spawn(move || BufReader::new(stderr).lines().map_while(Result::ok).map(|l| l.trim_end().to_string()).collect::<Vec<_>>());
    let mut last_reported = -1.0;
    let stdout = child.stdout.take().expect("piped");
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        let Some(report) = on_progress.as_mut() else { continue };
        let (tracked, reported) = ffmpeg_progress_line(&line, duration, &mut last_reported);
        if let Some(f) = tracked {
            set_progress(f);
        }
        if let Some(f) = reported {
            report(f);
        }
    }
    let status = child.wait().map_err(|e| ("OSError".to_string(), e.to_string()))?;
    let stderr_lines = drain.join().unwrap_or_default();
    match status.code() {
        Some(0) => Ok(()),
        code => Err(ffmpeg_failure(label, code.unwrap_or(-1), &stderr_lines)),
    }
}

/// `float(value)`, 0 when Python's `float()` refuses it.
fn float_or_zero(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::String(s)) => py_float_str(s).unwrap_or(0.0),
        _ => 0.0,
    }
}

/// `int(value or 0)`
fn int_of(v: Option<&Value>) -> Result<i64, PyError> {
    let Some(v) = v.filter(|v| py_truthy(v)) else { return Ok(0) };
    match v {
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::Number(n) => match n.as_i64() {
            Some(i) => Ok(i),
            None => float_int(n.as_f64().unwrap_or(0.0)),
        },
        Value::String(s) => py_int_str(s).map_err(|e| (e.kind.to_string(), e.message)),
        other => Err(("TypeError".into(), format!("int() argument must be a string, a bytes-like object or a real number, not '{}'", py_type_name(other)))),
    }
}

/// `int(x)` of a float.
fn float_int(x: f64) -> Result<i64, PyError> {
    if x.is_nan() {
        return Err(("ValueError".into(), "cannot convert float NaN to integer".into()));
    }
    if x.is_infinite() {
        return Err(("OverflowError".into(), "cannot convert float infinity to integer".into()));
    }
    Ok(x.trunc() as i64)
}

fn get<'v>(v: &'v Value, key: &str) -> Result<Option<&'v Value>, PyError> {
    match v {
        Value::Object(m) => Ok(m.get(key)),
        other => Err(("AttributeError".into(), format!("'{}' object has no attribute 'get'", py_type_name(other)))),
    }
}

/// `str(value or "")`
fn text(v: Option<&Value>) -> String {
    v.filter(|v| py_truthy(v)).map(py_str).unwrap_or_default()
}

/// `_ffprobe_local_sync(path)` after ffprobe ran: its JSON as the keys the internal probe gives. A failed run is the last 300
/// characters of its stripped error output, or its code.
pub fn ffprobe_summary(returncode: i32, stdout: &str, stderr: &str) -> Result<Value, PyError> {
    if returncode != 0 {
        let err = py_strip(stderr);
        let tail: String = err.chars().skip(err.chars().count().saturating_sub(300)).collect();
        let detail = if tail.is_empty() { returncode.to_string() } else { tail };
        return Err(runtime(format!("Local media probe failed: ffprobe {detail}")));
    }
    let body = if stdout.is_empty() { "{}" } else { stdout };
    let data: Value = serde_json::from_str(body).map_err(|e| ("JSONDecodeError".to_string(), e.to_string()))?;
    let streams = get(&data, "streams")?.filter(|s| py_truthy(s)).cloned().unwrap_or(json!([]));
    let fmt = get(&data, "format")?.filter(|f| py_truthy(f)).cloned().unwrap_or(json!({}));
    let empty = Vec::new();
    let streams = streams.as_array().unwrap_or(&empty);
    let mut video = None;
    for s in streams {
        if get(s, "codec_type")? == Some(&json!("video")) {
            let disposition = get(s, "disposition")?.filter(|d| py_truthy(d)).cloned().unwrap_or(json!({}));
            if !get(&disposition, "attached_pic")?.is_some_and(py_truthy) {
                video = Some(s.clone());
                break;
            }
        }
    }
    let mut audio = None;
    for s in streams {
        if get(s, "codec_type")? == Some(&json!("audio")) {
            audio = Some(s.clone());
            break;
        }
    }
    let v = video.unwrap_or(json!({}));
    let a = audio.clone().unwrap_or(json!({}));
    let duration = match float_or_zero(get(&fmt, "duration")?) {
        d if d != 0.0 => d,
        _ => float_or_zero(get(&v, "duration")?),
    };
    let rate = text(get(&v, "avg_frame_rate")?);
    let fps = match rate.split_once('/') {
        Some((num, den)) => {
            let den = float_or_zero(Some(&json!(den)));
            if den != 0.0 {
                float_or_zero(Some(&json!(num))) / den
            } else {
                0.0
            }
        }
        None => 0.0,
    };
    Ok(json!({
        "duration": duration,
        "format_name": text(get(&fmt, "format_name")?),
        "video_codec": text(get(&v, "codec_name")?),
        "audio_codec": text(get(&a, "codec_name")?),
        "width": int_of(get(&v, "width")?)?,
        "height": int_of(get(&v, "height")?)?,
        "fps": fps,
        "pix_fmt": text(get(&v, "pix_fmt")?),
        "has_audio": audio.is_some(),
        "bitrate": float_int(float_or_zero(get(&fmt, "bit_rate")?))?,
    }))
}

/// The ffprobe command for `path`.
pub fn ffprobe_command(ffprobe: &str, path: &str) -> Vec<String> {
    [ffprobe, "-v", "error", "-print_format", "json", "-show_format", "-show_streams", path].map(str::to_string).to_vec()
}

/// What the conversion asks of the app.
pub trait LocalConvertHost {
    fn print(&self, line: &str);
    /// `internal_media.probe(path)`
    fn probe_internal(&self, path: &Path) -> Result<Value, PyError>;
    /// `internal_media.transcode(input, output, preserve_video=, on_progress=)`
    fn transcode(&self, input: &Path, output: &Path, preserve_video: bool) -> Result<(), PyError>;
    /// `find_app_ffmpeg()`
    fn find_ffmpeg(&self) -> Option<String>;
    /// `find_app_ffprobe()`
    fn find_ffprobe(&self) -> Option<String>;
    /// `subprocess.run(cmd, capture_output=True, timeout=120)`: its code, output and error output.
    fn run_ffprobe(&self, cmd: &[String]) -> Result<(i32, String, String), PyError>;
    /// `run_ffmpeg_with_progress(cmd, duration, label, on_progress=)`
    fn run_ffmpeg(&self, cmd: &[String], duration: f64, label: &str) -> Result<(), PyError>;
    /// `output_path.stat().st_size` when it exists.
    fn output_size(&self, path: &Path) -> Option<u64>;
}

/// `ffprobe_local(path)`
pub fn ffprobe_local<H: LocalConvertHost>(host: &H, path: &Path) -> Result<Value, PyError> {
    let Some(ffprobe) = host.find_ffprobe() else { return Err(runtime("Local media probe failed: neither PyAV nor ffprobe is available")) };
    let (code, out, err) = host.run_ffprobe(&ffprobe_command(&ffprobe, &path.to_string_lossy()))?;
    ffprobe_summary(code, &out, &err)
}

fn meta_text(meta: &Value, keys: &[&str]) -> String {
    keys.iter().filter_map(|k| meta.get(*k)).find(|v| py_truthy(v)).map(py_str).unwrap_or_default().to_lowercase()
}

/// The container's names: `format_name` split at commas, stripped and lower-cased, in their order without repeats. Python keeps them
/// in a set and shows "the first" in its own (hash) order; this shows the first listed.
fn format_names(meta: &Value, keys: &[&str]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for part in meta_text(meta, keys).split(',') {
        let p = py_strip(part).to_string();
        if !p.is_empty() && !names.contains(&p) {
            names.push(p);
        }
    }
    names
}

fn base(ffmpeg: &str, input: &Path) -> Vec<String> {
    let input = input.to_string_lossy().to_string();
    let mut cmd: Vec<String> = [ffmpeg, "-hide_banner", "-loglevel", "error", "-progress", "pipe:1", "-nostats", "-y", "-i"].map(str::to_string).to_vec();
    cmd.push(input);
    cmd
}

fn push(cmd: &mut Vec<String>, parts: &[&str]) {
    cmd.extend(parts.iter().map(|p| p.to_string()));
}

/// The plan read from the source's probe.
struct Plan {
    duration: f64,
    supported_video: bool,
    has_audio_codec: bool,
    already: bool,
}

/// `convert_to_streamable_mp4(input_path, output_path, on_progress=)`: the converted file's own probe.
pub fn convert_to_streamable_mp4<H: LocalConvertHost>(host: &H, input: &Path, output: &Path) -> Result<Value, PyError> {
    let meta = match host.probe_internal(input) {
        Ok(m) => m,
        Err(e) if STOPPING.contains(&e.0.as_str()) => return Err(e),
        Err(e) => {
            if host.find_ffmpeg().is_none() {
                return Err(runtime(format!("Internal PyAV media engine failed: {}", e.1)));
            }
            ffprobe_local(host, input)?
        }
    };
    let duration = match meta.get("duration") {
        Some(v) if py_truthy(v) => match v {
            Value::String(s) => py_float_str(s).map_err(|e| (e.kind.to_string(), e.message))?,
            other => other.as_f64().unwrap_or(1.0),
        },
        _ => 0.0,
    };
    let names = format_names(&meta, &["format_name"]);
    let vcodec = meta_text(&meta, &["video_codec"]);
    let acodec = meta_text(&meta, &["audio_codec"]);
    let supported_video = VIDEO_CODECS.contains(&vcodec.as_str());
    let aac = AUDIO_CODECS.contains(&acodec.as_str());
    let container = names.iter().any(|n| ["mp4", "mov", "m4v"].contains(&n.as_str()));
    let plan = Plan { duration, supported_video, has_audio_codec: meta.get("audio_codec").is_some_and(py_truthy), already: container && supported_video && aac };
    host.print(&format!(
        "  Format check: container={} | video={} | audio={} | target=MP4 + (H.264/H.265) + AAC | {}",
        names.first().map(String::as_str).unwrap_or("?"),
        if vcodec.is_empty() { "none" } else { &vcodec },
        if acodec.is_empty() { "none" } else { &acodec },
        if plan.already { "COMPATIBLE" } else { "NORMALIZE REQUIRED" }
    ));
    match internal(host, input, output, &plan) {
        Ok(()) => {}
        Err(e) if STOPPING.contains(&e.0.as_str()) => return Err(e),
        Err(e) => fallback(host, input, output, &plan, &e.1)?,
    }
    if !host.output_size(output).is_some_and(|s| s > 0) {
        return Err(runtime("FFmpeg produced no usable output file"));
    }
    let final_meta = match host.probe_internal(output) {
        Ok(m) => m,
        Err(e) if STOPPING.contains(&e.0.as_str()) => return Err(e),
        Err(_) => ffprobe_local(host, output)?,
    };
    let final_v = meta_text(&final_meta, &["video_codec", "vcodec"]);
    let final_a = meta_text(&final_meta, &["audio_codec", "acodec"]);
    let final_formats = format_names(&final_meta, &["format_name", "format"]);
    if !VIDEO_CODECS.contains(&final_v.as_str()) {
        return Err(runtime(format!("converted video codec is not H.264/H.265: {}", if final_v.is_empty() { "none" } else { &final_v })));
    }
    if !AUDIO_CODECS.contains(&final_a.as_str()) {
        return Err(runtime(format!("converted audio codec is not AAC: {}", if final_a.is_empty() { "none" } else { &final_a })));
    }
    if !final_formats.iter().any(|f| f == "mp4") {
        return Err(runtime("converted file is not MP4"));
    }
    Ok(final_meta)
}

fn remux(ffmpeg: &str, input: &Path, output: &Path) -> Vec<String> {
    let mut cmd = base(ffmpeg, input);
    push(&mut cmd, &["-map", "0:v:0", "-map", "0:a:0", "-c", "copy", "-movflags", "+faststart"]);
    cmd.push(output.to_string_lossy().to_string());
    cmd
}

/// The internal engine's path (and the lossless remux, which is FFmpeg's even here).
fn internal<H: LocalConvertHost>(host: &H, input: &Path, output: &Path, plan: &Plan) -> Result<(), PyError> {
    if plan.already {
        let Some(ffmpeg) = host.find_ffmpeg() else { return Err(runtime("FFmpeg is required for lossless compatible remux")) };
        host.print("  Conversion path: FFmpeg lossless remux H.264/H.265 + AAC (+faststart).");
        return host.run_ffmpeg(&remux(&ffmpeg, input, output), plan.duration, "REMUX");
    }
    if plan.supported_video && plan.has_audio_codec {
        host.print("  Conversion path: INTERNAL PyAV preserve H.264/H.265; encode AAC.");
        return host.transcode(input, output, true);
    }
    if plan.supported_video {
        return Err(runtime("internal PyAV path does not synthesize a silent AAC source"));
    }
    host.print("  Conversion path: INTERNAL PyAV transcode video to H.264 + AAC.");
    host.transcode(input, output, false)
}

/// External FFmpeg, when the internal engine could not do it.
fn fallback<H: LocalConvertHost>(host: &H, input: &Path, output: &Path, plan: &Plan, reason: &str) -> Result<(), PyError> {
    let Some(ffmpeg) = host.find_ffmpeg() else {
        return Err(runtime(format!("Internal PyAV media engine failed and external FFmpeg is unavailable: {reason}")));
    };
    host.print(&format!("  Internal PyAV unavailable for this operation; using external FFmpeg fallback: {reason}"));
    let out = output.to_string_lossy().to_string();
    let silent = ["-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo"];
    let aac = ["-c:a", "aac", "-b:a", "128k"];
    let (cmd, label) = if plan.already {
        (remux(&ffmpeg, input, output), "REMUX")
    } else if plan.supported_video && plan.has_audio_codec {
        let mut cmd = base(&ffmpeg, input);
        push(&mut cmd, &["-map", "0:v:0", "-map", "0:a:0", "-c:v", "copy"]);
        push(&mut cmd, &aac);
        push(&mut cmd, &["-movflags", "+faststart"]);
        cmd.push(out);
        (cmd, "AUDIO CONVERT")
    } else if plan.supported_video {
        let mut cmd = base(&ffmpeg, input);
        push(&mut cmd, &silent);
        push(&mut cmd, &["-map", "0:v:0", "-map", "1:a:0", "-c:v", "copy"]);
        push(&mut cmd, &aac);
        push(&mut cmd, &["-shortest", "-movflags", "+faststart"]);
        cmd.push(out);
        (cmd, "ADD AAC")
    } else {
        let mut cmd = base(&ffmpeg, input);
        let audio_map = if plan.has_audio_codec { "0:a:0" } else { "1:a:0" };
        if !plan.has_audio_codec {
            push(&mut cmd, &silent);
        }
        push(&mut cmd, &["-map", "0:v:0", "-map", audio_map, "-c:v", "libx264", "-preset", "medium", "-crf", "23", "-pix_fmt", "yuv420p"]);
        push(&mut cmd, &aac);
        if !plan.has_audio_codec {
            push(&mut cmd, &["-shortest"]);
        }
        push(&mut cmd, &["-movflags", "+faststart"]);
        cmd.push(out);
        (cmd, "CONVERT")
    };
    host.run_ffmpeg(&cmd, plan.duration, label)
}
