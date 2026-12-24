//! The byte-range reader of one Telegram file, ported from `core/telegram_range_transport.py` (`DirectTelegramRangeSource`).
//!
//! Metadata matching, page enrichment and the entity and settings probes read through it. It answers exactly the bytes asked, clipped
//! to the end of the file, and asks Telegram through [`fetch_aligned_range`] with no cache of its own there. Around it:
//! - **Blocks.** The ordinary lane reads whole blocks (512 KiB, or what [`RangeSource::use_block_size`] set), keeps the last ones it
//!   read, and answers a read inside one of them with no request.
//! - **The shared cache.** With a [`RangeCache`] and a file of known size, a block comes from the cache when it is there. Otherwise
//!   the reader claims what is missing, asks only for that (whole KiB, split at every MiB), stores each answer, and releases its claim,
//!   also on an error. While another reader holds part of the block, it waits, 30 s at a time and 90 s in all.
//! - **Errors.** A FloodWait or an expired file reference was dealt with by the shared read already: it goes back at once. Any other
//!   error is reported to the governor ([`SourcePacing::range_failed`]); a connection error, or a wait that ran out, is tried again
//!   after 10, 20, then 30 s, eight times; the rest go back at once.
//! - **The fingerprint lane** (OSHASH, two exact 64 KiB reads) asks only for the KiB around the bytes, with no block and no claim,
//!   waits out two FloodWaits of this file (the shared read does), and has 30 s in all. What it read is stored in the shared cache
//!   for the scans that follow.
//!
//! Not ported here: the governor's range slots and the reader's own pacing when there is none (80 ms between requests, two at a
//! time), which belong with the governor (`ax_jobs::governor_runtime`). Python's own FloodWait retries (six, then
//! `TelegramRangeFloodError`) are not ported either: no FloodWait reaches them, as the shared read marks every one it gives back.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::range::{fetch_aligned_range, CachePolicy, RangeError, RangeOptions, RangePacing, CACHE_WAIT};
use crate::range_cache::{key_for, Claim, Key, RangeCache};
use crate::{Message, TelegramApi, TelegramError, ONE_KIB, ONE_MIB};

/// The block of the ordinary lane.
pub const BLOCK_SIZE: i64 = 512 * ONE_KIB;
/// How many times a connection error is tried again.
pub const MAX_TRANSIENT_RETRIES: u32 = 8;
/// Seconds before the first try again; the second waits twice that, the rest three times.
pub const TRANSIENT_RETRY_DELAY: u32 = 10;
/// The fingerprint lane's time in all (Python's `FINGERPRINT_TIMEOUT_SECONDS`).
pub const FINGERPRINT_BUDGET: Duration = Duration::from_secs(30);
/// The longest one request may take.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// The longest one wait for another reader's claim lasts before the cache is looked at again.
pub const CLAIM_WAIT: Duration = Duration::from_secs(30);

/// What the reader tells the governor, besides what the shared read tells it ([`RangePacing`]).
pub trait SourcePacing: RangePacing {
    /// A request answered `bytes` in `elapsed`.
    fn range_succeeded(&self, bytes: usize, elapsed: Duration);
    /// A read failed with an error that was not a FloodWait or an expired file reference.
    fn range_failed(&self);
}

/// Why a read failed.
#[derive(Clone, Debug, PartialEq)]
pub enum SourceError {
    /// The shared read's error (Telegram's, after its retries; a short answer; no document).
    Range(RangeError),
    /// A request took longer than [`REQUEST_TIMEOUT`].
    TimedOut,
    /// The fingerprint lane ran out of its [`FINGERPRINT_BUDGET`].
    FingerprintBudget,
}

impl From<RangeError> for SourceError {
    fn from(e: RangeError) -> Self {
        Self::Range(e)
    }
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Range(e) => e.fmt(f),
            Self::TimedOut => f.write_str("Telegram range request timed out"),
            Self::FingerprintBudget => f.write_str("OSHASH fingerprint exceeded its 30 second budget"),
        }
    }
}

impl std::error::Error for SourceError {}

impl SourceError {
    /// A connection error, or a wait that ran out: worth trying again.
    fn transient(&self) -> bool {
        matches!(self, Self::Range(RangeError::Telegram(TelegramError::Connection(_))) | Self::Range(RangeError::CacheWaitTimeout) | Self::TimedOut)
    }

    /// Dealt with by the shared read already: a FloodWait, or a file reference that expired again or could not be renewed.
    fn handled(&self) -> bool {
        matches!(self, Self::Range(RangeError::Telegram(TelegramError::FloodWait { .. } | TelegramError::FileReferenceExpired)))
    }
}

/// A block size Telegram's precise reads do not allow: whole KiB, at most 1 MiB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidBlockSize(pub i64);

impl std::fmt::Display for InvalidBlockSize {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid precise Telegram block size {}; expected a 1 KiB multiple up to 1 MiB", self.0)
    }
}

impl std::error::Error for InvalidBlockSize {}

/// The reader of one message's document.
pub struct RangeSource<'a, T: TelegramApi, P: SourcePacing> {
    api: &'a T,
    message: Message,
    pacing: &'a P,
    cache: Option<&'a RangeCache>,
    fingerprint_lane: bool,
    deadline: Option<Instant>,
    block_size: i64,
    blocks: HashMap<i64, Vec<u8>>,
    /// Bytes Telegram answered.
    pub bytes_received: u64,
    /// Requests made, answered or not.
    pub rpc_requests: u64,
}

impl<'a, T: TelegramApi, P: SourcePacing> RangeSource<'a, T, P> {
    /// A reader of `message`. The fingerprint lane's budget starts now.
    pub fn new(api: &'a T, message: Message, pacing: &'a P, cache: Option<&'a RangeCache>, fingerprint_lane: bool) -> Self {
        Self {
            api,
            message,
            pacing,
            cache,
            fingerprint_lane,
            deadline: fingerprint_lane.then(|| Instant::now() + FINGERPRINT_BUDGET),
            block_size: BLOCK_SIZE,
            blocks: HashMap::new(),
            bytes_received: 0,
            rpc_requests: 0,
        }
    }

    /// The message, with its newest file reference.
    pub fn message(&self) -> &Message {
        &self.message
    }

    /// The document's size; 0 when unknown.
    pub fn size(&self) -> i64 {
        self.message.document.as_ref().map(|d| d.size.max(0)).unwrap_or(0)
    }

    /// The block size in use.
    pub fn block_size(&self) -> i64 {
        self.block_size
    }

    /// Read in blocks of `block_size` from now on (Python gives back a function that sets the old one again; here the caller keeps
    /// [`RangeSource::block_size`] and sets it back). The blocks kept are forgotten, as they are kept by their block's offset.
    pub fn use_block_size(&mut self, block_size: i64) -> Result<(), InvalidBlockSize> {
        if block_size <= 0 || block_size % ONE_KIB != 0 || block_size > ONE_MIB {
            return Err(InvalidBlockSize(block_size));
        }
        self.block_size = block_size;
        self.blocks.clear();
        Ok(())
    }

    /// Forget the blocks kept.
    pub fn close(&mut self) {
        self.blocks.clear();
    }

    fn key(&self) -> Option<Key> {
        self.cache.and_then(|_| key_for(self.message.peer, self.message.id, self.size()))
    }

    fn budget_left(&self) -> Option<Duration> {
        self.deadline.map(|d| d.saturating_duration_since(Instant::now()))
    }

    /// Exactly `length` bytes from `offset`, fewer only at the end of the file.
    pub async fn get_range(&mut self, offset: i64, length: i64) -> Result<Vec<u8>, SourceError> {
        let offset = offset.max(0);
        let mut length = length.max(0);
        if self.budget_left().is_some_and(|left| left.is_zero()) {
            return Err(SourceError::FingerprintBudget);
        }
        let size = self.size();
        if size > 0 {
            length = length.min((size - offset).max(0));
        }
        if self.fingerprint_lane {
            return self.fingerprint_range(offset, length, size).await;
        }
        let mut out = Vec::with_capacity(length as usize);
        let mut empty = 0;
        while (out.len() as i64) < length {
            let at = offset + out.len() as i64;
            let piece = self.chunk(at, length - out.len() as i64).await?;
            if piece.is_empty() {
                // a short answer: forget the block and ask again a few times; then the caller sees a short result
                empty += 1;
                if empty > 3 {
                    break;
                }
                self.blocks.remove(&((at / self.block_size) * self.block_size));
                continue;
            }
            empty = 0;
            out.extend_from_slice(&piece);
        }
        Ok(out)
    }

    async fn fingerprint_range(&mut self, offset: i64, length: i64, size: i64) -> Result<Vec<u8>, SourceError> {
        if length <= 0 {
            return Ok(Vec::new());
        }
        let aligned_start = (offset / ONE_KIB) * ONE_KIB;
        let aligned_end = (offset + length + ONE_KIB - 1) / ONE_KIB * ONE_KIB;
        let mut cursor = aligned_start;
        let mut pieces = Vec::new();
        while cursor < aligned_end && (size == 0 || cursor < size) {
            let boundary = (cursor / ONE_MIB + 1) * ONE_MIB;
            let limit = (aligned_end - cursor).min(boundary - cursor).min(ONE_MIB) / ONE_KIB * ONE_KIB;
            if limit <= 0 {
                break;
            }
            let data = self.exact(cursor, limit).await?;
            if data.is_empty() {
                break;
            }
            cursor += data.len() as i64;
            let short = (data.len() as i64) < limit;
            pieces.extend_from_slice(&data);
            if short {
                break;
            }
        }
        let prefix = (offset - aligned_start) as usize;
        let result: Vec<u8> = pieces.get(prefix..).unwrap_or_default().iter().take(length as usize).copied().collect();
        // the scans that follow find these bytes in the shared cache, with no claim taken and no wait
        if let (Some(cache), Some(key)) = (self.cache, self.key()) {
            if !result.is_empty() {
                cache.store(Some(key), offset, &result);
            }
        }
        Ok(result)
    }

    /// One precise request, timed and counted.
    async fn exact(&mut self, offset: i64, limit: i64) -> Result<Vec<u8>, SourceError> {
        self.rpc_requests += 1;
        let mut timeout = REQUEST_TIMEOUT;
        if let Some(left) = self.budget_left() {
            if left.is_zero() {
                return Err(SourceError::FingerprintBudget);
            }
            timeout = timeout.min(left);
        }
        let options = RangeOptions { message_scoped_floodwait: self.fingerprint_lane, cache_policy: CachePolicy::None, cache: None };
        let started = Instant::now();
        let read = fetch_aligned_range(self.api, &mut self.message, offset, limit, options, self.pacing);
        let data = match tokio::time::timeout(timeout, read).await {
            Ok(answer) => answer?,
            Err(_) if self.fingerprint_lane => return Err(SourceError::FingerprintBudget),
            Err(_) => return Err(SourceError::TimedOut),
        };
        self.bytes_received += data.len() as u64;
        self.pacing.range_succeeded(data.len(), started.elapsed().max(Duration::from_millis(1)));
        Ok(data)
    }

    /// Up to `length` bytes from `offset`, from the block that holds `offset`, with the retries above.
    async fn chunk(&mut self, offset: i64, length: i64) -> Result<Vec<u8>, SourceError> {
        let block = self.block_size;
        let aligned = (offset / block) * block;
        let local = (offset - aligned) as usize;
        let slice = |data: &[u8]| data.get(local..).unwrap_or_default().iter().take(length as usize).copied().collect::<Vec<u8>>();
        if let Some(kept) = self.blocks.get(&aligned) {
            if kept.len() as i64 >= local as i64 + length {
                return Ok(slice(kept));
            }
        }
        let key = self.key();
        let shared_len = block.min((self.size() - aligned).max(0));
        let mut transient_retries = 0;
        loop {
            let answer = match key {
                Some(key) if shared_len > 0 => self.fill_shared_block(key, aligned, shared_len).await,
                _ => self.exact(aligned, block).await,
            };
            match answer {
                Ok(data) => {
                    let piece = slice(&data);
                    self.blocks.insert(aligned, data);
                    return Ok(piece);
                }
                Err(e) if e.handled() => return Err(e),
                Err(e) => {
                    self.pacing.range_failed();
                    if !e.transient() {
                        return Err(e);
                    }
                    transient_retries += 1;
                    if transient_retries > MAX_TRANSIENT_RETRIES {
                        return Err(e);
                    }
                    self.pacing.sleep(TRANSIENT_RETRY_DELAY * transient_retries.min(3)).await;
                }
            }
        }
    }

    /// The block `[offset, offset + length)` from the shared cache, asking Telegram only for what it lacks.
    async fn fill_shared_block(&mut self, key: Key, offset: i64, length: i64) -> Result<Vec<u8>, SourceError> {
        let cache = self.cache.expect("a key comes with a cache");
        let size = self.size();
        let started = Instant::now();
        loop {
            if let Some(hit) = cache.read(Some(key), offset, length) {
                return Ok(hit);
            }
            let reservations = match cache.claim_missing(Some(key), offset, length) {
                Claim::Wait(mut waiter) => {
                    let remaining = CACHE_WAIT.saturating_sub(started.elapsed()).max(Duration::from_millis(100));
                    let woke = tokio::time::timeout(remaining.min(CLAIM_WAIT), waiter.wait()).await.is_ok();
                    if !woke && started.elapsed() >= CACHE_WAIT {
                        return Err(RangeError::CacheWaitTimeout.into());
                    }
                    continue;
                }
                Claim::Reserved(reservations) if reservations.is_empty() => {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    continue;
                }
                Claim::Reserved(reservations) => reservations,
            };
            let mut failed = None;
            'gaps: for r in &reservations {
                let mut cursor = (r.start.max(0) / ONE_KIB) * ONE_KIB;
                let target_end = size.min((r.end + ONE_KIB - 1) / ONE_KIB * ONE_KIB);
                while cursor < target_end {
                    let boundary = (cursor / ONE_MIB + 1) * ONE_MIB;
                    let mut limit = (target_end - cursor).min(boundary - cursor).min(ONE_MIB);
                    if limit % ONE_KIB != 0 {
                        limit = ONE_MIB.min((limit + ONE_KIB - 1) / ONE_KIB * ONE_KIB).min(boundary - cursor);
                    }
                    let expected = limit.min((size - cursor).max(0));
                    if expected <= 0 {
                        break;
                    }
                    let data = match self.exact(cursor, limit).await {
                        Ok(data) => data,
                        Err(e) => {
                            failed = Some(e);
                            break 'gaps;
                        }
                    };
                    if data.len() as i64 != expected {
                        failed = Some(RangeError::ShortRead { got: data.len(), expected: expected as usize, offset: cursor }.into());
                        break 'gaps;
                    }
                    cache.store(Some(key), cursor, &data);
                    cursor += data.len() as i64;
                    if (data.len() as i64) < limit {
                        break;
                    }
                }
            }
            cache.release_reservations(Some(key), &reservations);
            if let Some(e) = failed {
                return Err(e);
            }
        }
    }
}
