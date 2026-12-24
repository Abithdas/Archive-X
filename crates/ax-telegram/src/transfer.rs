//! Where a transfer's time goes, and how fast it runs: `engines/transfer_timing.py` and `engines/transfer_progress.py`.
//!
//! - [`ItemClock`]: the steps of one transferred video (refresh the source, copy it with its cover, post the contact sheet, verify,
//!   delete the source, confirm), each with the time it took. Time a video spends waiting for the others of its batch is left out
//!   ([`ItemClock::pause`], [`ItemClock::resume`]).
//! - [`TransferTimer`]: the job's totals: the average per video, each step's share, the batches, the contact sheets uploaded once,
//!   and the flood waits. They tell whether a transfer is slow because of the app's own round trips or because of Telegram's limits.
//! - [`RollingTransferProgress`]: the speed of the last ~10 seconds and the time left. Both stay unknown until two seconds of new
//!   bytes have come, and a long stall (a flood wait) starts the window again, so the estimate is never wildly optimistic.
//!
//! Times are seconds on a monotonic clock, given by the caller (Python read `time.monotonic` itself).

use serde_json::{json, Map, Value};

/// The steps, in the order a transfer takes them.
pub const ORDER: [&str; 9] = ["refresh", "prepare", "cover", "copy", "picture", "verify", "bookkeeping", "delete", "confirm"];

/// What the texts call a step.
pub fn label(step: &str) -> &str {
    match step {
        "refresh" => "refresh source",
        "prepare" => "prepare/caption",
        "cover" => "cover",
        "copy" => "copy video",
        "picture" => "post picture",
        "verify" => "verify",
        "bookkeeping" => "records",
        "delete" => "delete source",
        "confirm" => "confirm delete",
        other => other,
    }
}

/// Python's `round(x, digits)`: the nearest number of that many decimals (the decimal text of the binary value, ties to even).
pub fn py_round(x: f64, digits: usize) -> f64 {
    format!("{x:.digits$}").parse().unwrap_or(x)
}

/// Seconds by step, in the order the steps first came.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Steps(Vec<(String, f64)>);

impl Steps {
    fn add(&mut self, step: &str, seconds: f64) {
        match self.0.iter_mut().find(|(k, _)| k == step) {
            Some((_, v)) => *v += seconds,
            None => self.0.push((step.to_string(), seconds)),
        }
    }

    pub fn get(&self, step: &str) -> f64 {
        self.0.iter().find(|(k, _)| k == step).map(|(_, v)| *v).unwrap_or(0.0)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, f64)> {
        self.0.iter().map(|(k, v)| (k.as_str(), *v))
    }

    /// From `0.0`, as Python's `sum` (Rust's `sum` of no floats is `-0.0`, which prints as `-0.0 s`).
    pub fn total(&self) -> f64 {
        self.0.iter().fold(0.0, |total, (_, v)| total + v)
    }
}

/// The steps of one video. [`ItemClock::mark`] adds the time since the last mark to a step.
#[derive(Clone, Debug)]
pub struct ItemClock {
    pub steps: Steps,
    last: Option<f64>,
    pub flood_seconds: f64,
}

impl ItemClock {
    pub fn new(now: f64) -> Self {
        Self { steps: Steps::default(), last: Some(now), flood_seconds: 0.0 }
    }

    /// The time since the last mark goes to `step` (none after a pause: the clock only starts again).
    pub fn mark(&mut self, step: &str, now: f64) {
        if let Some(last) = self.last {
            self.steps.add(step, (now - last).max(0.0));
        }
        self.last = Some(now);
    }

    pub fn add(&mut self, step: &str, seconds: f64) {
        self.steps.add(step, seconds.max(0.0));
    }

    /// The video waits for others: the time until [`ItemClock::resume`] goes to no step.
    pub fn pause(&mut self) {
        self.last = None;
    }

    pub fn resume(&mut self, now: f64) {
        self.last = Some(now);
    }

    pub fn total(&self) -> f64 {
        self.steps.total()
    }

    /// `5.8 s: refresh source 0.4 · copy video 3.6 · …`: the steps of a twentieth of a second or more, in the transfer's order, then
    /// any other step in the order it came.
    pub fn text(&self) -> String {
        let mut parts: Vec<String> = ORDER.iter().filter(|k| self.steps.get(k) >= 0.05).map(|k| format!("{} {:.1}", label(k), self.steps.get(k))).collect();
        parts.extend(self.steps.iter().filter(|(k, v)| !ORDER.contains(k) && *v >= 0.05).map(|(k, v)| format!("{k} {v:.1}")));
        if parts.is_empty() {
            format!("{:.1} s", self.total())
        } else {
            format!("{:.1} s: {}", self.total(), parts.join(" · "))
        }
    }
}

/// One step of the job's summary.
#[derive(Clone, Debug, PartialEq)]
pub struct StepSummary {
    pub step: String,
    pub average_seconds: f64,
    pub share_percent: f64,
}

/// The job's totals ([`TransferTimer::summary`]).
#[derive(Clone, Debug, PartialEq)]
pub struct TimerSummary {
    pub videos: u64,
    pub failed: u64,
    pub average_seconds: f64,
    /// The longest first; equal ones in the order they came.
    pub steps: Vec<StepSummary>,
    pub flood_waits: u64,
    pub flood_wait_seconds: f64,
    pub batches: u64,
    pub average_batch: f64,
    pub sheet_uploaded_once: u64,
    pub sheet_upload_refused: u64,
}

impl TimerSummary {
    pub fn to_json(&self) -> Value {
        let steps: Map<String, Value> = self.steps.iter().map(|s| (s.step.clone(), json!({"average_seconds": s.average_seconds, "share_percent": s.share_percent}))).collect();
        json!({
            "videos": self.videos, "failed": self.failed, "average_seconds": self.average_seconds, "steps": steps,
            "flood_waits": self.flood_waits, "flood_wait_seconds": self.flood_wait_seconds, "batches": self.batches,
            "average_batch": self.average_batch, "sheet_uploaded_once": self.sheet_uploaded_once, "sheet_upload_refused": self.sheet_upload_refused,
        })
    }
}

/// The totals of a transfer job (Python's module-wide `TIMER`).
#[derive(Clone, Debug, Default)]
pub struct TransferTimer {
    items: u64,
    failed: u64,
    totals: Steps,
    flood_count: u64,
    flood_seconds: f64,
    batches: u64,
    batch_items: i64,
    reuse_ok: u64,
    reuse_refused: u64,
}

impl TransferTimer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// The contact sheet was uploaded once for both its messages (`ok`), or Telegram refused the second use and it was uploaded again.
    pub fn reuse(&mut self, ok: bool) {
        if ok {
            self.reuse_ok += 1;
        } else {
            self.reuse_refused += 1;
        }
    }

    /// Telegram asked to wait `seconds` before the next call.
    pub fn flood(&mut self, seconds: f64) {
        self.flood_count += 1;
        self.flood_seconds += seconds.max(0.0);
    }

    pub fn batch(&mut self, size: i64) {
        self.batches += 1;
        self.batch_items += size;
    }

    /// A video is done: its steps count when it went through, only the failure when not.
    pub fn finish(&mut self, clock: &ItemClock, ok: bool) {
        if !ok {
            self.failed += 1;
            return;
        }
        self.items += 1;
        for (step, seconds) in clock.steps.iter() {
            self.totals.add(step, seconds);
        }
    }

    pub fn summary(&self) -> TimerSummary {
        let n = self.items.max(1) as f64;
        let total = self.totals.total();
        let mut order: Vec<(&str, f64)> = self.totals.iter().collect();
        order.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        TimerSummary {
            videos: self.items,
            failed: self.failed,
            average_seconds: if self.items > 0 { py_round(total / n, 2) } else { 0.0 },
            steps: order
                .into_iter()
                .map(|(step, seconds)| StepSummary {
                    step: step.to_string(),
                    average_seconds: py_round(seconds / n, 2),
                    share_percent: if total != 0.0 { py_round(seconds * 100.0 / total, 1) } else { 0.0 },
                })
                .collect(),
            flood_waits: self.flood_count,
            flood_wait_seconds: py_round(self.flood_seconds, 1),
            batches: self.batches,
            average_batch: if self.batches > 0 { py_round(self.batch_items as f64 / self.batches as f64, 1) } else { 0.0 },
            sheet_uploaded_once: self.reuse_ok,
            sheet_upload_refused: self.reuse_refused,
        }
    }

    /// The job in one line, for the log and the job's detail.
    pub fn text(&self) -> String {
        let s = self.summary();
        if s.videos == 0 {
            return "no video finished yet".into();
        }
        let steps: Vec<String> = s
            .steps
            .iter()
            .filter(|step| step.average_seconds >= 0.05)
            .map(|step| format!("{} {:.1} s ({:.0}%)", label(&step.step), step.average_seconds, step.share_percent))
            .collect();
        let mut line = format!("{} video(s), {:.1} s each on average: {}", s.videos, s.average_seconds, steps.join(" · "));
        if s.sheet_uploaded_once > 0 || s.sheet_upload_refused > 0 {
            line += &format!("; contact sheet uploaded once for {} video(s)", s.sheet_uploaded_once);
            if s.sheet_upload_refused > 0 {
                line += &format!(", Telegram refused the shared upload {} time(s) (back to two uploads)", s.sheet_upload_refused);
            }
        }
        if s.flood_waits > 0 {
            line += &format!("; Telegram asked to slow down {} time(s), {:.0} s in all", s.flood_waits, s.flood_wait_seconds);
        }
        line
    }
}

const MIB: f64 = 1024.0 * 1024.0;

/// `12:34`, `1:02:03`, or `--:--` while the time left is not known.
pub fn format_eta(seconds: Option<f64>) -> String {
    let Some(seconds) = seconds else { return "--:--".into() };
    let value = seconds.max(0.0) as i64;
    if value >= 3600 {
        format!("{}:{:02}:{:02}", value / 3600, (value % 3600) / 60, value % 60)
    } else {
        format!("{:02}:{:02}", value / 60, value % 60)
    }
}

/// `123 bytes`, `1.50 KB`, … `3072.00 TB`.
pub fn format_size(bytes: f64) -> String {
    let mut value = bytes.max(0.0);
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    for (i, unit) in UNITS.iter().enumerate() {
        if value < 1024.0 || i == UNITS.len() - 1 {
            return if *unit == "B" { format!("{} bytes", value as i64) } else { format!("{value:.2} {unit}") };
        }
        value /= 1024.0;
    }
    unreachable!("the last unit answers")
}

/// What [`RollingTransferProgress::update`] answers.
#[derive(Clone, Debug, PartialEq)]
pub struct Progress {
    pub percent: f64,
    pub current: i64,
    pub total: i64,
    pub remaining: i64,
    /// Unknown until enough new bytes have come.
    pub rate_bytes_per_second: Option<f64>,
    pub eta_seconds: Option<i64>,
    pub average_mib_per_second: f64,
    pub elapsed_seconds: f64,
}

impl Progress {
    pub fn rate_mib_per_second(&self) -> Option<f64> {
        self.rate_bytes_per_second.map(|r| r / MIB)
    }

    pub fn eta_label(&self) -> String {
        format_eta(self.eta_seconds.map(|s| s as f64))
    }

    pub fn to_json(&self) -> Value {
        json!({
            "percent": self.percent, "current": self.current, "total": self.total, "remaining": self.remaining,
            "rate_mib_per_second": self.rate_mib_per_second(), "rate_bytes_per_second": self.rate_bytes_per_second,
            "eta_seconds": self.eta_seconds, "eta_label": self.eta_label(),
            "average_mib_per_second": self.average_mib_per_second, "elapsed_seconds": self.elapsed_seconds,
        })
    }
}

/// The speed of the last `window` seconds (at least 2) and the time left, known once `minimum` seconds (at least 1) of new bytes
/// have come.
#[derive(Clone, Debug)]
pub struct RollingTransferProgress {
    window: f64,
    minimum: f64,
    started_at: f64,
    pub finished_at: Option<f64>,
    samples: std::collections::VecDeque<(f64, i64)>,
    last_bytes: i64,
    total: i64,
}

impl RollingTransferProgress {
    /// Python's defaults are a window of 10 s and a minimum of 2 s.
    pub fn new(window: f64, minimum: f64, now: f64) -> Self {
        Self { window: window.max(2.0), minimum: minimum.max(1.0), started_at: now, finished_at: None, samples: Default::default(), last_bytes: -1, total: 0 }
    }

    /// A sample: `current` of `total` bytes at `now`.
    pub fn update(&mut self, current: i64, total: i64, now: f64) -> Progress {
        let total = total.max(0);
        let mut current = current.max(0);
        if total > 0 {
            current = current.min(total);
        }
        if self.last_bytes >= 0 && current < self.last_bytes {
            self.samples.clear();
        }
        if current != self.last_bytes || self.samples.is_empty() {
            self.samples.push_back((now, current));
        }
        self.last_bytes = current;
        self.total = total;
        let cutoff = now - self.window;
        // no average across a long stall: the first sample after a quiet window is a new start
        if self.samples.len() > 1 && now - self.samples[self.samples.len() - 2].0 > self.window {
            let latest = *self.samples.back().expect("two samples");
            self.samples.clear();
            self.samples.push_back(latest);
        }
        while self.samples.len() > 1 && self.samples[1].0 < cutoff {
            self.samples.pop_front();
        }
        let mut rate = None;
        if self.samples.len() >= 2 {
            let (first_at, first_bytes) = self.samples[0];
            let elapsed = now - first_at;
            let delta = current - first_bytes;
            if elapsed >= self.minimum && delta > 0 {
                rate = Some(delta as f64 / elapsed);
            }
        }
        let remaining = (total - current).max(0);
        let eta = rate.filter(|r| *r > 0.0).map(|r| (remaining as f64 / r) as i64);
        Progress {
            percent: if total > 0 { 100.0 * current as f64 / total as f64 } else { 0.0 },
            current,
            total,
            remaining,
            rate_bytes_per_second: rate,
            eta_seconds: eta,
            average_mib_per_second: current as f64 / (now - self.started_at).max(0.001) / MIB,
            elapsed_seconds: (now - self.started_at).max(0.0),
        }
    }

    /// The last sample (the last bytes and total unless given), with the time since the start and the average over all of it.
    pub fn finish(&mut self, current: Option<i64>, total: Option<i64>, now: f64) -> Progress {
        self.finished_at = Some(now);
        let current = current.unwrap_or(self.last_bytes);
        let total = total.unwrap_or(self.total);
        let mut value = self.update(current, total, now);
        value.elapsed_seconds = (now - self.started_at).max(0.001);
        value.average_mib_per_second = current.max(0) as f64 / value.elapsed_seconds / MIB;
        value
    }
}
