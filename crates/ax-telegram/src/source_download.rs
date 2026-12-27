//! The media manager's download of a source video (`media_manager/telegram_media_manager.py`: `_download_media_governed`,
//! `download_source_file`).
//!
//! A whole document saved to a path is read in 512 KiB ranges through the shared range read ([`crate::range`], sharing what it reads
//! through the cache) into `<name>.ax-download-part` beside the target, and moved into place only once every byte has come and the
//! size is right; a failure removes the part and leaves an existing target as it was. Anything else (a thumbnail, bytes in memory, a
//! message without a document or size) is Telegram's own download. The governor's file slot around it is the caller's.

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::range::{fetch_aligned_range, CachePolicy, RangeError, RangeOptions, RangePacing};
use crate::range_cache::RangeCache;
use crate::thumbnail_capture::PyError;
use crate::{Message, TelegramApi};

/// Bytes asked per read.
pub const DOWNLOAD_CHUNK: i64 = 512 * 1024;
/// From this size on a download without its own reporter gets the manager's (`_manager_download_progress_callback`).
pub const REPORTED_FROM: i64 = 1024 * 1024;

/// Where the download's progress goes (`progress_callback(position, size)` and its `.complete(size)`).
pub trait DownloadReport {
    fn progress(&mut self, done: i64, total: i64);
    fn complete(&mut self, total: i64);
}

/// What the request asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DownloadRequest {
    /// The message has a document.
    pub has_document: bool,
    /// `media.file.size`
    pub file_size: i64,
    /// The download goes to a path (not to memory).
    pub to_path: bool,
    /// A thumbnail is asked (`thumb=`).
    pub thumb: bool,
}

impl DownloadRequest {
    /// `is_full_document_path`: read in ranges into the path.
    pub fn in_ranges(&self) -> bool {
        self.has_document && self.file_size > 0 && self.to_path && !self.thumb
    }

    /// A download without a reporter of its own gets the manager's.
    pub fn wants_reporter(&self, has_reporter: bool) -> bool {
        self.in_ranges() && self.file_size >= REPORTED_FROM && !has_reporter
    }

    /// Telegram's own download reports its completion from 1 MiB on.
    pub fn completes_after_fallback(&self) -> bool {
        self.file_size >= REPORTED_FROM
    }
}

/// Why a download failed.
#[derive(Debug, PartialEq)]
pub enum DownloadError {
    Range(RangeError),
    /// A Python `OSError` (its class and text): the part could not be written or moved, or the bytes did not add up.
    Io(PyError),
}

impl From<RangeError> for DownloadError {
    fn from(e: RangeError) -> Self {
        Self::Range(e)
    }
}

fn io(e: &std::io::Error, path: &Path) -> DownloadError {
    let e = ax_config::ConfigError::os(e, path);
    DownloadError::Io((e.kind.to_string(), e.message))
}

/// The part file beside `target`.
pub fn part_path(target: &Path) -> PathBuf {
    let mut name = target.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".ax-download-part");
    target.with_file_name(name)
}

/// `download_ranges()`: `file_size` bytes of `message`'s document into `target`, through its part file.
pub async fn download_in_ranges<T: TelegramApi, P: RangePacing>(
    api: &T,
    message: &mut Message,
    file_size: i64,
    target: &Path,
    cache: &RangeCache,
    pacing: &P,
    mut report: Option<&mut dyn DownloadReport>,
) -> Result<PathBuf, DownloadError> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io(&e, parent))?;
    }
    let part = part_path(target);
    let result = async {
        let mut stream = std::fs::File::create(&part).map_err(|e| io(&e, &part))?;
        let options = RangeOptions { message_scoped_floodwait: false, cache_policy: CachePolicy::Coalesce, cache: Some(cache) };
        let mut position = 0;
        while position < file_size {
            let size = DOWNLOAD_CHUNK.min(file_size - position);
            let data = fetch_aligned_range(api, message, position, size, options, pacing).await?;
            if data.len() as i64 != size {
                return Err(DownloadError::Io(("OSError".into(), format!("Short Telegram document read at {position}: {}/{size} bytes", data.len()))));
            }
            stream.write_all(&data).map_err(|e| io(&e, &part))?;
            position += data.len() as i64;
            if let Some(r) = report.as_mut() {
                r.progress(position, file_size);
            }
        }
        drop(stream);
        let actual = std::fs::metadata(&part).map_err(|e| io(&e, &part))?.len() as i64;
        if actual != file_size {
            return Err(DownloadError::Io(("OSError".into(), format!("Telegram document size mismatch: {actual}/{file_size} bytes"))));
        }
        std::fs::rename(&part, target).map_err(|e| io(&e, &part))?;
        if let Some(r) = report.as_mut() {
            r.complete(file_size);
        }
        Ok(target.to_path_buf())
    }
    .await;
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

/// `download_source_file(...)`'s last check: the file it gave must be a file with bytes.
pub fn check_downloaded(result: Option<&Path>, requested: &Path, message_id: Option<i64>) -> Result<PathBuf, PyError> {
    let path = result.unwrap_or(requested).to_path_buf();
    match std::fs::metadata(&path) {
        Ok(m) if m.is_file() && m.len() > 0 => Ok(path),
        _ => {
            let id = message_id.map(|i| i.to_string()).unwrap_or_else(|| "?".into());
            Err(("RuntimeError".into(), format!("Telegram source download failed for message {id}")))
        }
    }
}
