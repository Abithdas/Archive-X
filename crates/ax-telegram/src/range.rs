//! The shared byte-range read of a Telegram document, ported from `core/aligned_telegram_range.py` (`fetch_aligned_range`).
//!
//! Every media byte read goes through it: streaming, the transfer checks, fingerprints. It asks only for precise ranges: whole KiB,
//! at most 1 MiB, split at every absolute MiB boundary. It answers exactly the bytes asked, clipped to the file's end. On the way:
//! - **FloodWait.** The first one (two, when `message_scoped_floodwait`) is reported and waited out, then the same request is tried
//!   again; the next one goes back to the caller. Who waits is the caller's [`RangePacing`]: a FloodWait scoped to this message is
//!   slept here; otherwise the governor takes note of it, when there is one ([`RangePacing::note_floodwait`] answers true), and the
//!   request is tried again at once (the governor then holds the lane); with no governor it is slept here. A FloodWait of 0 s is
//!   not one: it goes back to the caller at once, as in Python.
//! - **An expired file reference.** The message is read again once per call and the read goes on with its new reference. A second
//!   expiry, or a message that is gone or cannot be read, gives the error back. (A message read again that has lost its document
//!   also gives the expiry back; Python then fails on the missing document instead.)
//! - Any other error goes back to the caller as it is.
//! - **The shared read cache** ([`RangeCache`], with [`CachePolicy`]). With `Caller` or `Coalesce`, a range already cached whole is
//!   answered from it with no request. With `Coalesce`, the read also claims the parts of the aligned range that are missing, waits
//!   when another reader is fetching an overlapping part (at most 90 s in all, looking again every 5 s), fetches only its own parts,
//!   stores every answer, and answers from the cache, or from what it fetched when the cache has already let it go. When neither
//!   covers the range, it reads the whole range directly.
//!
//! Not ported here: the governor's download lanes and per-DC slots (`ax_jobs::governor_runtime`), and the move to another DC
//! (`FILE_MIGRATE`) and Telethon's CDN fallback, which belong to the real client.

use std::future::Future;
use std::time::{Duration, Instant};

use crate::range_cache::{key_for, Claim, Key, RangeCache};
use crate::{Message, TelegramApi, TelegramError, ONE_KIB, ONE_MIB};

/// How long a read waits in all for another reader's overlapping part.
pub const CACHE_WAIT: Duration = Duration::from_secs(90);
/// How often a waiting read looks again.
pub const CACHE_LOOK_AGAIN: Duration = Duration::from_secs(5);

/// How the caller waits for Telegram. The tests record each call; the app's governor implements it.
pub trait RangePacing: Send + Sync {
    /// Shown to the user while a FloodWait is waited out.
    fn status(&self, text: &str, seconds: u32);

    /// A FloodWait the governor should know about (not scoped to this message). True when there is a governor and it took note,
    /// so the read is tried again at once; false to sleep here.
    fn note_floodwait(&self, seconds: u32, channel: i64, message: i64) -> bool;

    /// Wait `seconds` before the next try.
    fn sleep(&self, seconds: u32) -> impl Future<Output = ()> + Send;

    /// The message was read again for a new file reference.
    fn reference_refreshed(&self, channel: i64, message: i64);
}

/// Why a range read failed.
#[derive(Clone, Debug, PartialEq)]
pub enum RangeError {
    /// Telegram's answer, after the retries above.
    Telegram(TelegramError),
    /// The message has no document to read.
    NoDocument,
    /// Telegram answered fewer bytes than the range has (`got` of `expected` at `offset`).
    ShortRead { got: usize, expected: usize, offset: i64 },
    /// Another reader held an overlapping part for longer than [`CACHE_WAIT`].
    CacheWaitTimeout,
}

impl From<TelegramError> for RangeError {
    fn from(e: TelegramError) -> Self {
        Self::Telegram(e)
    }
}

impl std::fmt::Display for RangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Telegram(e) => e.fmt(f),
            Self::NoDocument => f.write_str("Selected Telegram video has no document backing"),
            Self::ShortRead { got, expected, offset } => write!(f, "Telegram aligned range short read {got}/{expected} at offset {offset}"),
            Self::CacheWaitTimeout => f.write_str("Timed out waiting for overlapping Telegram byte-range download"),
        }
    }
}

impl std::error::Error for RangeError {}

/// How a read uses the shared cache (Python's `cache_policy`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CachePolicy {
    /// Not at all.
    #[default]
    None,
    /// Answer from it when it has the whole range; the caller stores what it wants.
    Caller,
    /// Answer from it, claim and fetch only the missing parts, and store every answer.
    Coalesce,
}

/// The options of a read.
#[derive(Clone, Copy, Default)]
pub struct RangeOptions<'a> {
    /// A FloodWait throttles this file only, not every reader in the lane: it is slept here, and two are waited out, not one.
    pub message_scoped_floodwait: bool,
    pub cache_policy: CachePolicy,
    /// The shared cache; with none, the policy is `None`.
    pub cache: Option<&'a RangeCache>,
}

/// The precise requests a read of `[start, end)` makes, as (offset, limit): whole KiB, split at every MiB boundary, the last one
/// rounded up to a whole KiB. With a known `size`, a request past the end is not made.
pub fn plan(start: i64, end: i64, size: i64) -> Vec<(i64, i64)> {
    let mut cursor = (start.max(0) / ONE_KIB) * ONE_KIB;
    let stop = (end + ONE_KIB - 1) / ONE_KIB * ONE_KIB;
    let mut out = Vec::new();
    while cursor < stop {
        let boundary = (cursor / ONE_MIB + 1) * ONE_MIB;
        let rounded_remaining = (stop - cursor + ONE_KIB - 1) / ONE_KIB * ONE_KIB;
        let limit = (boundary - cursor).min(rounded_remaining).min(ONE_MIB) / ONE_KIB * ONE_KIB;
        let expected = if size > 0 { limit.min((size - cursor).max(0)) } else { limit };
        if expected <= 0 {
            break;
        }
        out.push((cursor, limit));
        cursor += expected;
        if expected < limit {
            break;
        }
    }
    out
}

fn channel_and_id(message: &Message) -> (i64, i64) {
    (message.peer, message.id)
}

/// `amount` bytes of `message`'s document from `offset`, clipped to the end of the file (an empty answer past it).
pub async fn fetch_aligned_range<T: TelegramApi, P: RangePacing>(
    api: &T,
    message: &mut Message,
    offset: i64,
    amount: i64,
    options: RangeOptions<'_>,
    pacing: &P,
) -> Result<Vec<u8>, RangeError> {
    let start = offset.max(0);
    let size = message.document.as_ref().map(|d| d.size.max(0)).unwrap_or(0);
    let mut length = amount.max(0);
    if size > 0 {
        length = length.min((size - start).max(0));
    }
    if length <= 0 {
        return Ok(Vec::new());
    }
    if message.document.is_none() {
        return Err(RangeError::NoDocument);
    }
    let end = start + length;
    let aligned_start = (start / ONE_KIB) * ONE_KIB;
    let aligned_end = (end + ONE_KIB - 1) / ONE_KIB * ONE_KIB;
    let span_end = if size > 0 { size.min(aligned_end) } else { aligned_end };
    let cached = match (options.cache, options.cache_policy) {
        (Some(cache), CachePolicy::Caller | CachePolicy::Coalesce) => key_for(message.peer, message.id, size).map(|key| (cache, key)),
        _ => None,
    };
    let whole = |cache: &RangeCache, key: Key| cache.read(Some(key), start, length).filter(|hit| hit.len() as i64 == length);
    if let Some(hit) = cached.and_then(|(cache, key)| whole(cache, key)) {
        return Ok(hit);
    }
    let store = cached.filter(|_| options.cache_policy == CachePolicy::Coalesce);
    if let Some((cache, key)) = store {
        let claim_end = span_end;
        let started = Instant::now();
        let reservations = loop {
            match cache.claim_missing(Some(key), aligned_start, (claim_end - aligned_start).max(0)) {
                Claim::Reserved(reservations) => break reservations,
                Claim::Wait(mut waiter) => {
                    let remaining = CACHE_WAIT.saturating_sub(started.elapsed());
                    if remaining.is_zero() {
                        return Err(RangeError::CacheWaitTimeout);
                    }
                    let _ = tokio::time::timeout(remaining.min(CACHE_LOOK_AGAIN), waiter.wait()).await;
                    if let Some(hit) = whole(cache, key) {
                        return Ok(hit);
                    }
                }
            }
        };
        let mut fetched = Vec::new();
        let mut failed = None;
        for r in &reservations {
            match fetch_span(api, message, r.start, r.end, size, options, pacing, store).await {
                Ok(data) => fetched.push((r.start, data)),
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        cache.release_reservations(Some(key), &reservations);
        if let Some(e) = failed {
            return Err(e);
        }
        if let Some(hit) = whole(cache, key) {
            return Ok(hit);
        }
        // the cache let the bytes go already: answer from what was fetched, when one part covers the range
        for (part_start, data) in &fetched {
            if *part_start <= start && part_start + data.len() as i64 >= end {
                let local = (start - part_start) as usize;
                return Ok(data[local..local + length as usize].to_vec());
            }
        }
    }
    let data = fetch_span(api, message, aligned_start, span_end, size, options, pacing, store).await?;
    let local = (start - aligned_start) as usize;
    let output: Vec<u8> = data.get(local..).unwrap_or_default().iter().take(length as usize).copied().collect();
    if output.len() as i64 != length {
        return Err(RangeError::ShortRead { got: output.len(), expected: length as usize, offset: start });
    }
    Ok(output)
}

#[allow(clippy::too_many_arguments)]
async fn fetch_span<T: TelegramApi, P: RangePacing>(
    api: &T,
    message: &mut Message,
    span_start: i64,
    span_end: i64,
    size: i64,
    options: RangeOptions<'_>,
    pacing: &P,
    store: Option<(&RangeCache, Key)>,
) -> Result<Vec<u8>, RangeError> {
    let mut cursor = (span_start.max(0) / ONE_KIB) * ONE_KIB;
    let stop = (span_end + ONE_KIB - 1) / ONE_KIB * ONE_KIB;
    let mut out = Vec::new();
    let mut reference_refreshed = false;
    let max_flood_retries = if options.message_scoped_floodwait { 2 } else { 1 };
    while cursor < stop {
        let boundary = (cursor / ONE_MIB + 1) * ONE_MIB;
        let rounded_remaining = (stop - cursor + ONE_KIB - 1) / ONE_KIB * ONE_KIB;
        let limit = (boundary - cursor).min(rounded_remaining).min(ONE_MIB) / ONE_KIB * ONE_KIB;
        let expected = if size > 0 { limit.min((size - cursor).max(0)) } else { limit };
        if expected <= 0 {
            break;
        }
        let mut flood_retried = 0;
        loop {
            let location = message.document.as_ref().ok_or(RangeError::NoDocument)?.location();
            match api.get_file(&location, cursor, limit).await {
                Ok(raw) => {
                    let data = &raw[..raw.len().min(expected as usize)];
                    if data.len() as i64 != expected {
                        return Err(RangeError::ShortRead { got: data.len(), expected: expected as usize, offset: cursor });
                    }
                    out.extend_from_slice(data);
                    if let Some((cache, key)) = store {
                        cache.store(Some(key), cursor, data);
                    }
                    break;
                }
                Err(TelegramError::FloodWait { seconds }) if seconds > 0 => {
                    if flood_retried >= max_flood_retries {
                        return Err(TelegramError::FloodWait { seconds }.into());
                    }
                    pacing.status(&format!("Telegram asked to slow down — resuming in {seconds}s"), seconds);
                    let (channel, id) = channel_and_id(message);
                    if options.message_scoped_floodwait || !pacing.note_floodwait(seconds, channel, id) {
                        pacing.sleep(seconds).await;
                    }
                    flood_retried += 1;
                }
                Err(TelegramError::FileReferenceExpired) if !reference_refreshed => {
                    reference_refreshed = true;
                    let (channel, id) = channel_and_id(message);
                    let fresh = match api.messages(channel, &[id]).await {
                        Ok(mut found) => found.pop().flatten().filter(|m| m.document.is_some()),
                        Err(_) => None,
                    };
                    let Some(fresh) = fresh else {
                        return Err(TelegramError::FileReferenceExpired.into());
                    };
                    *message = fresh;
                    pacing.reference_refreshed(channel, id);
                }
                Err(e) => return Err(e.into()),
            }
        }
        cursor += expected;
        if expected < limit {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_is_precise_and_split_at_each_mebibyte() {
        assert_eq!(plan(1_000_001, 3_100_001, 0), vec![(999_424, 49_152), (ONE_MIB, ONE_MIB), (2 * ONE_MIB, 1_003_520)]);
        for &(start, end, size) in &[(0, 1, 0), (5, 9_000_000, 7_777_777), (ONE_MIB - 1, ONE_MIB + 1, 0), (3, 3 * ONE_MIB, 2 * ONE_MIB)] {
            for (o, l) in plan(start, end, size) {
                assert_eq!(crate::check_precise(o, l), Ok(()), "{start}..{end}: {o}+{l}");
            }
        }
        assert_eq!(plan(0, 5000, 3000), vec![(0, 5120)]); // one request: Telegram stops at the end of the file
    }
}
