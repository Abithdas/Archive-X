//! Making a local video fit under the account's upload limit (`core/size_optimizer.py`'s `optimize_for_limit` and `_run_encode`).
//!
//! Only a file above the safe limit is encoded. The source is kept; the bitrate is sized from the limit and the duration, then up to
//! three more passes correct it when a pass comes out too big. A GPU encoder that fails on this source gives way to `libx264` for the
//! same pass. FFmpeg reports its progress, which is passed on every 3 seconds at most so the job is not taken for stalled.
//!
//! The maths and the command line are `ax_core::size_optimizer`. Choosing the encoder (`best_h264_encoder`, Phase 5's media tools)
//! and probing the source are the caller's.

use std::path::{Path, PathBuf};

use ax_core::size_optimizer::{effective_duration, encode_cmd, next_bitrate, target_video_bitrate, VideoInfo};
use serde_json::{json, Value};

use crate::media_names::stem_suffix;

pub const MAX_PASSES: i64 = 4;
/// How often progress is passed on, in seconds.
pub const REPORT_EVERY: f64 = 3.0;

/// One encode's progress lines turned into the job's text (`_run_encode`'s loop).
#[derive(Clone, Debug)]
pub struct ProgressMeter {
    duration: f64,
    label: String,
    started: f64,
    /// None until the first report: Python starts it at 0.0 on a monotonic clock, so its first report is at once.
    last_report: Option<f64>,
}

impl ProgressMeter {
    /// `started` and every `now` are one monotonic clock, in seconds.
    pub fn new(duration: f64, label: impl Into<String>, started: f64) -> Self {
        Self { duration, label: label.into(), started, last_report: None }
    }

    /// The text to report for one line FFmpeg printed (`-progress pipe:1`), if it is time to: `<label> · 42% · ETA 1m 05s`.
    pub fn line(&mut self, line: &str, now: f64) -> Option<String> {
        let line = line.trim();
        let (key, value) = line.split_once('=').unwrap_or((line, ""));
        if key != "out_time_us" && key != "out_time_ms" {
            return None;
        }
        // FFmpeg prints ASCII digits; both keys are in microseconds
        let digits = value.trim().trim_start_matches('-');
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let done = (value.trim().parse::<i64>().ok()? as f64 / 1_000_000.0).max(0.0);
        if self.last_report.is_some_and(|at| now - at < REPORT_EVERY) {
            return None;
        }
        self.last_report = Some(now);
        let pct = (100.0 * done / self.duration.max(1.0)).min(99.9);
        let elapsed = now - self.started;
        let eta = if pct > 0.5 { elapsed * (100.0 - pct) / pct } else { 0.0 };
        let eta_text = if eta != 0.0 { format!(" · ETA {}m {:02}s", (eta / 60.0).floor() as i64, (eta % 60.0).floor() as i64) } else { String::new() };
        Some(format!("{} · {pct:.0}%{eta_text}", self.label))
    }
}

/// How an encode ended.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EncodeOutcome {
    pub code: i32,
    pub stderr: String,
}

/// Runs one FFmpeg encode, passing on its progress (a test gives one that answers from a script).
pub trait Encoder {
    /// `label` begins each progress text; `duration` (seconds) sizes the percentage.
    fn encode(&self, cmd: &[String], duration: f64, label: &str, report: &mut dyn FnMut(String)) -> impl std::future::Future<Output = std::io::Result<EncodeOutcome>>;
}

/// The real FFmpeg. Dropping the encode (the job cancelled) stops FFmpeg.
pub struct FfmpegEncoder;

impl Encoder for FfmpegEncoder {
    async fn encode(&self, cmd: &[String], duration: f64, label: &str, report: &mut dyn FnMut(String)) -> std::io::Result<EncodeOutcome> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
        let mut command = tokio::process::Command::new(&cmd[0]);
        command
            .args(&cmd[1..])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        let mut child = command.spawn()?;
        let mut stderr = child.stderr.take().expect("piped");
        let errors = tokio::spawn(async move {
            let mut text = Vec::new();
            let _ = stderr.read_to_end(&mut text).await;
            String::from_utf8_lossy(&text).into_owned()
        });
        let clock = std::time::Instant::now();
        let mut meter = ProgressMeter::new(duration, label, 0.0);
        let mut lines = BufReader::new(child.stdout.take().expect("piped")).lines();
        while let Some(line) = lines.next_line().await? {
            if let Some(text) = meter.line(&line, clock.elapsed().as_secs_f64()) {
                report(text);
            }
        }
        let status = child.wait().await?;
        let stderr = errors.await.unwrap_or_default();
        Ok(EncodeOutcome { code: status.code().unwrap_or(-1), stderr })
    }
}

/// What the probe said of the source (`None` is unknown; the answer gives the resolution back as it was given).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SourceFacts {
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub fps: f64,
    pub duration: f64,
    /// The container's bitrate, for a source with no duration.
    pub bitrate: f64,
}

/// Why the video could not be made to fit.
#[derive(Debug)]
pub enum OptimizeError {
    /// FFmpeg failed (with the software encoder too), or four passes were all too big (Python's `RuntimeError`).
    Failed(String),
    Io(std::io::Error),
}

impl std::fmt::Display for OptimizeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(t) => f.write_str(t),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for OptimizeError {}

impl From<std::io::Error> for OptimizeError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn size_of(p: &Path) -> Option<i64> {
    std::fs::metadata(p).ok().map(|m| m.len() as i64)
}

/// The last `n` characters of a text.
fn tail(text: &str, n: usize) -> String {
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(n)).collect()
}

/// `optimize_for_limit`: the file to upload and what was done. A source already within `safe_limit_bytes` is returned as it is
/// (`{"optimized": false, "reason": "already-within-limit"}`); otherwise the passes write `<stem>.telegram_opt_<n>.mp4` into
/// `out_dir`, and the one that fits is kept, the others removed. `encoder` is the one chosen for this machine.
#[allow(clippy::too_many_arguments)]
pub async fn optimize_for_limit<E: Encoder>(
    runner: &E,
    ffmpeg: &str,
    src: &Path,
    out_dir: &Path,
    safe_limit_bytes: i64,
    facts: &SourceFacts,
    encoder: &str,
    report: &mut dyn FnMut(String),
) -> Result<(PathBuf, Value), OptimizeError> {
    let source_size = std::fs::metadata(src)?.len();
    let duration = effective_duration(facts.duration, facts.bitrate, source_size);
    if source_size as i64 <= safe_limit_bytes {
        return Ok((src.to_path_buf(), json!({"optimized": false, "reason": "already-within-limit"})));
    }
    let name = file_name(src);
    let stem = stem_suffix(&name).0.to_string();
    let video = VideoInfo { width: facts.width.unwrap_or(0), height: facts.height.unwrap_or(0), fps: facts.fps };
    let mut encoder = encoder.to_string();
    let mut bitrate = target_video_bitrate(duration, safe_limit_bytes, 128, 0.94);
    std::fs::create_dir_all(out_dir)?;
    let mut last: Option<PathBuf> = None;
    let mut history: Vec<Value> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut attempt = 0;
    while attempt < MAX_PASSES {
        let out = out_dir.join(format!("{stem}.telegram_opt_{}.mp4", attempt + 1));
        if out.exists() {
            std::fs::remove_file(&out)?;
        }
        let label = format!("Compressing {name}: pass {}/{MAX_PASSES} using {encoder} at ~{:.2} Mbps", attempt + 1, bitrate as f64 / 1e6);
        report(label.clone());
        let cmd = encode_cmd(ffmpeg, src, &out, video, &encoder, bitrate);
        let outcome = runner.encode(&cmd, duration, &label, report).await?;
        let made = size_of(&out).filter(|s| *s > 0);
        let Some(size) = made.filter(|_| outcome.code == 0) else {
            let text = tail(outcome.stderr.trim(), 400);
            errors.push(format!("{encoder}: {}", if text.is_empty() { format!("exit code {}", outcome.code) } else { text }));
            if encoder != "libx264" {
                // a GPU encoder that passed its start-up test can still refuse this source: the software one tries the same pass
                encoder = "libx264".into();
                continue;
            }
            return Err(OptimizeError::Failed(format!("FFmpeg could not compress the video: {}", errors.join(" | "))));
        };
        history.push(json!({"attempt": attempt + 1, "encoder": encoder, "bitrate": bitrate, "size_bytes": size}));
        last = Some(out.clone());
        attempt += 1;
        if size <= safe_limit_bytes {
            let prefix = format!("{stem}.telegram_opt_");
            for entry in std::fs::read_dir(out_dir)?.flatten() {
                let n = entry.file_name().to_string_lossy().into_owned();
                if n.starts_with(&prefix) && n.ends_with(".mp4") && entry.path() != out {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
            return Ok((
                out,
                json!({
                    "optimized": true, "encoder": encoder, "attempts": attempt, "history": history, "size_bytes": size,
                    "source_size_bytes": source_size, "target_bytes": safe_limit_bytes, "resolution": [facts.width, facts.height],
                }),
            ));
        }
        bitrate = next_bitrate(bitrate, safe_limit_bytes, size);
    }
    let last_size = last.as_deref().and_then(size_of).unwrap_or(0);
    Err(OptimizeError::Failed(format!(
        "Could not compress {name} below {safe_limit_bytes} bytes after {MAX_PASSES} passes; last size={last_size}. Choose Skip for this file to keep the original unchanged."
    )))
}
