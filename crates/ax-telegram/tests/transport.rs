//! `ax_telegram::transport::RangeSource` reads as Python's `DirectTelegramRangeSource` does: every case of `transport_cases.json`,
//! recorded from Python on the Python fake Telegram by `tools/parity/gen_range_transport_vectors.py`, is run here on the Rust fake over
//! the same world and a shared cache holding the same ranges. Compared: each read's answer, every `get_file` request, the count of each
//! call, what was done around them in order (sleeps of a second or more, what the governor was told), the reader's counts, and the
//! shared cache afterwards. Python's sleeps under a second, its own pacing without a governor, are not recorded and not ported.

use std::sync::Mutex;
use std::time::Duration;

use ax_telegram::fake::{document_bytes, FakeTelegram};
use ax_telegram::range::{RangeError, RangePacing};
use ax_telegram::range_cache::RangeCache;
use ax_telegram::transport::{RangeSource, SourceError, SourcePacing};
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
    let cases: Value = serde_json::from_str(include_str!("transport_cases.json")).unwrap();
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
        let mut source = RangeSource::new(&tg, message, &pacing, Some(&cache), case["fingerprint"].as_bool().unwrap());
        let mut answers = Vec::new();
        if let Some(block) = case["block"].as_i64() {
            if source.use_block_size(block).is_err() {
                answers.push(json!({"error": "bad_block_size"}));
            }
        }
        for read in case["reads"].as_array().unwrap() {
            let answer = match source.get_range(read[0].as_i64().unwrap(), read[1].as_i64().unwrap()).await {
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

/// The answers are the file's own bytes, read again here from the fake's rule rather than from a digest.
#[tokio::test]
async fn the_bytes_are_the_files() {
    let world = json!({"channels": [{"id": CH, "messages": [{"id": 10, "document": {"id": 7001, "name": "a", "size": 3_000_000}}]}]});
    let tg = FakeTelegram::new(&world);
    let cache = RangeCache::new();
    let pacing = Recorder::new(false);
    let message = tg.messages(CH, &[10]).await.unwrap().remove(0).unwrap();
    let mut source = RangeSource::new(&tg, message, &pacing, Some(&cache), false);
    for (offset, length) in [(0, 10), (524_280, 20), (1_000_000, 1_200_000), (2_999_990, 100)] {
        let want = document_bytes(7001, offset, length.min(3_000_000 - offset));
        assert_eq!(source.get_range(offset, length).await.unwrap(), want, "{offset}+{length}");
    }
    let mut lane = RangeSource::new(&tg, source.message().clone(), &pacing, None, true);
    assert_eq!(lane.get_range(2_934_464, 65_536).await.unwrap(), document_bytes(7001, 2_934_464, 65_536));
}

/// Two readers of one block at once share it: the second waits for the first one's claim and takes the block from the cache.
#[tokio::test]
async fn two_readers_of_one_block_ask_once() {
    let world = json!({"channels": [{"id": CH, "messages": [{"id": 10, "document": {"id": 7001, "name": "a", "size": 3_000_000}}]}]});
    let tg = FakeTelegram::new(&world);
    let cache = RangeCache::new();
    let pacing = Recorder::new(false);
    let message = tg.messages(CH, &[10]).await.unwrap().remove(0).unwrap();
    let mut first = RangeSource::new(&tg, message.clone(), &pacing, Some(&cache), false);
    let mut second = RangeSource::new(&tg, message, &pacing, Some(&cache), false);
    let (a, b) = tokio::join!(first.get_range(100, 1000), second.get_range(5000, 1000));
    assert_eq!(a.unwrap(), document_bytes(7001, 100, 1000));
    assert_eq!(b.unwrap(), document_bytes(7001, 5000, 1000));
    assert_eq!(tg.calls()["get_file"], 1);
    assert_eq!(cache.stats().inflight_ranges, 0);
}

/// Without a shared cache the reader keeps the blocks it read: a read inside one, up to its very end, asks nothing; a new block size
/// forgets them.
#[tokio::test]
async fn without_a_shared_cache_the_reader_keeps_its_blocks() {
    let world = json!({"channels": [{"id": CH, "messages": [{"id": 10, "document": {"id": 7001, "name": "a", "size": 3_000_000}}]}]});
    let tg = FakeTelegram::new(&world);
    let pacing = Recorder::new(false);
    let message = tg.messages(CH, &[10]).await.unwrap().remove(0).unwrap();
    let mut source = RangeSource::new(&tg, message, &pacing, None, false);
    assert_eq!(source.get_range(100, 1000).await.unwrap(), document_bytes(7001, 100, 1000));
    assert_eq!(source.get_range(524_188, 100).await.unwrap(), document_bytes(7001, 524_188, 100));
    assert_eq!(source.get_range(0, 524_288).await.unwrap(), document_bytes(7001, 0, 524_288));
    assert_eq!(tg.calls()["get_file"], 1);
    assert_eq!(tg.reads(), vec![(7001, 0, 524_288)]);
    source.use_block_size(64 * 1024).unwrap();
    assert_eq!(source.get_range(100, 1000).await.unwrap(), document_bytes(7001, 100, 1000));
    assert_eq!(tg.reads().last(), Some(&(7001, 0, 65_536)));
}
