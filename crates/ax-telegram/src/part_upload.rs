//! The sender's parallel, resumable upload (`engines/telegram_sender.py`, "Parallel upload transport": `_archive_x_upload_file`,
//! `_AdaptiveUploadGate`, `_read_upload_part`; `_md5_file`).
//!
//! A file goes up in 512 KiB parts under one file id: `saveFilePart` up to 10 MiB, `saveBigFilePart` above. Workers take the parts in
//! order; a part that fails is tried again on its own (a FloodWait waited out, other faults after a pause of 0.5 s doubling up to 8 s), and
//! ten failures of one part end the upload. Every acknowledged part is kept in the [`UploadLedger`], so a retry of the same file sends only
//! the parts Telegram does not have yet.
//!
//! Python's `_UploadConnectionPool` opened extra MTProto senders on the account's auth key so parts could travel on several connections.
//! Connections are the client's business here: a client that has several sends parts on them itself, and the governor's part of it (the
//! live limit of parts, the upload slot, the FloodWaits) is [`PartPacing`].

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;

use crate::safe_move::telegram_class;
use crate::send_retry::{
    flood_wait_seconds, Pause, UploadKey, UploadLedger, UPLOAD_MAX_WORKERS, UPLOAD_PART_BYTES, UPLOAD_PART_MAX_ATTEMPTS, UPLOAD_PART_STALL_SECONDS, UPLOAD_SMALL_FILE_BYTES,
};
use crate::{TelegramApi, TelegramError};

/// What the governor says about uploads.
pub trait PartPacing: Sync {
    /// Held while one part is sent (`governor.telegram_upload_slot()`).
    type Slot: Send;

    /// How many parts may be on their way at once (`upload_max_parts`): 1 to [`UPLOAD_MAX_WORKERS`], 4 without a governor.
    fn max_parts(&self) -> i64 {
        4
    }

    /// Wait for an upload slot.
    fn slot(&self) -> impl std::future::Future<Output = Self::Slot> + Send;

    /// A part went through (`note_upload_part_success`).
    fn part_succeeded(&self) {}

    /// Telegram asked uploads to wait (`note_upload_floodwait`); `request` is the error's class.
    fn flood_wait(&self, seconds: i64, request: &str) {
        let _ = (seconds, request);
    }
}

/// No governor: four parts at once, no slots.
pub struct NoPacing;

impl PartPacing for NoPacing {
    type Slot = ();

    async fn slot(&self) {}
}

/// The uploaded file, for the message that uses it (`InputFile` with its MD5 for a small file, `InputFileBig` for a big one).
#[derive(Clone, Debug, PartialEq)]
pub struct InputFile {
    pub id: i64,
    pub parts: i64,
    pub name: String,
    /// The file's MD5 (hex) for a small file; `None` for a big one.
    pub md5: Option<String>,
}

impl InputFile {
    pub fn big(&self) -> bool {
        self.md5.is_none()
    }
}

/// Why an upload did not go through (Python's exceptions, with their texts).
#[derive(Debug, Clone, PartialEq)]
pub enum UploadError {
    /// `FileNotFoundError`
    Missing(String),
    /// `RuntimeError`: the file is empty.
    Empty(String),
    /// `OSError`: the file could not be read.
    Io(String),
    /// `RuntimeError`: one part failed ten times; the text says which and why.
    Failed(String),
    /// `RuntimeError`: some parts were never acknowledged.
    Incomplete(String),
}

impl UploadError {
    /// Python's class of the error.
    pub fn py_class(&self) -> &'static str {
        match self {
            Self::Missing(_) => "FileNotFoundError",
            Self::Io(_) => "OSError",
            _ => "RuntimeError",
        }
    }
}

impl std::fmt::Display for UploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(t) | Self::Empty(t) | Self::Io(t) | Self::Failed(t) | Self::Incomplete(t) => f.write_str(t),
        }
    }
}

impl std::error::Error for UploadError {}

/// One try of one part that did not go through.
enum PartFault {
    Telegram(TelegramError),
    /// No answer in [`UPLOAD_PART_STALL_SECONDS`].
    Stalled,
    /// Telegram answered `false`.
    Rejected(String),
    Read(String),
}

impl PartFault {
    fn class(&self) -> &'static str {
        match self {
            Self::Telegram(e) => telegram_class(e),
            Self::Stalled => "TimeoutError",
            Self::Rejected(_) => "RuntimeError",
            Self::Read(_) => "OSError",
        }
    }

    fn text(&self) -> String {
        match self {
            Self::Telegram(e) => e.to_string(),
            Self::Stalled => String::new(),
            Self::Rejected(t) | Self::Read(t) => t.clone(),
        }
    }

    fn timed_out(&self) -> bool {
        matches!(self, Self::Stalled | Self::Telegram(TelegramError::Timeout))
    }

    fn flood(&self) -> i64 {
        match self {
            Self::Telegram(e) => flood_wait_seconds(e),
            _ => 0,
        }
    }
}

/// `_read_upload_part(stream, part_index, part_size, file_size)`
pub fn read_part(file: &mut File, part: i64, part_size: i64, file_size: i64) -> std::io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start((part * part_size) as u64))?;
    let expected = part_size.min((file_size - part * part_size).max(0)) as usize;
    let mut data = Vec::with_capacity(expected);
    file.by_ref().take(expected as u64).read_to_end(&mut data)?;
    if data.len() != expected {
        return Err(std::io::Error::other(format!("Could not read upload part {part}: expected {expected} bytes, read {}", data.len())));
    }
    Ok(data)
}

/// `_md5_file(path)`
pub fn md5_file(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut ctx = md5::Context::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ctx.consume(&buf[..n]);
    }
    Ok(format!("{:x}", ctx.compute()))
}

/// `_AdaptiveUploadGate`: at most the governor's live number of parts in flight, looked at again every 150 ms.
struct Gate<'a, P: PartPacing> {
    pacing: &'a P,
    active: Mutex<i64>,
    changed: Notify,
}

struct GateTicket<'g, 'a, P: PartPacing> {
    gate: &'g Gate<'a, P>,
}

impl<P: PartPacing> Drop for GateTicket<'_, '_, P> {
    fn drop(&mut self) {
        let mut active = self.gate.active.lock().unwrap_or_else(|p| p.into_inner());
        *active = (*active - 1).max(0);
        self.gate.changed.notify_waiters();
    }
}

impl<'a, P: PartPacing> Gate<'a, P> {
    fn limit(&self) -> i64 {
        self.pacing.max_parts().clamp(1, UPLOAD_MAX_WORKERS)
    }

    async fn enter(&self) -> GateTicket<'_, 'a, P> {
        loop {
            let notified = self.changed.notified();
            {
                let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
                if *active < self.limit() {
                    *active += 1;
                    return GateTicket { gate: self };
                }
            }
            let _ = tokio::time::timeout(Duration::from_millis(150), notified).await;
        }
    }
}

/// `(message, seconds to wait)`.
pub type StatusFn<'a> = dyn Fn(&str, i64) + Sync + 'a;
/// `(acknowledged bytes, file size)`.
pub type ProgressFn<'a> = dyn Fn(i64, i64) + Sync + 'a;

/// What one upload reports.
pub struct Report<'a> {
    /// `(acknowledged bytes, file size)` after each acknowledged part, and once more at the end.
    pub progress: Option<&'a ProgressFn<'a>>,
    /// `(message, seconds to wait)`: a resumed upload, a FloodWait, a stalled part.
    pub status: Option<&'a StatusFn<'a>>,
}

/// The file's part in the shared ledger and what this upload has acknowledged.
struct Shared<'l> {
    ledger: &'l Mutex<UploadLedger>,
    key: UploadKey,
    confirmed: Mutex<(BTreeSet<i64>, i64)>,
}

impl Shared<'_> {
    fn has(&self, part: i64) -> bool {
        self.confirmed.lock().unwrap_or_else(|p| p.into_inner()).0.contains(&part)
    }

    /// Mark `part` acknowledged; the bytes acknowledged so far, or `None` when it already was.
    fn confirm(&self, part: i64, len: i64) -> Option<i64> {
        let mut c = self.confirmed.lock().unwrap_or_else(|p| p.into_inner());
        if !c.0.insert(part) {
            return None;
        }
        c.1 += len;
        if let Some(entry) = self.ledger.lock().unwrap_or_else(|p| p.into_inner()).get_mut(&self.key) {
            entry.confirmed.insert(part);
        }
        Some(c.1)
    }
}

/// `_archive_x_upload_file(client, file_path, file_name=, progress_callback=, status_callback=)`: send `path` to Telegram in parts and
/// answer the uploaded file. `now` (a monotonic clock, in seconds) and `random_bits` are for the [`UploadLedger`], `pause` for the waits
/// between tries.
#[allow(clippy::too_many_arguments)]
pub async fn upload_file<T: TelegramApi, P: PartPacing>(
    api: &T,
    pacing: &P,
    ledger: &Mutex<UploadLedger>,
    now: f64,
    random_bits: impl FnOnce() -> u64,
    pause: &impl Pause,
    path: &Path,
    file_name: Option<&str>,
    report: &Report<'_>,
) -> Result<InputFile, UploadError> {
    let shown = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let meta = std::fs::metadata(path).ok().filter(|m| m.is_file());
    let Some(meta) = meta else {
        // as Python's Path prints it: `.` parts left out
        let shown_path: PathBuf = path.components().collect();
        return Err(UploadError::Missing(format!("Telegram upload source file does not exist: {}", shown_path.display())));
    };
    let file_size = meta.len() as i64;
    if file_size <= 0 {
        return Err(UploadError::Empty(format!("Telegram upload source is empty: {shown}")));
    }
    let part_count = (file_size + UPLOAD_PART_BYTES - 1) / UPLOAD_PART_BYTES;
    let big = file_size > UPLOAD_SMALL_FILE_BYTES;
    let name = file_name.filter(|n| !n.is_empty()).map(str::to_string).unwrap_or_else(|| shown.clone());
    let (key, file_id, confirmed) = {
        let mut l = ledger.lock().unwrap_or_else(|p| p.into_inner());
        let (key, entry) = l.entry(path, file_size, big, now, random_bits).map_err(|e| UploadError::Io(e.to_string()))?;
        (key, entry.file_id, entry.confirmed.clone())
    };
    let part_len = |i: i64| UPLOAD_PART_BYTES.min(file_size - i * UPLOAD_PART_BYTES);
    let confirmed_bytes: i64 = confirmed.iter().map(|&i| part_len(i)).sum();
    let resumed = confirmed.len() as i64;
    let shared = Shared { ledger, key: key.clone(), confirmed: Mutex::new((confirmed, confirmed_bytes)) };
    let queue: Mutex<std::collections::VecDeque<i64>> = Mutex::new((0..part_count).filter(|i| !shared.has(*i)).collect());
    let worker_count = UPLOAD_MAX_WORKERS.min((part_count - resumed).max(1));
    let failure: Mutex<Option<UploadError>> = Mutex::new(None);
    let abort = std::sync::atomic::AtomicBool::new(false);
    let aborted = || abort.load(std::sync::atomic::Ordering::SeqCst);
    let fail = |e: UploadError| {
        failure.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert(e);
        abort.store(true, std::sync::atomic::Ordering::SeqCst);
    };
    let gate = Gate { pacing, active: Mutex::new(0), changed: Notify::new() };
    let status = |message: &str, seconds: i64| {
        if let Some(s) = report.status {
            s(message, seconds);
        }
    };
    if resumed > 0 {
        status(&format!("Resuming upload from part {}/{part_count}", resumed + 1), 0);
    }

    let worker = || async {
        let file = match File::open(path) {
            Ok(f) => Arc::new(Mutex::new(f)),
            Err(e) => return fail(UploadError::Io(e.to_string())),
        };
        loop {
            let next = queue.lock().unwrap_or_else(|p| p.into_inner()).pop_front();
            let Some(part) = next else { return };
            if aborted() || shared.has(part) {
                continue;
            }
            let mut retries: i64 = 0;
            while !shared.has(part) {
                if aborted() {
                    break;
                }
                let fault = match send_part(api, pacing, &gate, &file, file_id, part, part_count, file_size, big).await {
                    Ok(len) => {
                        pacing.part_succeeded();
                        if let (Some(done), Some(progress)) = (shared.confirm(part, len), report.progress) {
                            progress(done, file_size);
                        }
                        break;
                    }
                    Err(f) => f,
                };
                let seconds = fault.flood();
                if seconds > 0 {
                    pacing.flood_wait(seconds, fault.class());
                    status(&format!("Telegram asked to slow down — resuming in {seconds}s"), seconds);
                    pause.sleep(seconds as f64).await;
                    retries += 1;
                } else {
                    retries += 1;
                    if fault.timed_out() {
                        status(&format!("Upload stalled at part {}/{part_count}; retrying that part", part + 1), 0);
                    }
                    if retries < UPLOAD_PART_MAX_ATTEMPTS {
                        pause.sleep(8f64.min(0.5 * 2f64.powi((retries - 1).min(4) as i32))).await;
                    }
                }
                if retries >= UPLOAD_PART_MAX_ATTEMPTS {
                    fail(UploadError::Failed(format!("Telegram upload failed for {shown}, part {}/{part_count}: {}: {}", part + 1, fault.class(), fault.text())));
                    break;
                }
            }
        }
    };
    futures_util::future::join_all((0..worker_count).map(|_| worker())).await;

    if let Some(e) = failure.into_inner().unwrap_or_else(|p| p.into_inner()) {
        return Err(e);
    }
    let done = shared.confirmed.lock().unwrap_or_else(|p| p.into_inner()).0.clone();
    if let Some(first) = (0..part_count).find(|i| !done.contains(i)) {
        let missing = (0..part_count).filter(|i| !done.contains(i)).count();
        return Err(UploadError::Incomplete(format!(
            "Telegram upload incomplete for {shown}: {missing} parts remain unconfirmed (first missing part {}/{part_count})",
            first + 1
        )));
    }
    // finished: a later upload of this file starts with a new id
    ledger.lock().unwrap_or_else(|p| p.into_inner()).remove(&key);
    if let Some(progress) = report.progress {
        progress(file_size, file_size);
    }
    if big {
        return Ok(InputFile { id: file_id, parts: part_count, name, md5: None });
    }
    let owned: PathBuf = path.to_path_buf();
    let md5 = tokio::task::spawn_blocking(move || md5_file(&owned))
        .await
        .map_err(|e| UploadError::Io(e.to_string()))?
        .map_err(|e| UploadError::Io(e.to_string()))?;
    Ok(InputFile { id: file_id, parts: part_count, name, md5: Some(md5) })
}

/// One try of one part: read it, wait for the gate and a slot, send it. The part's length when Telegram took it.
#[allow(clippy::too_many_arguments)]
async fn send_part<T: TelegramApi, P: PartPacing>(
    api: &T,
    pacing: &P,
    gate: &Gate<'_, P>,
    file: &Arc<Mutex<File>>,
    file_id: i64,
    part: i64,
    part_count: i64,
    file_size: i64,
    big: bool,
) -> Result<i64, PartFault> {
    let shared = Arc::clone(file);
    let bytes = tokio::task::spawn_blocking(move || {
        let mut f = shared.lock().unwrap_or_else(|p| p.into_inner());
        read_part(&mut f, part, UPLOAD_PART_BYTES, file_size)
    })
    .await
    .map_err(|e| PartFault::Read(e.to_string()))?
    .map_err(|e| PartFault::Read(e.to_string()))?;
    let _ticket = gate.enter().await;
    let _slot = pacing.slot().await;
    let call = async {
        if big {
            api.save_big_file_part(file_id, part, part_count, &bytes).await
        } else {
            api.save_file_part(file_id, part, &bytes).await
        }
    };
    match tokio::time::timeout(Duration::from_secs_f64(UPLOAD_PART_STALL_SECONDS), call).await {
        Err(_) => Err(PartFault::Stalled),
        Ok(Err(e)) => Err(PartFault::Telegram(e)),
        Ok(Ok(false)) => Err(PartFault::Rejected(format!("Telegram rejected upload part {}/{part_count}", part + 1))),
        Ok(Ok(true)) => Ok(bytes.len() as i64),
    }
}
