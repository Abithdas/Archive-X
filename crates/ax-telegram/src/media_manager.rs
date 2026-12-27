//! The Telegram Media Manager's host side and shared helpers (`media_manager/runner.py`, and the helpers at the top of
//! `media_manager/telegram_media_manager.py`).
//!
//! The Media Manager is a console program: it prints its progress and asks its questions through `print` and `input`. The runner hosts
//! it inside the app; [`Console`] is the runner's bridge: what was printed, cut into lines (a carriage return keeps only what follows it),
//! the line still being written (`live`), the question waiting for an answer (`prompt`), and the job's progress read from the lines
//! (`ITEM 17/116`, `PROCESS 3/10`, `[PREFETCH] 5/9`, `MOVE COMPLETE`).
//!
//! The progress numbers are read from ASCII digits only. Python's `\d` also takes other scripts' digits, but the Media Manager prints its
//! counts from Python integers, which are always ASCII.

use std::collections::{BTreeSet, VecDeque};
use std::sync::OnceLock;

use ax_config::pyfmt::{is_py_space, py_float_str, py_int_str};
use regex::Regex;
use serde_json::{json, Value};

/// `MODES`: each workflow's name and what it does.
pub const MODES: [(&str, &str, &str); 9] = [
    (
        "TRANSFER",
        "Transfer job",
        "choose VIDEO/FILE source and destination, orientation, source-channel count, then process one queued item at a time",
    ),
    ("DUPLICATE", "Duplicate job", "scan a channel for duplicate pairs/items and move the older copy to trash after verification"),
    ("CLEANUP", "Channel cleanup", "repair videos missing a companion thumbnail or metadata caption by creating a fresh VIDEO + thumbnail pair"),
    ("AUTO", "Smart Auto — all Telegram workflows", "legacy combined router, repair, and duplicate workflow"),
    // the older expert modes, kept for queued jobs
    ("1", "Content mover", "VIDEO/FILE source to VIDEO/FILE destination"),
    ("2", "Vertical / mobile mover", "portrait videos only"),
    ("3", "Channel organizer", "repair missing thumbnails, move orphan images to trash"),
    ("4", "Duplicate finder", "move older duplicates to trash"),
    ("5", "Smart router", "streamable / vertical / missing-thumbnail / file routing"),
];

/// A mode's name (`MODES.get(mode, ("", ""))[0]`).
pub fn mode_name(mode: &str) -> &'static str {
    MODES.iter().find(|(m, _, _)| *m == mode).map(|(_, name, _)| *name).unwrap_or("")
}

/// `str.strip()` with Python's whitespace.
fn strip(s: &str) -> &str {
    s.trim_matches(is_py_space)
}

/// `resolve_job_mode(job_type, detail)`: the workflow of a queued Media Manager job. A Telegram transfer queued by an older Transfer
/// page has no mode and is a transfer.
pub fn resolve_job_mode(job_type: &str, detail: &Value) -> Result<String, String> {
    let mode = match detail.get("mode") {
        Some(v) if ax_config::pyfmt::py_truthy(v) => strip(&crate::split::py_str(v)).to_uppercase(),
        _ => String::new(),
    };
    if !mode.is_empty() && MODES.iter().any(|(m, _, _)| *m == mode) {
        return Ok(mode);
    }
    if mode.is_empty() && strip(job_type).to_uppercase() == "TELEGRAM_TRANSFER" {
        return Ok("TRANSFER".into());
    }
    Err("Choose a Telegram Media Manager workflow".into())
}

fn re(pattern: &'static str, cell: &'static OnceLock<Regex>) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("a valid pattern"))
}

/// `_PROGRESS_RE`
fn progress_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(r"^\s*(?:PROCESS\s+|\[(?:ORPHAN\s+)?)([0-9][0-9,]*)\s*/\s*([0-9][0-9,]*)", &R)
}

/// `_PREFETCH_RE`
fn prefetch_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(r"^\s*\[PREFETCH\]\s*([0-9][0-9,]*)\s*/\s*([0-9][0-9,]*)", &R)
}

/// `_ITEM_RE`: `CHANNEL 1/1 | ITEM 17/116 | ...` starts the 17th file.
fn item_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(r"\bITEM\s+([0-9][0-9,]*)\s*/\s*([0-9][0-9,]*)", &R)
}

/// `_DECOR_RE`: a line of rules and nothing else.
fn decor(line: &str) -> bool {
    line.chars().all(|c| is_py_space(c) || "=-#_*~".contains(c))
}

/// `re.match(r"^\s*(MOVE|COPY) COMPLETE\b", line)`
fn move_complete(line: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    re(r"^\s*(MOVE|COPY) COMPLETE\b", &R).is_match(line)
}

/// `re.search(r"\bfailed\s*:\s*0\b", low)`
fn zero_failures(low: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    re(r"\bfailed\s*:\s*0\b", &R).is_match(low)
}

fn number(text: &str) -> i64 {
    text.replace(',', "").parse().unwrap_or(i64::MAX)
}

fn chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// What the console asks of the app.
pub trait ConsoleHost {
    /// `_keep_line(line)`: the line kept in `logs/transfer-console.log` as well.
    fn keep_line(&self, line: &str);
    /// `db.log(message, level)`; `None` when the runner has no database (nothing is logged).
    fn log(&self, message: &str, level: &str) -> Option<()>;
    /// `time.monotonic()`
    fn monotonic(&self) -> f64;
}

/// `MediaManagerRunner`'s console: the lines printed, the line being written, the question asked and the progress read.
#[derive(Debug, Clone, Default)]
pub struct Console {
    /// `(number, text)` of the last 4000 lines.
    pub lines: VecDeque<(i64, String)>,
    pub seq: i64,
    pub live: String,
    partial: String,
    pub prompt: String,
    pub completed: Option<i64>,
    pub total: Option<i64>,
    pub operation: String,
    item: i64,
    last_log: f64,
    /// `heartbeat_count`: one for each line and each question.
    pub heartbeats: i64,
}

impl Console {
    pub fn new() -> Self {
        Self::default()
    }

    /// `_commit(line)`: one finished line, and what it says of the progress.
    fn commit<H: ConsoleHost>(&mut self, host: &H, line: &str) {
        self.heartbeats += 1;
        let line = line.rsplit('\r').next().unwrap_or(line);
        let line = line.trim_end_matches(is_py_space).to_string();
        self.seq += 1;
        self.lines.push_back((self.seq, line.clone()));
        if self.lines.len() > 4000 {
            self.lines.pop_front();
        }
        host.keep_line(&line);
        let item = item_re().captures(&line);
        if let Some(c) = &item {
            self.item = number(&c[1]);
            let n = number(&c[2]);
            if n > 0 {
                self.completed = Some((self.item - 1).min(n).max(0));
                self.total = Some(n);
            }
        } else if line.contains("[PREFETCH COMPLETE]") {
            // the metadata pass is done; nothing has been moved yet
            self.completed = Some(0);
        } else if self.item != 0 && move_complete(&line) && self.total.is_some_and(|t| t != 0) {
            let total = self.total.unwrap_or(0);
            self.completed = Some(self.completed.unwrap_or(0).max(self.item.min(total)));
        }
        if item.is_none() {
            if let Some(c) = progress_re().captures(&line).or_else(|| prefetch_re().captures(&line)) {
                let (idx, tot) = (number(&c[1]), number(&c[2]));
                if tot > 0 {
                    let done = if line.to_lowercase().contains("already") || line.contains("PREFETCH") { idx } else { idx - 1 };
                    self.completed = Some(done.min(tot).max(0));
                    self.total = Some(tot);
                }
            }
        }
        let stripped = strip(&line);
        if !stripped.is_empty() && !decor(stripped) {
            self.operation = chars(stripped, 160);
            let low = stripped.to_lowercase();
            if low.starts_with("error") || chars(&low, 40).contains("failed") || low.starts_with("timeout") {
                let now = host.monotonic();
                if now - self.last_log > 2.0 {
                    let level = if zero_failures(&low) { "INFO" } else { "WARN" };
                    if host.log(&format!("Telegram Media Manager: {}", chars(stripped, 300)), level).is_some() {
                        self.last_log = now;
                    }
                }
            }
        }
    }

    /// `_print(*args, sep=, end=)`: `args` already as `str()` gives them.
    pub fn print<H: ConsoleHost>(&mut self, host: &H, args: &[&str], sep: &str, end: Option<&str>) {
        let text = args.join(sep) + end.unwrap_or("\n");
        let mut buf = std::mem::take(&mut self.partial) + &text;
        while let Some(i) = buf.find('\n') {
            let line = buf[..i].to_string();
            buf = buf[i + 1..].to_string();
            self.commit(host, &line);
        }
        self.live = if buf.is_empty() { String::new() } else { strip(buf.rsplit('\r').next().unwrap_or("")).to_string() };
        self.partial = buf;
    }

    /// The start of `_input(prompt)`: the question shown (with whatever was printed before it on the same line). Returns the text asked.
    pub fn ask(&mut self, prompt: &str) -> String {
        self.heartbeats += 1;
        let text = std::mem::take(&mut self.partial) + prompt;
        self.live.clear();
        let shown = strip(&text);
        self.prompt = if shown.is_empty() { "Enter a value".into() } else { shown.to_string() };
        text
    }

    /// The end of `_input`: the answer given to the question `text` ([`Console::ask`]'s), kept as a line of its own.
    pub fn answered<H: ConsoleHost>(&mut self, host: &H, text: &str, answer: &str) {
        self.prompt.clear();
        self.commit(host, &format!("{} {answer}", text.trim_end_matches(is_py_space)));
    }

    /// `snapshot(since)`'s console part: the lines after `since` (the last 1500 of them), the question, the live line and the progress.
    pub fn snapshot(&self, since: i64) -> Value {
        let lines: Vec<Value> = self.lines.iter().filter(|(n, _)| *n > since).map(|(n, t)| json!({"n": n, "t": t})).collect();
        let tail = lines[lines.len().saturating_sub(1500)..].to_vec();
        json!({"prompt": self.prompt, "live": self.live, "seq": self.seq, "lines": tail, "completed": self.completed, "total": self.total,
               "operation": self.operation})
    }
}

/// The Media Manager's `VIDEO_EXTENSIONS`: the names it takes for videos.
pub const VIDEO_EXTENSIONS: [&str; 38] = [
    ".mp4", ".m4v", ".m4p", ".mov", ".qt", ".mkv", ".mk3d", ".avi", ".divx", ".wmv", ".asf", ".flv", ".f4v", ".f4p", ".mpg", ".mpeg", ".mpe", ".mpv", ".m2v", ".mpeg1", ".mpeg2",
    ".webm", ".ts", ".mts", ".m2ts", ".m2t", ".3gp", ".3g2", ".vob", ".ogv", ".ogx", ".rm", ".rmvb", ".amv", ".mxf", ".roq", ".nsv", ".yuv",
];

/// `PurePosixPath(name).name`: the last part, `.` parts and trailing slashes left out.
pub fn path_name(name: &str) -> &str {
    name.split('/').rfind(|part| !part.is_empty() && *part != ".").unwrap_or("")
}

/// `(stem, suffix)` of a path's last part.
fn stem_suffix(name: &str) -> (&str, &str) {
    ax_core::split_names::stem_suffix(path_name(name))
}

/// `safe_video_name(message)`: a video's file name (`telegram_<id>.mp4` when it has none), with `.mp4` added when its extension is not
/// a video's.
pub fn safe_video_name(file_name: Option<&str>, message_id: i64) -> String {
    let mut name = match file_name {
        Some(n) if !n.is_empty() => n.to_string(),
        _ => format!("telegram_{message_id}.mp4"),
    };
    if !VIDEO_EXTENSIONS.contains(&stem_suffix(&name).1.to_lowercase().as_str()) {
        name.push_str(".mp4");
    }
    name
}

/// `source_thumbnail_filename_candidates(video_name)`: the names the uploader gives a video's thumbnail (`a.mp4.jpg`, `a.jpg`,
/// `a_mp4.jpg`), in lower case. `None` where Python raises (a name whose last part is empty, such as `/`).
pub fn source_thumbnail_filename_candidates(video_name: &str) -> Option<BTreeSet<String>> {
    let name = strip(video_name);
    if name.is_empty() {
        return Some(BTreeSet::new());
    }
    let last = path_name(name);
    if last.is_empty() {
        return None;
    }
    let (stem, suffix) = stem_suffix(name);
    let mut values = vec![format!("{name}.jpg"), format!("{stem}.jpg")];
    if !suffix.is_empty() {
        values.push(format!("{stem}_{}.jpg", &suffix[1..]));
    }
    Some(values.iter().map(|v| strip(v).to_lowercase()).filter(|v| !v.is_empty()).collect())
}

/// `human_size(value)`: `12.3 MB`.
pub fn human_size(value: f64) -> String {
    let shown = |v: f64| {
        if v.is_nan() {
            "nan".to_string()
        } else if v.is_infinite() {
            if v > 0.0 {
                "inf".into()
            } else {
                "-inf".into()
            }
        } else {
            format!("{v:.1}")
        }
    };
    let mut value = value;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if value < 1024.0 || unit == "TB" {
            return format!("{} {unit}", shown(value));
        }
        value /= 1024.0;
    }
    unreachable!("TB answers")
}

/// `_ffmpeg_time_seconds(value)`: FFmpeg's progress time in seconds (`out_time_us` and `out_time_ms` are microseconds whatever their
/// names; `out_time` is `HH:MM:SS.micro`), 0 when it is not a time.
pub fn ffmpeg_time_seconds(value: &str) -> f64 {
    let value = strip(value);
    if value.is_empty() || value.to_uppercase() == "N/A" {
        return 0.0;
    }
    if value.contains(':') {
        let parts: Vec<&str> = value.split(':').collect();
        let [h, m, s] = parts.as_slice() else { return 0.0 };
        return match (py_int_str(h), py_int_str(m), py_float_str(s)) {
            (Ok(h), Ok(m), Ok(s)) => (h * 3600 + m * 60) as f64 + s,
            _ => 0.0,
        };
    }
    match py_float_str(value) {
        Ok(v) => (v / 1_000_000.0).max(0.0),
        Err(_) => 0.0,
    }
}
