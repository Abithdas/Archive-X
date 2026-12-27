//! The sender's retries and upload stages (`engines/telegram_sender.py`, "Retries and upload stages"; `flood_wait_seconds` of
//! `engines/media_utils.py`).
//!
//! - [`retry`]: a short Telegram fault is tried again after a growing pause; a FloodWait of up to [`FLOODWAIT_INLINE_MAX_SECONDS`] is
//!   waited out (one second more than asked), a longer one goes back to the caller at once.
//! - [`await_upload_stage`]: while Telegram finishes an upload (registers the cover, makes the message), the job's status says so every
//!   15 seconds, so the watchdog does not take a slow answer for a stalled upload.
//! - [`UploadLedger`]: a failed upload keeps its file id and its acknowledged parts for 15 minutes, so a retry continues from the last
//!   good part instead of sending a large file again.
//! - [`is_missing_or_expired_upload`]: Telegram dropped the parts, and the upload has to start clean.
//!
//! Python read the clock, slept and drew random numbers itself; here the caller gives them, so the tests can drive them.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, UNIX_EPOCH};

use regex::Regex;

use crate::TelegramError;

/// The longest FloodWait a send waits out itself; a longer one is the caller's to schedule.
pub const FLOODWAIT_INLINE_MAX_SECONDS: i64 = 90;
/// `UPLOAD_PART_BYTES`: one part of an upload.
pub const UPLOAD_PART_BYTES: i64 = 512 * 1024;
/// `UPLOAD_SMALL_FILE_BYTES`: a file up to this size is sent with `saveFilePart`, a larger one with `saveBigFilePart`.
pub const UPLOAD_SMALL_FILE_BYTES: i64 = 10 * 1024 * 1024;
/// `UPLOAD_PART_STALL_SECONDS`: a part with no answer for this long is sent again.
pub const UPLOAD_PART_STALL_SECONDS: f64 = 75.0;
/// `UPLOAD_PART_MAX_ATTEMPTS`
pub const UPLOAD_PART_MAX_ATTEMPTS: i64 = 10;
/// `UPLOAD_MAX_WORKERS`: the hard ceiling of parallel parts; the governor applies the live limit.
pub const UPLOAD_MAX_WORKERS: i64 = 32;
/// `UPLOAD_RESUME_TTL_SECONDS`: how long a failed upload's parts are kept for a retry.
pub const UPLOAD_RESUME_TTL_SECONDS: f64 = 900.0;

/// What [`retry`] needs to know of an error.
pub trait Fault: std::fmt::Display {
    /// The FloodWait the error carries as a number (Python's `exc.seconds`), 0 when none.
    fn seconds(&self) -> i64 {
        0
    }
}

impl Fault for TelegramError {
    fn seconds(&self) -> i64 {
        match self {
            TelegramError::FloodWait { seconds } => i64::from(*seconds),
            _ => 0,
        }
    }
}

fn flood_patterns() -> &'static [Regex; 2] {
    static P: OnceLock<[Regex; 2]> = OnceLock::new();
    P.get_or_init(|| [Regex::new(r"(?i)FLOOD(?:_PREMIUM)?_WAIT[_ ]([0-9]+)").unwrap(), Regex::new(r"(?i)a\s+wait\s+of\s+([0-9]+)\s+seconds?").unwrap()])
}

/// `flood_wait_seconds(exc)`: the seconds the error carries, else the first `FLOOD_WAIT_X` or "a wait of X seconds" in its text, else 0.
/// (Python's `\d` also takes other scripts' digits; Telegram writes ASCII ones.)
pub fn flood_wait_seconds<E: Fault + ?Sized>(e: &E) -> i64 {
    let seconds = e.seconds();
    if seconds > 0 {
        return seconds;
    }
    let text = e.to_string();
    for p in flood_patterns() {
        if let Some(m) = p.captures(&text) {
            // Python's int has no limit: a number too large for i64 is still far more than any wait sent inline
            return m[1].parse().unwrap_or(i64::MAX);
        }
    }
    0
}

/// A pause the caller makes (`asyncio.sleep`).
pub trait Pause {
    fn sleep(&self, seconds: f64) -> impl Future<Output = ()> + Send;
}

/// Pauses on Tokio's clock.
pub struct TokioPause;

impl Pause for TokioPause {
    async fn sleep(&self, seconds: f64) {
        tokio::time::sleep(Duration::from_secs_f64(seconds.max(0.0))).await;
    }
}

/// `_retry(coro_factory, attempts, base_delay=, max_delay=, stop_if=)`: tries `attempt` up to `attempts` times (at least once). Between
/// two tries it pauses `min(max_delay, base_delay × 2^i)`, or, on a FloodWait, its seconds and one more (and tells `on_flood`). An error
/// `stop_if` accepts, a FloodWait over [`FLOODWAIT_INLINE_MAX_SECONDS`] and the last try's error go back to the caller.
pub async fn retry<T, E, F, Fut>(
    mut attempt: F,
    attempts: i64,
    base_delay: f64,
    max_delay: f64,
    stop_if: Option<&(dyn Fn(&E) -> bool + Sync)>,
    pause: &impl Pause,
    on_flood: &mut (dyn FnMut(i64) + Send),
) -> Result<T, E>
where
    E: Fault,
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let attempts = attempts.max(1);
    let mut i: i64 = 0;
    loop {
        let e = match attempt().await {
            Ok(v) => return Ok(v),
            Err(e) => e,
        };
        if stop_if.is_some_and(|stop| stop(&e)) {
            return Err(e);
        }
        let flood = flood_wait_seconds(&e);
        if flood > FLOODWAIT_INLINE_MAX_SECONDS || i >= attempts - 1 {
            return Err(e);
        }
        let wait = if flood > 0 { (flood + 1) as f64 } else { max_delay.min(base_delay * 2f64.powi(i.min(1024) as i32)) };
        if flood > 0 {
            on_flood(flood);
        }
        pause.sleep(wait).await;
        i += 1;
    }
}

/// `_await_upload_stage(factory, status_callback, stage, interval_seconds=)`: runs `work`, saying `stage` first and then, every
/// `interval` seconds it is still running, `Still waiting for Telegram: {stage} ({elapsed}s)`. Without `status` it only runs `work`.
/// Dropping the returned future drops `work` too (Python cancelled the task).
pub async fn await_upload_stage<T>(work: impl Future<Output = T>, status: Option<&mut (dyn FnMut(&str) + Send)>, stage: &str, interval: f64) -> T {
    let Some(status) = status else { return work.await };
    status(stage);
    let started = tokio::time::Instant::now();
    let step = Duration::from_secs_f64(interval.max(0.001));
    tokio::pin!(work);
    loop {
        match tokio::time::timeout(step, &mut work).await {
            Ok(v) => return v,
            Err(_) => {
                let elapsed = (started.elapsed().as_secs_f64() as i64).max(1);
                status(&format!("Still waiting for Telegram: {stage} ({elapsed}s)"));
            }
        }
    }
}

/// `_signed_random_file_id()`: 64 random bits read as an MTProto `long`.
pub fn signed_file_id(bits: u64) -> i64 {
    bits as i64
}

/// Which upload an entry of the [`UploadLedger`] is for: the file's real path, size and modified time, the part size and whether it
/// goes as a big file.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct UploadKey {
    pub path: PathBuf,
    pub size: i64,
    pub mtime_ns: i128,
    pub part_bytes: i64,
    pub big: bool,
}

/// An upload that can be continued: its file id and the parts Telegram acknowledged.
#[derive(Clone, Debug, PartialEq)]
pub struct UploadEntry {
    pub file_id: i64,
    pub confirmed: BTreeSet<i64>,
    touched: f64,
}

/// `_UPLOAD_LEDGER`, as one value the app owns.
#[derive(Default, Debug)]
pub struct UploadLedger {
    entries: HashMap<UploadKey, UploadEntry>,
}

fn mtime_ns(meta: &std::fs::Metadata) -> i128 {
    match meta.modified().map(|t| t.duration_since(UNIX_EPOCH)) {
        Ok(Ok(d)) => d.as_nanos() as i128,
        Ok(Err(e)) => -(e.duration().as_nanos() as i128),
        Err(_) => 0,
    }
}

impl UploadLedger {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// `_upload_ledger_entry(path, file_size, is_big)`: the entry for this exact file at `now` (a monotonic clock, in seconds), made with
    /// a new file id from `random_bits` when there is none. Entries not touched for [`UPLOAD_RESUME_TTL_SECONDS`] are dropped first; a
    /// file that cannot be read is an error, as in Python.
    pub fn entry(&mut self, path: &Path, file_size: i64, big: bool, now: f64, random_bits: impl FnOnce() -> u64) -> std::io::Result<(UploadKey, &mut UploadEntry)> {
        self.entries.retain(|_, e| now - e.touched <= UPLOAD_RESUME_TTL_SECONDS);
        let meta = std::fs::metadata(path)?;
        let key = UploadKey { path: crate::local_videos::realpath(path), size: file_size, mtime_ns: mtime_ns(&meta), part_bytes: UPLOAD_PART_BYTES, big };
        let entry = self
            .entries
            .entry(key.clone())
            .or_insert_with(|| UploadEntry { file_id: signed_file_id(random_bits()), confirmed: BTreeSet::new(), touched: now });
        entry.touched = now;
        Ok((key, entry))
    }

    /// The entry of `key`, if it is still kept.
    pub fn get_mut(&mut self, key: &UploadKey) -> Option<&mut UploadEntry> {
        self.entries.get_mut(key)
    }

    /// Forget an upload (it went through, or Telegram dropped its parts).
    pub fn remove(&mut self, key: &UploadKey) {
        self.entries.remove(key);
    }
}

fn upload_patterns() -> &'static [Regex; 2] {
    static P: OnceLock<[Regex; 2]> = OnceLock::new();
    P.get_or_init(|| [Regex::new(r"FILE_PART(?:S)?(?:_\d+)?_(?:MISSING|EXPIRED)").unwrap(), Regex::new(r"FILEPART(?:S)?(?:\d+)?(?:MISSING|EXPIRED)").unwrap()])
}

/// `_is_missing_or_expired_upload(exc)`, given the error's type name and text: Telegram no longer has the upload's parts.
pub fn is_missing_or_expired_upload(type_name: &str, text: &str) -> bool {
    let text = format!("{type_name} {text}").to_uppercase();
    let compact: String = text.chars().filter(|c| c.is_ascii_uppercase() || c.is_ascii_digit()).collect();
    let [spaced, packed] = upload_patterns();
    spaced.is_match(&text)
        || packed.is_match(&compact)
        || text.contains("FILE PART MISSING")
        || text.contains("FILE PART EXPIRED")
        || compact.contains("FILEPARTSINVALID")
        || text.contains("UPLOAD FILE EXPIRED")
}
