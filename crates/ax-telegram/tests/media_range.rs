//! `ax_telegram::media_range::MediaRangeSource` reads as Python's media reader (`core/telegram_media_range_resource.py`) does: every
//! case of `media_range_cases.json`, recorded from Python on the Python fake Telegram by `tools/parity/gen_media_range_vectors.py`, is
//! run here on the Rust fake over the same world and a shared cache holding the same ranges. Compared: each read's answer, every `get_file` request, the count of each
//! call, what was done around them in order (sleeps of a second or more, what the governor was told), the reader's counts, and the
//! shared cache afterwards. Python's sleeps under a second, its own pacing without a governor, are not recorded and not ported.

use std::sync::Mutex;
use std::time::Duration;

use ax_telegram::fake::{document_bytes, FakeTelegram};
use ax_telegram::media_range::{cover, MediaPacing, MediaRangeSource, CHUNK_CACHE_BYTES};
use ax_telegram::range::{RangeError, RangePacing};
use ax_telegram::range_cache::RangeCache;
use ax_telegram::transport::{SourceError, SourcePacing};
use ax_telegram::{TelegramApi, TelegramError};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const CH: i64 = -1001000000001;

/// Records what the reader did. With `governor` false it is the case without a governor: it is told nothing, and a FloodWait is
/// slept by the shared read.
struct Recorder {
    governor: bool,
    events: Mutex<Vec<Value>>,
}

impl Recorder {
    fn new(governor: bool) -> Self {
        Self { governor, events: Mutex::new(Vec::new()) }
    }

    fn note(&self, event: Value) {
        if self.governor {
            self.events.lock().unwrap().push(event);
        }
    }
}

impl RangePacing for Recorder {
    fn status(&self, _text: &str, _seconds: u32) {}

    fn note_floodwait(&self, seconds: u32, channel: i64, message: i64) -> bool {
        self.note(json!(["note_floodwait", seconds, channel, message]));
        self.governor
    }

    async fn sleep(&self, seconds: u32) {
        self.events.lock().unwrap().push(json!(["sleep", seconds]));
    }

    fn reference_refreshed(&self, channel: i64, message: i64) {
        self.note(json!(["reference_refreshed", channel, message]));
    }
}

impl MediaPacing for Recorder {
    fn bytes_read(&self, bytes: usize) {
        self.events.lock().unwrap().push(json!(["bytes", bytes]));
    }
}

impl SourcePacing for Recorder {
    fn range_succeeded(&self, bytes: usize, _elapsed: Duration) {
        self.note(json!(["range_success", bytes]));
    }

    fn range_failed(&self) {
        self.note(json!(["range_failure"]));
    }
}

fn digest(data: &[u8]) -> Value {
    json!({"len": data.len(), "sha256": hex(&Sha256::digest(data))})
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn plain_error(e: SourceError) -> Value {
    match e {
        SourceError::Range(RangeError::NoDocument) => json!({"error": "no_document"}),
        SourceError::Range(RangeError::ShortRead { .. }) => json!({"error": "short_read"}),
        SourceError::Range(RangeError::Telegram(TelegramError::FloodWait { seconds })) => json!({"error": "flood_wait", "seconds": seconds}),
        SourceError::Range(RangeError::Telegram(other)) => json!({"error": other.kind()}),
        other => json!({"error": format!("{other:?}")}),
    }
}

fn cache_state(cache: &RangeCache) -> Value {
    let files: Vec<Value> = cache.files().into_iter().map(|(k, r)| json!([[k.0, k.1, k.2], r.iter().map(|(b, l)| json!([b, l])).collect::<Vec<_>>()])).collect();
    json!({"files": files, "inflight": cache.stats().inflight_ranges})
}

#[tokio::test]
async fn every_case_reads_as_python() {
    let cases: Value = serde_json::from_str(include_str!("media_range_cases.json")).unwrap();
    let cases = cases["cases"].as_array().unwrap();
    assert!(cases.len() >= 27);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let tg = FakeTelegram::new(&case["world"]);
        let cache = RangeCache::new();
        let size = case["world"]["channels"][0]["messages"][0]["document"]["size"].as_i64().unwrap_or(0);
        for c in case["cached"].as_array().unwrap() {
            let (begin, length) = (c[0].as_i64().unwrap(), c[1].as_i64().unwrap());
            cache.store(Some((CH, 10, size)), begin, &document_bytes(7001, begin, length));
        }
        let pacing = Recorder::new(case["governor"].as_bool().unwrap());
        let message = tg.messages(CH, &[10]).await.unwrap().remove(0).unwrap();
        let mut source = MediaRangeSource::new(&tg, message, &pacing, Some(&cache));
        let mut answers = Vec::new();
        for read in case["reads"].as_array().unwrap() {
            let answer = match read[0].as_str().unwrap() {
                "range" => source.get_range(read[1].as_i64().unwrap(), read[2].as_i64().unwrap()).await,
                _ => source.get_chunk(read[1].as_i64().unwrap()).await,
            };
            let answer = match answer {
                Ok(data) => digest(&data),
                Err(e) => plain_error(e),
            };
            answers.push(answer);
        }
        assert_eq!(Value::Array(answers), case["answers"], "{name}: answers");
        let requests: Vec<Value> = tg.reads().into_iter().map(|(d, o, l)| json!([d, o, l])).collect();
        assert_eq!(Value::Array(requests), case["requests"], "{name}: requests");
        let calls: serde_json::Map<String, Value> = tg.calls().into_iter().map(|(k, v)| (k.to_string(), json!(v))).collect();
        assert_eq!(Value::Object(calls), case["calls"], "{name}: calls");
        assert_eq!(json!(source.rpc_requests), case["rpc_requests"], "{name}: requests made");
        assert_eq!(json!(source.bytes_received), case["bytes_received"], "{name}: bytes received");
        drop(source);
        assert_eq!(Value::Array(pacing.events.into_inner().unwrap()), case["events"], "{name}: events");
        assert_eq!(cache_state(&cache), case["cache"], "{name}: cache");
    }
}

/// The answers are the file's own bytes, read again here from the fake's rule rather than from a digest; and without a shared cache
/// a precise read is fetched once.
#[tokio::test]
async fn the_bytes_are_the_files() {
    let world = json!({"channels": [{"id": CH, "messages": [{"id": 10, "document": {"id": 7001, "name": "a", "size": 3_000_000}}]}]});
    let tg = FakeTelegram::new(&world);
    let cache = RangeCache::new();
    let pacing = Recorder::new(false);
    let message = tg.messages(CH, &[10]).await.unwrap().remove(0).unwrap();
    let mut source = MediaRangeSource::new(&tg, message.clone(), &pacing, Some(&cache));
    for (offset, length) in [(0, 10), (524_280, 20), (1_000_000, 1_200_000), (2_999_990, 100)] {
        let want = document_bytes(7001, offset, length.min(3_000_000 - offset));
        assert_eq!(source.get_range(offset, length).await.unwrap(), want, "{offset}+{length}");
    }
    assert_eq!(source.get_chunk(2).await.unwrap(), document_bytes(7001, 2 * 1_048_576, 3_000_000 - 2 * 1_048_576));
    let before = tg.calls()["get_file"];
    let mut bare = MediaRangeSource::new(&tg, message, &pacing, None);
    assert_eq!(bare.get_range(100, 1_100_000).await.unwrap(), document_bytes(7001, 100, 1_100_000));
    assert_eq!(tg.calls()["get_file"] - before, 2, "two requests, split at the MiB");
}

/// The chunks kept: the last 32 MiB, the one read last kept longest.
#[tokio::test]
async fn the_reader_keeps_the_last_32_mib_of_chunks() {
    let world = json!({"channels": [{"id": CH, "messages": [{"id": 10, "document": {"id": 7001, "name": "a", "size": 40 * 1_048_576}}]}]});
    let tg = FakeTelegram::new(&world);
    let pacing = Recorder::new(false);
    let message = tg.messages(CH, &[10]).await.unwrap().remove(0).unwrap();
    let mut source = MediaRangeSource::new(&tg, message, &pacing, None);
    for index in 0..33 {
        source.get_chunk(index).await.unwrap();
    }
    assert_eq!(tg.calls()["get_file"], 33);
    assert_eq!(CHUNK_CACHE_BYTES, 32 * 1_048_576);
    source.get_chunk(32).await.unwrap();
    source.get_chunk(1).await.unwrap();
    assert_eq!(tg.calls()["get_file"], 33, "chunks 1 and 32 are kept");
    source.get_chunk(0).await.unwrap();
    assert_eq!(tg.calls()["get_file"], 34, "chunk 0 was let go first");
    source.get_chunk(1).await.unwrap();
    assert_eq!(tg.calls()["get_file"], 34, "chunk 1 was read again lately, so it stays");
}

#[test]
fn cover_joins_pieces_or_finds_the_gap() {
    let pieces = vec![(10, vec![1, 2, 3, 4]), (0, vec![9; 10]), (14, vec![5, 6])];
    assert_eq!(cover(&pieces, 8, 16), Some(vec![9, 9, 1, 2, 3, 4, 5, 6]));
    assert_eq!(cover(&pieces, 0, 17), None);
    assert_eq!(cover(&[(0, vec![1, 2]), (3, vec![4])], 0, 4), None);
    assert_eq!(cover(&[], 5, 5), Some(vec![]));
}

/// A shared cache too small for the read lets its pieces go while they are fetched: the reader answers from the pieces it holds, with
/// no request more (Python's "did not cover" failures of snapshots on a busy PC).
#[tokio::test]
async fn a_cache_that_lets_the_bytes_go_is_covered_by_what_was_fetched() {
    use ax_telegram::range_cache::Limits;
    let world = json!({"channels": [{"id": CH, "messages": [{"id": 10, "document": {"id": 7001, "name": "a", "size": 3_000_000}}]}]});
    let tg = FakeTelegram::new(&world);
    let tiny = Limits { max_total_bytes: 4096, max_file_bytes: 4096, ttl_seconds: 900.0 };
    let cache = RangeCache::with(tiny, Box::new(|| 0.0));
    let pacing = Recorder::new(false);
    let message = tg.messages(CH, &[10]).await.unwrap().remove(0).unwrap();
    let mut source = MediaRangeSource::new(&tg, message, &pacing, Some(&cache));
    assert_eq!(source.get_range(1000, 1_500_000).await.unwrap(), document_bytes(7001, 1000, 1_500_000));
    assert_eq!(tg.calls()["get_file"], 2, "{:?}", tg.reads());
    assert_eq!(cache.stats().inflight_ranges, 0);
}
