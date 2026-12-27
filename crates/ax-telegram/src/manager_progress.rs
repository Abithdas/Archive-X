//! The media manager's progress reporters (`media_manager/telegram_media_manager.py`: `_manager_conversion_progress_callback`,
//! `_manager_download_progress_callback`, `progress_printer`, `upload_status_printer`, `ask_nonempty`).
//!
//! Each reporter keeps its own throttle: the job line and the terminal follow the transfer closely, the job's telemetry at most once a
//! second (a quarter of a second for the last sample), and the log every 5 percent. Telemetry needs the database and a job; the log
//! needs the database.

use serde_json::{json, Value};

use ax_config::pyfmt::py_strip;

use crate::media_manager::human_size;
use crate::mover_scan::thousands;
use crate::transfer::{py_round, RollingTransferProgress};

const MIB: f64 = 1024.0 * 1024.0;

/// Where a reporter's lines go.
pub trait ProgressSink {
    /// `print(line, end=end, flush=True)`
    fn print(&self, line: &str, end: &str);
    /// The runner's live line and operation (the first 200 characters), with a heartbeat; nothing without a runner. Its failure is
    /// noted and ignored.
    fn runner_line(&self, line: &str);
    /// `db.set_job_transfer_telemetry(job_id, telemetry, min_interval=)`; its failure is noted and ignored.
    fn telemetry(&self, job_id: &str, telemetry: &Value, min_interval: f64);
    /// `db.log(text, level, event=, job_id=, operation=, details=)`; its failure is noted and ignored.
    fn db_log(&self, text: &str, level: &str, event: &str, job_id: Option<&str>, operation: &str, details: &Value);
}

/// The first 200 characters, as `line[:200]` keeps them.
pub fn runner_text(line: &str) -> String {
    line.chars().take(200).collect()
}

/// `str(job_id or TRANSFER_JOB_ID or "").strip() or None`
fn job(job_id: Option<&str>) -> Option<String> {
    job_id.map(py_strip).filter(|j| !j.is_empty()).map(str::to_string)
}

/// `_manager_conversion_progress_callback(filename, db=, job_id=)`: the local MP4 conversion's 0..1 fractions.
#[derive(Clone, Debug)]
pub struct ConversionProgress {
    name: String,
    job_id: Option<String>,
    has_db: bool,
    started: f64,
    last: f64,
    pct: i64,
}

impl ConversionProgress {
    pub fn new(filename: Option<&str>, has_db: bool, job_id: Option<&str>, now: f64) -> Self {
        let name = filename.filter(|f| !f.is_empty()).unwrap_or("video").to_string();
        Self { name, job_id: job(job_id), has_db, started: now, last: 0.0, pct: -5 }
    }

    /// One fraction at `now`.
    pub fn update<S: ProgressSink>(&mut self, sink: &S, fraction: f64, now: f64) {
        let pct = (fraction.clamp(0.0, 1.0) * 100.0) as i64;
        let fin = pct >= 100;
        if !fin && now - self.last < 1.0 {
            return;
        }
        self.last = now;
        let elapsed = now - self.started;
        let eta = (fraction > 0.02).then_some(elapsed * (1.0 - fraction) / fraction);
        let eta_text = match eta {
            Some(e) => format!("{}:{:02}", (e / 60.0).floor() as i64, e.rem_euclid(60.0) as i64),
            None => "--:--".into(),
        };
        let line = format!("Converting to MP4 · {pct}% · ETA {eta_text} · {}", self.name);
        sink.runner_line(&runner_text(&line));
        if let (true, Some(job_id)) = (self.has_db, &self.job_id) {
            let telemetry = json!({
                "stage": "Converting to MP4", "current_item": self.name, "file_name": self.name, "direction": "convert",
                "bytes_done": pct, "bytes_total": 100, "eta_seconds": eta, "transfer_state": if fin { "complete" } else { "active" },
            });
            sink.telemetry(job_id, &telemetry, 1.0);
        }
        if fin || pct >= self.pct + 5 {
            self.pct = pct;
            sink.print(&line, "\n");
            if self.has_db {
                let details = json!({"filename": self.name, "percent": pct});
                sink.db_log(&line, "INFO", "telegram_transfer.conversion_progress", self.job_id.as_deref(), "Converting to MP4", &details);
            }
        }
    }
}

/// `_manager_download_progress_callback(filename, db=, job_id=)`: a large video download's bytes, its waits and its end.
#[derive(Clone, Debug)]
pub struct DownloadProgress {
    name: String,
    job_id: Option<String>,
    has_db: bool,
    meter: RollingTransferProgress,
    last_report: f64,
    last_logged_percent: i64,
    last_bytes: i64,
    last_total: i64,
    completion_logged: bool,
}

const DOWNLOAD: &str = "Telegram video download";

impl DownloadProgress {
    pub fn new(filename: Option<&str>, has_db: bool, job_id: Option<&str>, now: f64) -> Self {
        let name = filename.filter(|f| !f.is_empty()).unwrap_or("Telegram video").to_string();
        Self {
            name,
            job_id: job(job_id),
            has_db,
            meter: RollingTransferProgress::new(10.0, 2.0, now),
            last_report: 0.0,
            last_logged_percent: -5,
            last_bytes: 0,
            last_total: 0,
            completion_logged: false,
        }
    }

    fn log<S: ProgressSink>(&self, sink: &S, text: &str, level: &str, event: &str, details: Value) {
        if self.has_db {
            sink.db_log(text, level, event, self.job_id.as_deref(), DOWNLOAD, &details);
        }
    }

    /// `_store_telemetry(received=, total=, sample=, telemetry_state=, interval=)`: `sample` is the rate and the time left.
    fn store<S: ProgressSink>(&self, sink: &S, bytes: (Option<i64>, Option<i64>), sample: (Option<f64>, Option<i64>), state: Option<&str>, interval: f64) {
        let (Some(job_id), true) = (&self.job_id, self.has_db) else { return };
        let (rate, eta) = sample;
        let telemetry = json!({
            "stage": "Telegram download", "current_item": self.name, "file_name": self.name, "direction": "download",
            "bytes_done": bytes.0.unwrap_or(self.last_bytes), "bytes_total": bytes.1.unwrap_or(self.last_total),
            "rate_bytes_per_second": rate, "eta_seconds": eta,
            "transfer_state": state.unwrap_or(if rate.is_some() { "active" } else { "warming_up" }),
        });
        sink.telemetry(job_id, &telemetry, interval);
    }

    /// `progress(received, total)` at `now`.
    pub fn progress<S: ProgressSink>(&mut self, sink: &S, received: i64, total: i64, now: f64) {
        let sample = self.meter.update(received, total, now);
        let percent = sample.percent as i64;
        let rate = sample.rate_mib_per_second().unwrap_or(0.0);
        let eta = sample.eta_label();
        self.last_bytes = received;
        self.last_total = total;
        let fin = total != 0 && received >= total;
        let telemetry_state = fin.then_some("complete");
        self.store(sink, (Some(received), Some(total)), (sample.rate_bytes_per_second, sample.eta_seconds), telemetry_state, if fin { 0.25 } else { 1.0 });
        let operation = format!("Telegram transfer · video download {percent}% · {rate:.1} MB/s · ETA {eta}");
        if fin || now - self.last_report >= 0.25 {
            sink.runner_line(&runner_text(&format!("{operation} · {}", self.name)));
            sink.print(&format!("\r{operation} · {}", self.name), if fin { "\n" } else { "\r" });
            self.last_report = now;
        }
        if total != 0 && (fin || percent >= self.last_logged_percent + 5) {
            self.last_logged_percent = percent;
            let text = format!("{DOWNLOAD} {percent}% · {}/{} bytes · {rate:.1} MB/s · ETA {eta} · {}", thousands(received), thousands(total), self.name);
            let details = json!({
                "filename": self.name, "percent": percent, "bytes_received": received, "bytes_total": total,
                "bytes_remaining": (total - received).max(0), "rate_mib_per_second": py_round(rate, 2), "eta_seconds": sample.eta_seconds,
            });
            self.log(sink, &text, if fin { "SUCCESS" } else { "INFO" }, "telegram_transfer.video_download_progress", details);
        }
    }

    /// `progress.status(message, wait_seconds)`: Telegram asked to wait.
    pub fn status<S: ProgressSink>(&mut self, sink: &S, message: &str, wait_seconds: i64) {
        let text = if message.is_empty() { "Telegram asked to slow down" } else { message };
        sink.runner_line(&runner_text(&format!("{text} · {}", self.name)));
        sink.print(&format!("\r{text} · {}", self.name), "\r");
        self.store(sink, (None, None), (None, None), Some("paused"), 0.25);
        if wait_seconds != 0 {
            let details = json!({"filename": self.name, "wait_seconds": wait_seconds, "bytes_received": self.last_bytes, "bytes_total": self.last_total});
            self.log(sink, text, "WARN", "telegram_transfer.download_wait", details);
        }
    }

    /// `progress.complete(total_bytes)` at `now`; only the first call reports.
    pub fn complete<S: ProgressSink>(&mut self, sink: &S, total_bytes: Option<i64>, now: f64) {
        if self.completion_logged {
            return;
        }
        self.completion_logged = true;
        let received = total_bytes.unwrap_or(if self.last_total != 0 { self.last_total } else { self.last_bytes });
        let total = if received != 0 { received } else { self.last_total };
        let sample = self.meter.finish(Some(received), Some(total), now);
        self.store(sink, (Some(received), Some(total)), (sample.rate_bytes_per_second, sample.eta_seconds), Some("complete"), 0.25);
        let seconds = sample.elapsed_seconds.max(0.001);
        let average = sample.average_mib_per_second;
        let size = if received != 0 { human_size(received as f64) } else { "0 bytes".into() };
        let message = format!("Telegram download complete: {} — {size} in {seconds:.0} s ({average:.1} MB/s)", self.name);
        sink.runner_line(&runner_text(&message));
        sink.print(&message, "\n");
        let details = json!({
            "filename": self.name, "bytes_total": received, "elapsed_seconds": py_round(seconds, 2),
            "average_rate_mib_per_second": py_round(average, 2),
        });
        self.log(sink, &message, "SUCCESS", "telegram_transfer.video_download_complete", details);
    }
}

/// `progress_printer(label, with_rate=)`: the terminal's progress line, at most four times a second until the end.
#[derive(Clone, Debug)]
pub struct ProgressPrinter {
    label: String,
    with_rate: bool,
    start: f64,
    last: f64,
}

impl ProgressPrinter {
    pub fn new(label: &str, with_rate: bool, now: f64) -> Self {
        Self { label: label.into(), with_rate, start: now, last: now }
    }

    /// `cb(current, total)` at `now`: the line to print with `end=""`, if any.
    pub fn line(&mut self, current: i64, total: i64, now: f64) -> Option<String> {
        if now - self.last < 0.25 && current != total {
            return None;
        }
        self.last = now;
        let pct = if total != 0 { current as f64 / total as f64 * 100.0 } else { 0.0 };
        let mut line = format!("\r{}: {pct:6.2}% | {}/{}", self.label, human_size(current as f64), human_size(total as f64));
        if self.with_rate {
            let elapsed = (now - self.start).max(0.001);
            let done = current.max(0) as f64;
            let mib = done / elapsed / MIB;
            let remaining = (total - current).max(0) as f64;
            let eta = if total != 0 { (remaining / (done / elapsed).max(1.0)) as i64 } else { 0 };
            let eta_label = if eta >= 3600 { format!("{}:{:02}:{:02}", eta / 3600, (eta % 3600) / 60, eta % 60) } else { format!("{:02}:{:02}", eta / 60, eta % 60) };
            line.push_str(&format!(" | {mib:.1} MB/s | ETA {eta_label}"));
        }
        Some(line)
    }
}

/// `upload_status_printer(label)`: the line `cb(message, wait_seconds)` prints.
pub fn upload_status_line(label: &str, message: &str) -> String {
    format!("\n{label}: {message}")
}

/// `ask_nonempty(prompt)`: asks until the stripped answer is not empty.
pub fn ask_nonempty<E>(mut input: impl FnMut(&str) -> Result<String, E>, prompt: &str) -> Result<String, E> {
    loop {
        let answer = input(prompt)?;
        let answer = py_strip(&answer);
        if !answer.is_empty() {
            return Ok(answer.to_string());
        }
    }
}
