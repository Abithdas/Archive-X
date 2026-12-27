//! The thumbnail engine's snapshot run (`media_manager/mm_thumbnail_engine.py`: `_ffmpeg_snapshot_frames_file`): the 36 snapshot
//! frames of a Telegram video, each its own JPEG captured by FFmpeg over the range bridge, and the middle one as the video's thumbnail.
//!
//! An MP4-family video is captured fast from the key frame before each time, any other container exactly at the time, and an MPEG-TS
//! video in one pass of FFmpeg over the whole stream (byte seeks in a transport stream are unreliable). A failed capture is tried once
//! more exactly at its time and never replaced by a neighbour; four failures in the first four times stop the run.
//!
//! The programs, the bridge, the JPEG checks, the poster and the watchdog are the host's; the files are written here.

use std::fs;
use std::path::{Path, PathBuf};

use ax_config::pyfmt::{is_py_space, py_float_str, py_int_str, py_repr_str, py_truthy, py_type_name};
use serde_json::{json, Map, Value};

use crate::mp4_index::{target_size, target_times, COUNT};
use crate::thumbnail_capture::{
    exact_capture_command, exact_capture_result, failure_text, fast_capture_command, fast_capture_result, probe_command, remote_video_metadata, timeout_text, Capture, PyError,
    Run, PROBE_TIMEOUT,
};

/// The bridge's limit for a snapshot run (`max_response=2 MiB`).
pub const BRIDGE_MAX_RESPONSE: i64 = 2 * 1024 * 1024;
/// The sequential MPEG-TS pass's time limit, in seconds.
pub const SEQUENTIAL_TIMEOUT: u64 = 900;

/// What a snapshot run asks of the app.
pub trait SnapshotHost {
    /// `find_app_ffmpeg()`
    fn ffmpeg(&self) -> Option<String>;
    /// `find_app_ffprobe()`
    fn ffprobe(&self) -> Option<String>;
    /// `start_temp_http_server(source, max_response=)`: the video's address.
    fn start_bridge(&self, max_response: i64) -> Result<String, PyError>;
    /// `server.shutdown()`
    fn stop_bridge(&self);
    /// The name of the file Telegram has for the video (`source.message.file.name`).
    fn telegram_file_name(&self) -> Option<String>;
    /// FFprobe's run: its exit code, stdout and stderr (an `Err` for a run Python's `subprocess.run` raised out of, a timeout's
    /// `TimeoutExpired` included).
    fn probe(&self, cmd: &[String], timeout: u64) -> Result<(i32, Vec<u8>, Vec<u8>), PyError>;
    /// `_run_snapshot_ffmpeg(cmd, timeout=, control=)`: FFmpeg's run (`Err` when the watchdog stopped it).
    fn run(&self, cmd: &[String], timeout: u64) -> Result<Run, PyError>;
    /// `control.check()`: `Err` once the per-video watchdog wants the run stopped.
    fn check(&self) -> Result<(), PyError>;
    /// `control.cancelled.is_set()`
    fn cancelled(&self) -> bool;
    /// `_validate_snapshot_jpeg(path)`
    fn validate_jpeg(&self, path: &Path) -> Result<(), PyError>;
    /// `_count_distinct_jpegs(frames_dir)`
    fn count_distinct(&self, frames_dir: &Path) -> usize;
    /// `poster_callback(Image.open(path).convert("RGB").copy())`: `None` with no callback, else whether it took the frame (Python's
    /// `published is not False`) or the exception opening or giving it raised.
    fn poster(&self, path: &Path) -> Option<Result<bool, PyError>>;
    /// `progress_callback(done, total)`, `None` with no callback (an exception it raises is ignored).
    fn progress(&self, done: usize, total: usize) -> Option<()>;
    /// `_LOG.info(...)`
    fn log(&self, line: &str);
    /// `print(line)`
    fn print(&self, line: &str);
}

/// A snapshot run's options (`frames_dir=`, `worker_count=`, `frame_width=`, `frame_quality=`).
pub struct SnapshotOptions<'a> {
    pub display_name: &'a str,
    pub output: &'a Path,
    pub frames_dir: Option<&'a Path>,
    pub worker_count: Option<&'a Value>,
    pub frame_width: Option<i64>,
    pub frame_quality: Option<&'a Value>,
}

fn runtime(text: impl Into<String>) -> PyError {
    ("RuntimeError".into(), text.into())
}

/// `float(v or 0)` with Python's exception.
pub(crate) fn float_or0(v: Option<&Value>) -> Result<f64, PyError> {
    match v.filter(|v| py_truthy(v)) {
        None => Ok(0.0),
        Some(Value::Number(n)) => Ok(n.as_f64().unwrap_or(0.0)),
        Some(Value::Bool(b)) => Ok(f64::from(u8::from(*b))),
        Some(Value::String(s)) => py_float_str(s).map_err(|_| ("ValueError".into(), format!("could not convert string to float: {}", py_repr_str(s)))),
        Some(other) => Err(("TypeError".into(), format!("float() argument must be a string or a real number, not '{}'", py_type_name(other)))),
    }
}

/// `int(v or 0)` with Python's exception.
fn int_or0(v: Option<&Value>) -> Result<i64, PyError> {
    match v.filter(|v| py_truthy(v)) {
        None => Ok(0),
        Some(Value::Number(n)) => Ok(n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0).trunc() as i64)),
        Some(Value::Bool(b)) => Ok(i64::from(*b)),
        Some(Value::String(s)) => py_int_str(s).map_err(|_| ("ValueError".into(), format!("invalid literal for int() with base 10: {}", py_repr_str(s)))),
        Some(other) => Err(("TypeError".into(), format!("int() argument must be a string, a bytes-like object or a real number, not '{}'", py_type_name(other)))),
    }
}

/// `f"{value:.{precision}g}"`
pub fn py_g(value: f64, precision: usize) -> String {
    if !value.is_finite() {
        return if value.is_nan() {
            "nan".into()
        } else if value > 0.0 {
            "inf".into()
        } else {
            "-inf".into()
        };
    }
    let p = precision.max(1);
    let sci = format!("{:.*e}", p - 1, value);
    let (mantissa, exp) = sci.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    let strip = |t: String| -> String {
        if t.contains('.') {
            t.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            t
        }
    };
    if exp < -4 || exp >= p as i32 {
        let m = strip(mantissa.to_string());
        format!("{m}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
    } else {
        strip(format!("{:.*}", (p as i32 - 1 - exp).max(0) as usize, value))
    }
}

/// `Path(name).suffix.lower()` of a POSIX path.
fn suffix_lower(name: &str) -> String {
    ax_core::split_names::stem_suffix(crate::media_manager::path_name(name)).1.to_lowercase()
}

/// The video's size, codec and length the run works from.
struct Meta {
    duration: f64,
    width: i64,
    height: i64,
    format_name: String,
}

/// `Path(p).resolve(strict=False)`, as far as the comparison needs it.
fn resolved(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap_or_else(|_| {
        let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
        match (abs.parent(), abs.file_name()) {
            (Some(parent), Some(name)) => fs::canonicalize(parent).map(|d| d.join(name)).unwrap_or(abs),
            _ => abs,
        }
    })
}

fn os_error(e: std::io::Error, path: &Path) -> PyError {
    ("OSError".into(), format!("[Errno {}] {}: {}", e.raw_os_error().unwrap_or(0), e, py_repr_str(&path.to_string_lossy())))
}

/// One capture's outcome: whether its JPEG is good, else what both tries said.
type Captured = Result<(usize, bool, Option<String>), PyError>;

/// `_ffmpeg_snapshot_frames_file(source, display_name, output_path, ...)`: the 36 frames in `frames_dir` (or a `.frames` folder next to
/// the output, removed afterwards), the middle one copied to the output. `metadata` is updated with FFprobe's answer when it was
/// asked.
pub fn snapshot_frames<H: SnapshotHost + Sync>(host: &H, opts: &SnapshotOptions<'_>, metadata: Option<&mut Map<String, Value>>) -> Result<PathBuf, PyError> {
    let mut bridge = false;
    let mut cleanup: Option<PathBuf> = None;
    let out = run_frames(host, opts, metadata, &mut bridge, &mut cleanup);
    if let Some(dir) = cleanup {
        let _ = fs::remove_dir_all(dir);
    }
    if bridge {
        host.stop_bridge();
    }
    out
}

fn run_frames<H: SnapshotHost + Sync>(
    host: &H,
    opts: &SnapshotOptions<'_>,
    metadata: Option<&mut Map<String, Value>>,
    bridge: &mut bool,
    cleanup: &mut Option<PathBuf>,
) -> Result<PathBuf, PyError> {
    // Telegram's own attributes are trusted only when complete and when the time origin was probed too (`start_time`)
    let complete = match metadata.as_deref() {
        Some(m) => float_or0(m.get("duration"))? > 0.0 && int_or0(m.get("width"))? > 0 && int_or0(m.get("height"))? > 0,
        None => false,
    };
    let supplied = complete && metadata.as_deref().is_some_and(|m| m.contains_key("start_time"));
    let ffmpeg = host.ffmpeg();
    let ffprobe = if supplied { None } else { host.ffprobe() };
    let Some(ffmpeg) = ffmpeg.filter(|_| supplied || ffprobe.is_some()) else {
        return Err(runtime("FFmpeg and ffprobe are required to generate snapshots when source metadata is incomplete or container timing must be resolved"));
    };
    let url = host.start_bridge(BRIDGE_MAX_RESPONSE)?;
    *bridge = true;
    let meta = if supplied {
        let m = metadata.as_deref().unwrap();
        let duration = float_or0(m.get("duration"))?;
        let width = int_or0(m.get("width"))?;
        let height = int_or0(m.get("height"))?;
        // `str(codec or "unknown")` and `float(fps or 0)`, read for nothing more than their exceptions
        float_or0(m.get("fps"))?;
        Meta { duration, width, height, format_name: String::new() }
    } else {
        let cmd = probe_command(ffprobe.as_deref().unwrap(), &url);
        let (code, stdout, stderr) = host.probe(&cmd, PROBE_TIMEOUT)?;
        let probed = remote_video_metadata(code, &stdout, &stderr)?;
        if let Some(m) = metadata {
            for (k, v) in [
                ("width", json!(probed.width)),
                ("height", json!(probed.height)),
                ("codec", json!(probed.codec)),
                ("fps", json!(probed.fps)),
                ("duration", json!(probed.duration)),
                ("start_time", json!(probed.start_time)),
                ("format_name", json!(probed.format_name)),
            ] {
                m.insert(k.into(), v);
            }
        }
        Meta { duration: probed.duration, width: probed.width, height: probed.height, format_name: probed.format_name }
    };
    if meta.duration <= 0.0 || meta.width <= 0 || meta.height <= 0 {
        return Err(runtime("video metadata is not usable for snapshot generation"));
    }
    let targets = target_times(meta.duration);
    if targets.len() != COUNT {
        return Err(runtime(format!("Snapshot target count is {}; expected {COUNT}", targets.len())));
    }
    // the container: from the file's name (Telegram's when the title has none), else from what FFprobe found
    let mut source_name = opts.display_name.trim_matches(is_py_space).to_string();
    let mut suffix = suffix_lower(&source_name);
    if suffix.is_empty() {
        if let Some(name) = host.telegram_file_name().map(|n| n.trim_matches(is_py_space).to_string()).filter(|n| !n.is_empty()) {
            source_name = name;
            suffix = suffix_lower(&source_name);
        }
    }
    let lowered = meta.format_name.to_lowercase();
    let formats: Vec<&str> = lowered.split(',').map(|f| f.trim_matches(is_py_space)).collect();
    let is_mpegts = [".ts", ".mts", ".m2ts", ".m2t"].contains(&suffix.as_str()) || formats.contains(&"mpegts");
    let is_mp4 = [".mp4", ".mov", ".m4v"].contains(&suffix.as_str()) || formats.iter().any(|f| ["mov", "mp4", "m4a", "3gp", "3g2", "mj2"].contains(f));
    let exact_mode = !is_mp4;
    let input_format = is_mpegts.then_some("mpegts");
    let frame_dir = match opts.frames_dir {
        Some(d) => d.to_path_buf(),
        None => {
            let name = opts.output.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let stem = ax_core::split_names::stem_suffix(&name).0.to_string();
            let dir = opts.output.with_file_name(format!("{stem}.frames"));
            *cleanup = Some(dir.clone());
            dir
        }
    };
    fs::create_dir_all(&frame_dir).map_err(|e| os_error(e, &frame_dir))?;
    if let Ok(entries) = fs::read_dir(&frame_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("frame_") && name.ends_with(".jpg") {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    let (tw, th) = target_size(meta.width, meta.height, opts.frame_width);
    let quality = match opts.frame_quality.filter(|v| py_truthy(v)) {
        None => 95,
        Some(v) => int_or0(Some(v))?,
    }
    .clamp(50, 100);
    let q = (if quality >= 94 {
        "2"
    } else if quality >= 90 {
        "3"
    } else {
        "5"
    })
    .to_string();
    let workers = match opts.worker_count.filter(|v| py_truthy(v)) {
        None => 1,
        Some(v) => int_or0(Some(v))?,
    }
    .clamp(1, 2) as usize;
    let frame_path = |idx: usize| frame_dir.join(format!("frame_{:02}.jpg", idx + 1));
    let capture = |idx: usize, target: f64| -> Captured {
        host.check()?;
        let path = frame_path(idx);
        let c = Capture { ffmpeg: &ffmpeg, url: &url, target, tw, th, output: &path, quality, qscale: Some(&q) };
        let exact = |seek: bool| -> Result<(), PyError> {
            let cmd = exact_capture_command(&c, seek, input_format);
            let run = host.run(&cmd, crate::thumbnail_capture::CAPTURE_TIMEOUT)?;
            exact_capture_result(&cmd, &run)
        };
        let first = if exact_mode {
            exact(true)
        } else {
            let cmd = fast_capture_command(&c);
            host.run(&cmd, crate::thumbnail_capture::CAPTURE_TIMEOUT).and_then(|run| {
                let run = match run {
                    Run::Done { code, stderr, .. } => Run::Done { code, stderr, output_size: fs::metadata(&path).ok().filter(|m| m.is_file()).map(|m| m.len()) },
                    Run::Timeout => Run::Timeout,
                };
                fast_capture_result(target, &run)
            })
        }
        .and_then(|_| host.validate_jpeg(&path));
        let Err(first) = first else { return Ok((idx, true, None)) };
        if host.cancelled() {
            return Err(first);
        }
        match exact(exact_mode).and_then(|_| host.validate_jpeg(&path)) {
            Ok(()) => Ok((idx, true, None)),
            Err(retry) => {
                if host.cancelled() {
                    return Err(retry);
                }
                let _ = fs::remove_file(&path);
                Ok((idx, false, Some(format!("{}: {}; retry {}: {}", first.0, first.1, retry.0, retry.1))))
            }
        }
    };
    let mut captured = [false; COUNT];
    let mut errors: Vec<(usize, String)> = Vec::new();
    let mut poster_published = false;
    if input_format == Some("mpegts") {
        // one pass over the whole stream, FFmpeg's fps filter picking the 36 frames evenly
        let stream_url = format!("{}/stream", url.rsplit_once('/').map_or(url.as_str(), |(a, _)| a));
        let rate = (COUNT as f64 / meta.duration.max(0.1)).max(0.001);
        let pattern = frame_dir.join("frame_%02d.jpg").to_string_lossy().into_owned();
        let cmd: Vec<String> = [
            ffmpeg.as_str(),
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-f",
            "mpegts",
            "-i",
            &stream_url,
            "-an",
            "-sn",
            "-vf",
            &format!("fps=fps={},scale={tw}:{th}:flags=lanczos,format=yuvj420p", py_g(rate, 12)),
            "-frames:v",
            &COUNT.to_string(),
            "-q:v",
            &q,
            "-start_number",
            "1",
            "-y",
            &pattern,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        match host.run(&cmd, SEQUENTIAL_TIMEOUT)? {
            Run::Timeout => return Err(("TimeoutExpired".into(), timeout_text(&cmd, SEQUENTIAL_TIMEOUT))),
            Run::Done { code, stderr, .. } if code != 0 => return Err(runtime(failure_text(&stderr, "FFmpeg sequential MPEG-TS extraction", code))),
            Run::Done { .. } => {}
        }
        for (idx, done) in captured.iter_mut().enumerate() {
            host.validate_jpeg(&frame_path(idx))?;
            *done = true;
        }
        let _ = host.progress(COUNT, COUNT);
        if let Some(Err((class, text))) = host.poster(&frame_path(COUNT / 2)) {
            host.log(&format!("Sequential MPEG-TS poster publish failed for {}: {class}: {}", opts.display_name, text.chars().take(240).collect::<String>()));
        }
    } else {
        for batch_start in (0..COUNT).step_by(4) {
            let batch: Vec<(usize, f64)> = (batch_start..(batch_start + 4).min(COUNT)).map(|i| (i, targets[i])).collect();
            // the batch's captures, `workers` at a time, their results taken as they finish
            let results: Vec<Captured> = if workers <= 1 {
                batch.iter().map(|&(i, t)| capture(i, t)).collect()
            } else {
                let (tx, rx) = std::sync::mpsc::channel();
                let next = std::sync::atomic::AtomicUsize::new(0);
                std::thread::scope(|scope| {
                    for _ in 0..workers {
                        let (tx, next, batch, capture) = (tx.clone(), &next, &batch, &capture);
                        scope.spawn(move || loop {
                            let at = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            let Some(&(i, t)) = batch.get(at) else { break };
                            let _ = tx.send(capture(i, t));
                        });
                    }
                });
                drop(tx);
                rx.into_iter().collect()
            };
            for result in results {
                let (idx, ok, err) = result?;
                captured[idx] = ok;
                if ok && !poster_published {
                    match host.poster(&frame_path(idx)) {
                        None => {}
                        Some(Ok(published)) => poster_published = published,
                        Some(Err((class, text))) => {
                            host.log(&format!("Provisional poster publish failed for {}: {class}: {}", opts.display_name, text.chars().take(240).collect::<String>()))
                        }
                    }
                }
                if !ok {
                    let err = err.unwrap_or_default();
                    let reason = if err.is_empty() { "capture failed".to_string() } else { err.clone() };
                    let short: String = reason.split(is_py_space).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ").chars().take(300).collect();
                    host.log(&format!("Snapshot frame {:02}/36 failed for {}: {short}", idx + 1, opts.display_name));
                    errors.push((idx, err));
                } else {
                    let _ = host.progress(captured.iter().filter(|c| **c).count(), COUNT);
                }
            }
            if batch_start == 0 && !captured[..4].iter().any(|c| *c) {
                let failed = (0..4).filter(|&i| !captured[i]).count();
                let first = errors.iter().find(|(i, _)| *i < 4).map_or("unknown error".to_string(), |(_, e)| e.clone());
                return Err(runtime(format!("Snapshot extraction stopped after first {failed} targets failed; first failure: {first}")));
            }
        }
    }
    let good = captured.iter().filter(|c| **c).count();
    if good != COUNT {
        return Err(runtime(format!("Only {good}/{COUNT} individual snapshot frames could be captured; {} failed", errors.len())));
    }
    let unique = host.count_distinct(&frame_dir);
    if unique < 4 {
        return Err(runtime(format!("Snapshot frame extraction collapsed to only {unique} distinct frames")));
    }
    let middle = frame_path(COUNT / 2);
    if let Some(parent) = opts.output.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| os_error(e, parent))?;
    }
    if resolved(opts.output) != resolved(&middle) {
        fs::copy(&middle, opts.output).map_err(|e| os_error(e, &middle))?;
    }
    let name = opts.output.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    host.print(&format!("Individual FFmpeg snapshots created: {good}/{COUNT}; {unique} distinct; {name}"));
    Ok(opts.output.to_path_buf())
}
