//! The media reader of one Telegram file, ported from `core/telegram_media_range_resource.py` (`DirectTelegramRangeSource`).
//!
//! Thumbnails, preview prefetch and the media manager read through it, in two ways:
//! - **Precise reads** ([`MediaRangeSource::get_range`], the scans): exactly the bytes asked, clipped to the end of the file. The
//!   shared cache answers when it has them all. Otherwise the reader claims the KiB around them that the cache lacks (waiting for
//!   another reader's claim, 30 s at a time and 90 s in all), asks only for those (split at every MiB), stores each answer and
//!   releases its claim. It answers from the cache, or from what it fetched when the cache has let the bytes go already, or else
//!   reads them again without the cache. One try: an error goes back.
//! - **Chunks** ([`MediaRangeSource::get_chunk`], streaming a file in order): whole MiB by index, through the shared read with the
//!   cache coalescing (only what the cache lacks is asked, and other readers wait for it). The reader keeps the last 32 MiB of them.
//!   Three tries: any error but a FloodWait or an expired file reference (the shared read dealt with those) is told to the governor
//!   and tried again after 80, then 160 ms.
//!
//! Each request waits out two FloodWaits of this file, in the shared read. Each answer is told to the caller
//! ([`MediaPacing::bytes_read`], Python's `on_bytes`) and to the governor.
//!
//! Not ported here: the governor's file and range slots and the reader's own pacing without one (they go with the governor); the
//! sharing of a chunk being fetched between threads (one reader is one task here); the FloodWait cooldown and the file-reference
//! branch of a chunk's tries, which nothing reaches (the shared read marks every FloodWait and expiry it gives back). And where a
//! precise read has no key in the shared cache (a message with no chat), Python fetched the bytes once and then again without the
//! cache; here they are fetched once.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::range::{fetch_aligned_range, CachePolicy, RangeError, RangeOptions, CACHE_WAIT};
use crate::range_cache::{key_for, Claim, Key, RangeCache};
use crate::transport::{SourceError, SourcePacing, CLAIM_WAIT};
use crate::{Message, TelegramApi, ONE_KIB, ONE_MIB};

/// A chunk: one MiB.
pub const CHUNK: i64 = ONE_MIB;
/// The chunks a reader keeps, in bytes.
pub const CHUNK_CACHE_BYTES: usize = 32 * 1024 * 1024;
/// How many tries a chunk gets.
pub const CHUNK_TRIES: u32 = 3;
/// The pause before a chunk's next try, times the try's number.
pub const CHUNK_RETRY_PAUSE: Duration = Duration::from_millis(80);
/// The longest one precise request may take.
pub const PRECISE_TIMEOUT: Duration = Duration::from_secs(90);
/// The longest one chunk may take, its tries together.
pub const CHUNK_TIMEOUT: Duration = Duration::from_secs(120);

/// What the media reader tells its caller, besides the governor ([`SourcePacing`]).
pub trait MediaPacing: SourcePacing {
    /// An answer brought `bytes` (Python's `on_bytes`, the progress of a transfer).
    fn bytes_read(&self, bytes: usize);
}

/// `[start, end)` from pieces `(offset, bytes)`, or none when they leave a gap.
pub fn cover(pieces: &[(i64, Vec<u8>)], start: i64, end: i64) -> Option<Vec<u8>> {
    let mut sorted: Vec<&(i64, Vec<u8>)> = pieces.iter().collect();
    sorted.sort_by_key(|p| p.0);
    let mut out = Vec::new();
    let mut cursor = start;
    for (offset, data) in sorted {
        if cursor >= end {
            break;
        }
        let piece_end = offset + data.len() as i64;
        if *offset <= cursor && cursor < piece_end {
            let take = end.min(piece_end);
            out.extend_from_slice(&data[(cursor - offset) as usize..(take - offset) as usize]);
            cursor = take;
        }
    }
    (cursor >= end).then_some(out)
}

/// The media reader of one message's document.
pub struct MediaRangeSource<'a, T: TelegramApi, P: MediaPacing> {
    api: &'a T,
    message: Message,
    pacing: &'a P,
    cache: Option<&'a RangeCache>,
    size: i64,
    chunks: VecDeque<(i64, Vec<u8>)>,
    chunk_bytes: usize,
    /// Bytes Telegram answered.
    pub bytes_received: u64,
    /// Requests made, answered or not.
    pub rpc_requests: u64,
}

impl<'a, T: TelegramApi, P: MediaPacing> MediaRangeSource<'a, T, P> {
    pub fn new(api: &'a T, message: Message, pacing: &'a P, cache: Option<&'a RangeCache>) -> Self {
        let size = message.document.as_ref().map(|d| d.size.max(0)).unwrap_or(0);
        Self { api, message, pacing, cache, size, chunks: VecDeque::new(), chunk_bytes: 0, bytes_received: 0, rpc_requests: 0 }
    }

    /// The document's size; 0 when there is none.
    pub fn size(&self) -> i64 {
        self.size
    }

    /// The document's type, `video/mp4` when it has none.
    pub fn mime(&self) -> &str {
        self.message.document.as_ref().map(|d| d.mime.as_str()).filter(|m| !m.is_empty()).unwrap_or("video/mp4")
    }

    /// The message, with its newest file reference.
    pub fn message(&self) -> &Message {
        &self.message
    }

    /// Forget the chunks kept.
    pub fn close(&mut self) {
        self.chunks.clear();
        self.chunk_bytes = 0;
    }

    fn key(&self) -> Option<Key> {
        self.cache.and_then(|_| key_for(self.message.peer, self.message.id, self.size))
    }

    /// One precise request of at most `limit` bytes at `offset`, clipped to the file: counted, timed, and told.
    async fn precise(&mut self, offset: i64, limit: i64) -> Result<Vec<u8>, SourceError> {
        let expected = limit.min((self.size - offset).max(0));
        if expected <= 0 {
            return Ok(Vec::new());
        }
        self.rpc_requests += 1;
        let options = RangeOptions { message_scoped_floodwait: true, cache_policy: CachePolicy::Caller, cache: self.cache };
        let started = Instant::now();
        let read = fetch_aligned_range(self.api, &mut self.message, offset, expected, options, self.pacing);
        let data = tokio::time::timeout(PRECISE_TIMEOUT, read).await.map_err(|_| SourceError::TimedOut)??;
        if data.len() as i64 != expected {
            return Err(RangeError::ShortRead { got: data.len(), expected: expected as usize, offset }.into());
        }
        self.told(data.len(), started);
        Ok(data)
    }

    fn told(&mut self, bytes: usize, started: Instant) {
        self.bytes_received += bytes as u64;
        self.pacing.bytes_read(bytes);
        self.pacing.range_succeeded(bytes, started.elapsed().max(Duration::from_millis(1)));
    }

    /// Exactly `length` bytes from `start`, fewer only at the end of the file.
    pub async fn get_range(&mut self, start: i64, length: i64) -> Result<Vec<u8>, SourceError> {
        let start = start.max(0);
        let length = length.max(0);
        if length == 0 || start >= self.size {
            return Ok(Vec::new());
        }
        let end = self.size.min(start + length);
        let (Some(cache), Some(key)) = (self.cache, self.key()) else {
            return self.precise_without_cache(start, end).await;
        };
        if let Some(hit) = cache.read(Some(key), start, end - start) {
            return Ok(hit);
        }
        let aligned_start = (start / ONE_KIB) * ONE_KIB;
        let aligned_end = (end + ONE_KIB - 1) / ONE_KIB * ONE_KIB;
        let claim_length = (self.size.min(aligned_end) - aligned_start).max(0);
        let waited = Instant::now();
        let reservations = loop {
            match cache.claim_missing(Some(key), aligned_start, claim_length) {
                Claim::Reserved(reservations) => break reservations,
                Claim::Wait(mut waiter) => {
                    let remaining = CACHE_WAIT.saturating_sub(waited.elapsed()).max(Duration::from_millis(100));
                    // woken or not, a wait past 90 s in all ends the read
                    let _ = tokio::time::timeout(remaining.min(CLAIM_WAIT), waiter.wait()).await;
                    if waited.elapsed() >= CACHE_WAIT {
                        return Err(RangeError::CacheWaitTimeout.into());
                    }
                }
            }
        };
        let mut fetched: Vec<(i64, Vec<u8>)> = Vec::new();
        let mut failed = None;
        'gaps: for r in &reservations {
            let mut cursor = (r.start.max(0) / ONE_KIB) * ONE_KIB;
            let target_end = self.size.min((r.end + ONE_KIB - 1) / ONE_KIB * ONE_KIB);
            while cursor < target_end {
                let boundary = (cursor / ONE_MIB + 1) * ONE_MIB;
                let mut limit = target_end.min(boundary) - cursor;
                if limit <= 0 {
                    break;
                }
                if limit % ONE_KIB != 0 {
                    limit = (limit + ONE_KIB - 1) / ONE_KIB * ONE_KIB;
                }
                limit = limit.min(ONE_MIB);
                let actual = limit.min(self.size - cursor);
                if actual <= 0 {
                    break;
                }
                let data = match self.precise(cursor, limit).await {
                    Ok(data) => data,
                    Err(e) => {
                        failed = Some(e);
                        break 'gaps;
                    }
                };
                if (data.len() as i64) < actual {
                    failed = Some(RangeError::ShortRead { got: data.len(), expected: actual as usize, offset: cursor }.into());
                    break 'gaps;
                }
                let piece = data[..actual as usize].to_vec();
                cache.store(Some(key), cursor, &piece);
                fetched.push((cursor, piece));
                cursor += actual;
                if actual < limit {
                    break;
                }
            }
        }
        if !reservations.is_empty() {
            cache.release_reservations(Some(key), &reservations);
        }
        if let Some(e) = failed {
            return Err(e);
        }
        if let Some(hit) = cache.read(Some(key), start, end - start) {
            return Ok(hit);
        }
        // the shared cache let them go while they were fetched (it holds every video being scanned): use the pieces held
        if let Some(hit) = cover(&fetched, start, end) {
            return Ok(hit);
        }
        self.precise_without_cache(start, end).await
    }

    async fn precise_without_cache(&mut self, start: i64, end: i64) -> Result<Vec<u8>, SourceError> {
        let mut pieces = Vec::new();
        let mut cursor = (start / ONE_KIB) * ONE_KIB;
        let prefix = (start - cursor) as usize;
        while cursor < end {
            let boundary = (cursor / ONE_MIB + 1) * ONE_MIB;
            let limit = ((end - cursor + ONE_KIB - 1) / ONE_KIB * ONE_KIB).min(boundary - cursor);
            let data = self.precise(cursor, limit).await?;
            if data.is_empty() {
                break;
            }
            cursor += data.len() as i64;
            pieces.extend_from_slice(&data);
        }
        Ok(pieces.get(prefix..).unwrap_or_default().iter().take((end - start) as usize).copied().collect())
    }

    /// The chunk `index` (a whole MiB, or what is left of the file; empty past its end).
    pub async fn get_chunk(&mut self, index: i64) -> Result<Vec<u8>, SourceError> {
        if let Some(at) = self.chunks.iter().position(|(i, _)| *i == index) {
            let kept = self.chunks.remove(at).expect("found");
            let data = kept.1.clone();
            self.chunks.push_back(kept);
            return Ok(data);
        }
        let data = tokio::time::timeout(CHUNK_TIMEOUT, self.fetch_chunk(index)).await.map_err(|_| SourceError::TimedOut)??;
        self.keep_chunk(index, data.clone());
        Ok(data)
    }

    fn keep_chunk(&mut self, index: i64, data: Vec<u8>) {
        if let Some(at) = self.chunks.iter().position(|(i, _)| *i == index) {
            let (_, old) = self.chunks.remove(at).expect("found");
            self.chunk_bytes -= old.len();
        }
        self.chunk_bytes += data.len();
        self.chunks.push_back((index, data));
        while self.chunk_bytes > CHUNK_CACHE_BYTES {
            let Some((_, old)) = self.chunks.pop_front() else { break };
            self.chunk_bytes -= old.len();
        }
    }

    async fn fetch_chunk(&mut self, index: i64) -> Result<Vec<u8>, SourceError> {
        let offset = index * CHUNK;
        if offset >= self.size {
            return Ok(Vec::new());
        }
        let amount = CHUNK.min(self.size - offset);
        let mut last = None;
        for attempt in 1..=CHUNK_TRIES {
            self.rpc_requests += 1;
            let options = RangeOptions { message_scoped_floodwait: true, cache_policy: CachePolicy::Coalesce, cache: self.cache };
            let started = Instant::now();
            let answer = match fetch_aligned_range(self.api, &mut self.message, offset, amount, options, self.pacing).await {
                Ok(data) if data.len() as i64 == amount => Ok(data),
                Ok(data) => Err(SourceError::Range(RangeError::ShortRead { got: data.len(), expected: amount as usize, offset })),
                Err(e) => Err(SourceError::Range(e)),
            };
            match answer {
                Ok(data) => {
                    self.told(data.len(), started);
                    return Ok(data);
                }
                Err(e) if handled(&e) => return Err(e),
                Err(e) => {
                    self.pacing.range_failed();
                    if attempt < CHUNK_TRIES {
                        tokio::time::sleep(CHUNK_RETRY_PAUSE * attempt).await;
                    }
                    last = Some(e);
                }
            }
        }
        Err(last.expect("three tries"))
    }
}

/// Dealt with by the shared read already: a FloodWait, or a file reference that expired again or could not be renewed.
fn handled(e: &SourceError) -> bool {
    use crate::TelegramError::{FileReferenceExpired, FloodWait};
    matches!(e, SourceError::Range(RangeError::Telegram(FloodWait { .. } | FileReferenceExpired)))
}
