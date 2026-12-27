//! The short-lived cache of Telegram byte ranges, ported from `core/scan_range_cache.py`.
//!
//! Readers of one document share the bytes they fetched, so a Metadata & Assets pass and playback never download the same range twice.
//! - **In memory, bounded.** At most 96 MB in all and 128 MB for one file (so in practice 96 MB). When over, the least recently
//!   used *other* files go first; when only this file is left, its ranges go oldest position first, but never the one holding the
//!   bytes just stored. A file not touched for 15 minutes is dropped.
//! - **Claims.** [`RangeCache::claim_missing`] reserves the missing parts of a range for one reader. Another reader of an overlapping
//!   part gets a [`Waiter`] instead and looks again once the reservation is released.
//! - **Pins for a scan.** While a scan is open ([`RangeCache::begin_scan`]), [`RangeCache::pin_ranges`] copies cached ranges to a
//!   temporary folder, so the fingerprint's two small ranges outlive the memory cache until the scan's snapshots need them. The folder
//!   is deleted when the last scan ends.
//!
//! The bytes of a Telegram document never change, so overlapping copies are interchangeable. Python keeps this state in module globals;
//! here it is one value the app owns (D5), with its limits and its clock given, so the tests can drive both.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use tokio::sync::watch;

/// A cached document: its channel (marked id), its message id and its size.
pub type Key = (i64, i64, i64);

/// The key of a document, or `None` when one of the three is missing (`key_for_message`).
pub fn key_for(channel: i64, message: i64, size: i64) -> Option<Key> {
    (channel != 0 && message != 0 && size > 0).then_some((channel, message, size))
}

/// The cache's bounds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    pub max_total_bytes: i64,
    pub max_file_bytes: i64,
    pub ttl_seconds: f64,
}

impl Default for Limits {
    /// Python's: 96 MB in all, 128 MB a file, 15 minutes.
    fn default() -> Self {
        Self { max_total_bytes: 96 * 1024 * 1024, max_file_bytes: 128 * 1024 * 1024, ttl_seconds: 15.0 * 60.0 }
    }
}

/// What [`RangeCache::stats`] answers.
#[derive(Clone, Debug, PartialEq)]
pub struct Stats {
    pub files: usize,
    pub bytes: i64,
    pub inflight_ranges: usize,
    pub ttl_seconds: f64,
}

/// A part of a range one reader fetches. Release it with [`RangeCache::release_reservations`] when done, fetched or not.
#[derive(Clone, Debug, PartialEq)]
pub struct Reservation {
    pub start: i64,
    pub end: i64,
    id: u64,
}

/// Another reader is fetching an overlapping part: wait for it, then claim again.
#[derive(Clone, Debug)]
pub struct Waiter(watch::Receiver<bool>);

impl Waiter {
    /// Whether the reservation waited for was released.
    pub fn is_set(&self) -> bool {
        *self.0.borrow()
    }

    /// Wait until it is released. Bound the wait yourself (Python waits at most 90 s in all).
    pub async fn wait(&mut self) {
        let _ = self.0.wait_for(|done| *done).await;
    }
}

/// What [`RangeCache::claim_missing`] answers.
#[derive(Debug)]
pub enum Claim {
    /// The missing parts, now this reader's (empty when all is cached).
    Reserved(Vec<Reservation>),
    Wait(Waiter),
}

#[derive(Debug)]
struct Record {
    ranges: Vec<(i64, Vec<u8>)>,
    touched: f64,
}

struct Flight {
    start: i64,
    end: i64,
    id: u64,
    done: Arc<watch::Sender<bool>>,
}

/// A pinned range: its begin, its end and the file holding it.
pub type Pin = (i64, i64, PathBuf);

#[derive(Default)]
struct Inner {
    /// Least recently used first.
    files: Vec<(Key, Record)>,
    total: i64,
    inflight: Vec<(Key, Vec<Flight>)>,
    pinned: Vec<(Key, Vec<Pin>)>,
    scans: Vec<String>,
    root: Option<PathBuf>,
}

type Clock = Box<dyn Fn() -> f64 + Send + Sync>;

/// The cache. See the module.
pub struct RangeCache {
    inner: Mutex<Inner>,
    limits: Limits,
    clock: Clock,
    ids: AtomicU64,
}

impl Default for RangeCache {
    fn default() -> Self {
        Self::new()
    }
}

fn merge(ranges: Vec<(i64, Vec<u8>)>, start: i64, data: &[u8]) -> Vec<(i64, Vec<u8>)> {
    if data.is_empty() {
        return ranges;
    }
    let mut items = ranges;
    items.push((start, data.to_vec()));
    items.sort_by_key(|(begin, _)| *begin); // stable, as Python's sorted: the new range after an old one at the same start
    let mut merged: Vec<(i64, Vec<u8>)> = Vec::new();
    for (begin, chunk) in items {
        let Some((prev_start, prev)) = merged.last_mut() else {
            merged.push((begin, chunk));
            continue;
        };
        let prev_end = *prev_start + prev.len() as i64;
        if begin > prev_end {
            merged.push((begin, chunk));
            continue;
        }
        let union_end = prev_end.max(begin + chunk.len() as i64);
        prev.resize((union_end - *prev_start) as usize, 0);
        let at = (begin - *prev_start) as usize;
        prev[at..at + chunk.len()].copy_from_slice(&chunk);
    }
    merged
}

fn size(ranges: &[(i64, Vec<u8>)]) -> i64 {
    ranges.iter().map(|(_, b)| b.len() as i64).sum()
}

fn covered(ranges: &[(i64, i64)], start: i64, end: i64) -> Vec<(i64, i64)> {
    let mut sorted = ranges.to_vec();
    sorted.sort();
    let mut cursor = start;
    let mut missing = Vec::new();
    for (begin, finish) in sorted {
        if finish <= cursor || begin >= end {
            continue;
        }
        if begin > cursor {
            missing.push((cursor, begin.min(end)));
        }
        cursor = cursor.max(finish);
        if cursor >= end {
            break;
        }
    }
    if cursor < end {
        missing.push((cursor, end));
    }
    missing.into_iter().filter(|(a, b)| b > a).collect()
}

impl Inner {
    fn position(&self, key: &Key) -> Option<usize> {
        self.files.iter().position(|(k, _)| k == key)
    }

    fn expire(&mut self, now: f64, ttl: f64) {
        let mut total = self.total;
        self.files.retain(|(_, r)| {
            let keep = now - r.touched <= ttl;
            if !keep {
                total -= size(&r.ranges);
            }
            keep
        });
        self.total = total;
    }

    /// Touch a file and make it the most recently used; answer its ranges as (begin, end), pinned ones included.
    fn touch(&mut self, key: &Key, now: f64) -> Vec<(i64, i64)> {
        let mut ranges = Vec::new();
        if let Some(i) = self.position(key) {
            let (k, mut record) = self.files.remove(i);
            record.touched = now;
            ranges.extend(record.ranges.iter().map(|(b, d)| (*b, *b + d.len() as i64)));
            self.files.push((k, record));
        }
        ranges.extend(self.pins(key).iter().map(|(b, e, _)| (*b, *e)));
        ranges
    }

    fn pins(&self, key: &Key) -> &[Pin] {
        self.pinned.iter().find(|(k, _)| k == key).map(|(_, rows)| rows.as_slice()).unwrap_or(&[])
    }
}

impl RangeCache {
    /// Python's limits and a monotonic clock.
    pub fn new() -> Self {
        let started = Instant::now();
        Self::with(Limits::default(), Box::new(move || started.elapsed().as_secs_f64()))
    }

    /// Given limits and a clock that answers seconds.
    pub fn with(limits: Limits, clock: Clock) -> Self {
        Self { inner: Mutex::new(Inner::default()), limits, clock, ids: AtomicU64::new(1) }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Keep `data`, the bytes of `key` from `offset`.
    pub fn store(&self, key: Option<Key>, offset: i64, data: &[u8]) {
        let Some(key) = key else { return };
        if data.is_empty() {
            return;
        }
        let now = (self.clock)();
        let Limits { max_total_bytes, max_file_bytes, ttl_seconds } = self.limits;
        let mut w = self.lock();
        w.expire(now, ttl_seconds);
        let record = match w.position(&key) {
            Some(i) => w.files.remove(i).1,
            None => Record { ranges: Vec::new(), touched: now },
        };
        let before = size(&record.ranges);
        let mut ranges = merge(record.ranges, offset, data);
        let after = size(&ranges);
        w.total += after - before;
        if after > max_file_bytes {
            // keep the ranges furthest into the file, up to the file's limit
            let mut keep = Vec::new();
            let mut budget = max_file_bytes;
            for (mut begin, mut blob) in ranges.into_iter().rev() {
                if budget <= 0 {
                    break;
                }
                if blob.len() as i64 > budget {
                    let cut = blob.len() - budget as usize;
                    begin += cut as i64;
                    blob.drain(..cut);
                }
                budget -= blob.len() as i64;
                keep.push((begin, blob));
            }
            keep.reverse();
            w.total += size(&keep) - after;
            ranges = keep;
        }
        w.files.push((key, Record { ranges, touched: now }));
        // over the limit: the least recently used other files first; this one was just used, so it goes last
        while w.total > max_total_bytes && w.files.len() > 1 {
            let (_, old) = w.files.remove(0);
            w.total -= size(&old.ranges);
        }
        if w.total > max_total_bytes && !w.files.is_empty() {
            let last = w.files.len() - 1;
            let mut ranges = std::mem::take(&mut w.files[last].1.ranges);
            let holds = |(b, d): &(i64, Vec<u8>)| *b <= offset && offset < *b + d.len() as i64;
            // the range holding the bytes just stored last, the others by position
            ranges.sort_by_key(|r| (holds(r), r.0));
            while !ranges.is_empty() && w.total > max_total_bytes && !holds(&ranges[0]) {
                w.total -= ranges.remove(0).1.len() as i64;
            }
            ranges.sort_by_key(|r| r.0);
            w.files[last].1.ranges = ranges;
        }
        w.total = w.total.max(0);
    }

    /// The exact bytes of `[offset, offset + length)`, from memory or from a pin, or `None` when any byte is not cached. An empty
    /// read answers empty bytes; a negative one `None`.
    pub fn read(&self, key: Option<Key>, offset: i64, length: i64) -> Option<Vec<u8>> {
        let key = match key {
            Some(key) if length > 0 => key,
            _ => return (length == 0).then(Vec::new),
        };
        let (start, end) = (offset, offset + length);
        let now = (self.clock)();
        let mut w = self.lock();
        w.expire(now, self.limits.ttl_seconds);
        if let Some(i) = w.position(&key) {
            let (k, mut record) = w.files.remove(i);
            record.touched = now;
            w.files.push((k, record));
        }
        let memory: Vec<(i64, i64, usize)> = match w.position(&key) {
            Some(i) => w.files[i].1.ranges.iter().enumerate().map(|(j, (b, d))| (*b, *b + d.len() as i64, j)).collect(),
            None => Vec::new(),
        };
        let pinned: Vec<Pin> = w.pins(&key).to_vec();
        let mut cursor = start;
        let mut out = Vec::with_capacity(length as usize);
        while cursor < end {
            // the copy reaching furthest; memory before disk when they reach as far
            let best_memory = memory.iter().filter(|(b, f, _)| *b <= cursor && cursor < *f).max_by_key(|(_, f, _)| *f);
            // the first pin reaching furthest, as Python's max() takes the first
            let best_disk = pinned.iter().filter(|(b, f, _)| *b <= cursor && cursor < *f).fold(None, |best: Option<&Pin>, x| match best {
                Some(b) if b.1 >= x.1 => Some(b),
                _ => Some(x),
            });
            let take_memory = match (best_memory, best_disk) {
                (None, None) => return None,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (Some(m), Some(d)) => m.1 >= d.1,
            };
            if take_memory {
                let (begin, finish, j) = *best_memory.expect("chosen");
                let take_end = end.min(finish);
                let i = w.position(&key).expect("in memory");
                let blob = &w.files[i].1.ranges[j].1;
                out.extend_from_slice(&blob[(cursor - begin) as usize..(take_end - begin) as usize]);
                cursor = take_end;
            } else {
                let (begin, finish, path) = best_disk.expect("chosen").clone();
                let take_end = end.min(finish);
                let mut chunk = Vec::new();
                let read = fs::File::open(&path).and_then(|mut fh| {
                    fh.seek(SeekFrom::Start((cursor - begin) as u64))?;
                    fh.take((take_end - cursor) as u64).read_to_end(&mut chunk)
                });
                if read.is_err() {
                    if let Some((_, rows)) = w.pinned.iter_mut().find(|(k, _)| *k == key) {
                        rows.retain(|(_, _, p)| *p != path);
                    }
                    return None;
                }
                if chunk.len() as i64 != take_end - cursor {
                    return None;
                }
                out.extend_from_slice(&chunk);
                cursor = take_end;
            }
        }
        Some(out)
    }

    /// The parts of `[offset, offset + length)` not cached, as `[start, end)` spans.
    pub fn gaps(&self, key: Option<Key>, offset: i64, length: i64) -> Vec<(i64, i64)> {
        if length <= 0 {
            return Vec::new();
        }
        let now = (self.clock)();
        let mut w = self.lock();
        w.expire(now, self.limits.ttl_seconds);
        let ranges = match key {
            Some(key) => w.touch(&key, now),
            None => Vec::new(),
        };
        covered(&ranges, offset, offset + length)
    }

    /// Reserve the missing parts of `[offset, offset + length)` for this reader, or answer the reservation of another reader that
    /// overlaps it.
    pub fn claim_missing(&self, key: Option<Key>, offset: i64, length: i64) -> Claim {
        let key = match key {
            Some(key) if length > 0 => key,
            _ => return Claim::Reserved(Vec::new()),
        };
        let (start, end) = (offset, offset + length);
        let now = (self.clock)();
        let mut w = self.lock();
        w.expire(now, self.limits.ttl_seconds);
        let ranges = w.touch(&key, now);
        if let Some((_, flights)) = w.inflight.iter().find(|(k, _)| *k == key) {
            if let Some(f) = flights.iter().find(|f| f.start < end && f.end > start) {
                return Claim::Wait(Waiter(f.done.subscribe()));
            }
        }
        let mut reservations = Vec::new();
        let mut flights = Vec::new();
        for (a, b) in covered(&ranges, start, end) {
            let id = self.ids.fetch_add(1, Ordering::Relaxed);
            reservations.push(Reservation { start: a, end: b, id });
            flights.push(Flight { start: a, end: b, id, done: Arc::new(watch::channel(false).0) });
        }
        if !flights.is_empty() {
            match w.inflight.iter_mut().find(|(k, _)| *k == key) {
                Some((_, list)) => list.extend(flights),
                None => w.inflight.push((key, flights)),
            }
        }
        Claim::Reserved(reservations)
    }

    /// Release reservations: whoever waits for them looks again.
    pub fn release_reservations(&self, key: Option<Key>, reservations: &[Reservation]) {
        let Some(key) = key else { return };
        if reservations.is_empty() {
            return;
        }
        let mut done = Vec::new();
        {
            let mut w = self.lock();
            if let Some(i) = w.inflight.iter().position(|(k, _)| *k == key) {
                let list = std::mem::take(&mut w.inflight[i].1);
                let (gone, keep): (Vec<Flight>, Vec<Flight>) = list.into_iter().partition(|f| reservations.iter().any(|r| r.id == f.id));
                done.extend(gone.into_iter().map(|f| f.done));
                if keep.is_empty() {
                    w.inflight.remove(i);
                } else {
                    w.inflight[i].1 = keep;
                }
            }
        }
        for sender in done {
            sender.send_replace(true);
        }
    }

    /// Open a scan: pins can be made until the last scan ends. Answers the scan's token.
    pub fn begin_scan(&self) -> std::io::Result<String> {
        let token = format!("{:016x}{:016x}", std::process::id() as u64, self.ids.fetch_add(1, Ordering::Relaxed));
        let mut w = self.lock();
        if w.root.is_none() {
            w.root = Some(temp_folder()?);
        }
        w.scans.push(token.clone());
        Ok(token)
    }

    /// End a scan; when it is the last one, the pins and their folder go.
    pub fn end_scan(&self, token: Option<&str>) {
        let root = {
            let mut w = self.lock();
            if let Some(token) = token {
                w.scans.retain(|t| t != token);
            }
            if w.scans.is_empty() && w.root.is_some() {
                w.pinned.clear();
                w.root.take()
            } else {
                None
            }
        };
        if let Some(root) = root {
            let _ = fs::remove_dir_all(root);
        }
    }

    /// Copy cached `(offset, length)` ranges of `key` to the scan's folder. Ranges not cached, or no scan open, are passed over.
    /// Answers how many bytes were pinned. A pin that cannot be written is passed over too (Python raises; its callers ignore it).
    pub fn pin_ranges(&self, key: Option<Key>, ranges: &[(i64, i64)]) -> i64 {
        let Some(key) = key else { return 0 };
        let mut pinned = 0;
        for &(offset, length) in ranges {
            let (offset, length) = (offset.max(0), length.max(0));
            if length <= 0 {
                continue;
            }
            let Some(payload) = self.read(Some(key), offset, length) else { continue };
            if payload.len() as i64 != length {
                continue;
            }
            let mut w = self.lock();
            let Some(root) = w.root.clone() else { continue };
            let target = root.join(pin_path(key, offset, length));
            if write_whole(&target, &payload).is_err() {
                continue;
            }
            let rows = match w.pinned.iter().position(|(k, _)| *k == key) {
                Some(i) => &mut w.pinned[i].1,
                None => {
                    w.pinned.push((key, Vec::new()));
                    &mut w.pinned.last_mut().expect("pushed").1
                }
            };
            rows.retain(|(b, e, _)| !(*b == offset && *e == offset + length));
            rows.push((offset, offset + length, target));
            pinned += length;
        }
        pinned
    }

    pub fn stats(&self) -> Stats {
        let w = self.lock();
        Stats { files: w.files.len(), bytes: w.total, inflight_ranges: w.inflight.iter().map(|(_, l)| l.len()).sum(), ttl_seconds: self.limits.ttl_seconds }
    }

    /// The files in memory, least recently used first, each with its ranges as (begin, length). For tests and diagnostics.
    pub fn files(&self) -> Vec<(Key, Vec<(i64, usize)>)> {
        self.lock().files.iter().map(|(k, r)| (*k, r.ranges.iter().map(|(b, d)| (*b, d.len())).collect())).collect()
    }

    /// The pins of `key` as (begin, end, file).
    pub fn pins(&self, key: Key) -> Vec<Pin> {
        self.lock().pins(&key).to_vec()
    }

    /// The scan's folder, while a scan is open.
    pub fn scan_folder(&self) -> Option<PathBuf> {
        self.lock().root.clone()
    }
}

/// Where a pin is kept under the scan's folder: `<channel>/<message>_<size>/<offset>_<length>.bin`, as Python names it.
pub fn pin_path(key: Key, offset: i64, length: i64) -> PathBuf {
    PathBuf::from(key.0.to_string()).join(format!("{}_{}", key.1, key.2)).join(format!("{offset}_{length}.bin"))
}

fn temp_folder() -> std::io::Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let base = std::env::temp_dir();
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
        let path = base.join(format!("archive-x-scan-ranges-{}-{n}-{nanos:08x}", std::process::id()));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Write a file whole, through a temporary file renamed into place, so a reader never sees half of it.
fn write_whole(target: &Path, payload: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = target.parent() {
        fs::create_dir_all(dir)?;
    }
    let temp = target.with_extension(format!("tmp-{:?}", std::thread::current().id()).replace(['(', ')'], ""));
    let result = (|| {
        let mut fh = fs::File::create(&temp)?;
        fh.write_all(payload)?;
        fh.sync_all()?;
        fs::rename(&temp, target)
    })();
    let _ = fs::remove_file(&temp);
    result
}
