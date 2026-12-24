//! `ax_telegram::range::fetch_aligned_range` reads as Python's `fetch_aligned_range` does: every case of `range_cases.json`, recorded
//! from Python on the Python fake Telegram by `tools/parity/gen_range_vectors.py`, is run here on the Rust fake over the same world.
//! Compared: the answer (its length and SHA-256, or the error), every `get_file` request, the count of each call, and what was done
//! around them in order (the status shown, the sleeps, what the governor was told).

use std::sync::Mutex;

use ax_telegram::fake::FakeTelegram;
use ax_telegram::range::{fetch_aligned_range, plan, CachePolicy, RangeError, RangeOptions, RangePacing};
use ax_telegram::range_cache::RangeCache;
use ax_telegram::{TelegramApi, TelegramError};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// Records what the read did. With `governor` false it is the case without a governor: it takes no note of a FloodWait and is told
/// of no refresh, as Python's governor-less read tells no one.
struct Recorder {
    governor: bool,
    events: Mutex<Vec<Value>>,
}

impl RangePacing for Recorder {
    fn status(&self, text: &str, seconds: u32) {
        self.events.lock().unwrap().push(json!(["status", text, seconds]));
    }

    fn note_floodwait(&self, seconds: u32, channel: i64, message: i64) -> bool {
        if self.governor {
            self.events.lock().unwrap().push(json!(["note_floodwait", seconds, channel, message]));
        }
        self.governor
    }

    async fn sleep(&self, seconds: u32) {
        self.events.lock().unwrap().push(json!(["sleep", seconds]));
    }

    fn reference_refreshed(&self, channel: i64, message: i64) {
        if self.governor {
            self.events.lock().unwrap().push(json!(["reference_refreshed", channel, message]));
        }
    }
}

fn plain_error(e: RangeError) -> Value {
    match e {
        RangeError::NoDocument => json!({"error": "no_document"}),
        RangeError::ShortRead { .. } => json!({"error": "short_read"}),
        RangeError::CacheWaitTimeout => json!({"error": "cache_wait_timeout"}),
        RangeError::Telegram(TelegramError::FloodWait { seconds }) => json!({"error": "flood_wait", "seconds": seconds}),
        RangeError::Telegram(other) => json!({"error": other.kind()}),
    }
}

#[tokio::test]
async fn every_case_reads_as_python() {
    let cases: Value = serde_json::from_str(include_str!("range_cases.json")).unwrap();
    let cases = cases["cases"].as_array().unwrap();
    assert!(cases.len() >= 18);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let tg = FakeTelegram::new(&case["world"]);
        let pacing = Recorder { governor: case["governor"].as_bool().unwrap(), events: Mutex::new(Vec::new()) };
        let cache = RangeCache::new();
        let size = case["world"]["channels"][0]["messages"][0]["document"]["size"].as_i64().unwrap_or(0);
        for c in case["cached"].as_array().unwrap() {
            let (begin, length) = (c[0].as_i64().unwrap(), c[1].as_i64().unwrap());
            cache.store(Some((-1001000000001, 10, size)), begin, &ax_telegram::fake::document_bytes(7001, begin, length));
        }
        let cache_policy = match case["policy"].as_str().unwrap() {
            "none" => CachePolicy::None,
            "caller" => CachePolicy::Caller,
            "coalesce" => CachePolicy::Coalesce,
            other => panic!("unknown policy {other}"),
        };
        let options = RangeOptions { message_scoped_floodwait: case["scoped"].as_bool().unwrap(), cache_policy, cache: Some(&cache) };
        let mut message = tg.messages(-1001000000001, &[10]).await.unwrap().remove(0).unwrap();
        let answer = match fetch_aligned_range(&tg, &mut message, case["offset"].as_i64().unwrap(), case["amount"].as_i64().unwrap(), options, &pacing).await {
            Ok(data) => json!({"len": data.len(), "sha256": format!("{:x}", Sha256::digest(&data))}),
            Err(e) => plain_error(e),
        };
        assert_eq!(answer, case["answer"], "{name}: answer");
        let reads: Vec<Value> = tg.reads().into_iter().map(|(d, o, l)| json!([d, o, l])).collect();
        assert_eq!(Value::Array(reads), case["reads"], "{name}: reads");
        assert_eq!(serde_json::to_value(tg.calls()).unwrap(), case["calls"], "{name}: calls");
        assert_eq!(Value::Array(pacing.events.into_inner().unwrap()), case["events"], "{name}: events");
        let files: Vec<Value> = cache.files().into_iter().map(|(k, r)| json!([[k.0, k.1, k.2], r.iter().map(|(b, l)| json!([b, l])).collect::<Vec<_>>()])).collect();
        assert_eq!(json!({"files": files, "inflight": cache.stats().inflight_ranges}), case["cache"], "{name}: cache");
    }
}

#[tokio::test]
async fn the_plan_is_the_requests_python_makes() {
    // the reads Python made on a clean run are exactly the plan of the aligned span
    let cases: Value = serde_json::from_str(include_str!("range_cases.json")).unwrap();
    for case in cases["cases"].as_array().unwrap() {
        if case["world"].get("faults").is_some()
            || case["world"].get("reference_lifetime").is_some()
            || case["answer"].get("error").is_some()
            || !case["cached"].as_array().unwrap().is_empty()
        {
            continue;
        }
        let size = case["world"]["channels"][0]["messages"][0]["document"]["size"].as_i64().unwrap();
        let start = case["offset"].as_i64().unwrap();
        let end = (start + case["amount"].as_i64().unwrap()).min(size);
        let planned: Vec<Value> = if end > start { plan(start, end, size) } else { vec![] }.into_iter().map(|(o, l)| json!([7001, o, l])).collect();
        assert_eq!(Value::Array(planned), case["reads"], "{}", case["name"]);
    }
}

/// The fake Telegram, but every file read lets other tasks run first, as a real network read does; so two reads overlap.
struct Yielding<'a>(&'a FakeTelegram);

impl TelegramApi for Yielding<'_> {
    async fn me(&self) -> ax_telegram::Result<ax_telegram::Me> {
        self.0.me().await
    }
    async fn channel(&self, peer: i64) -> ax_telegram::Result<ax_telegram::Channel> {
        self.0.channel(peer).await
    }
    async fn messages(&self, peer: i64, ids: &[i64]) -> ax_telegram::Result<Vec<Option<ax_telegram::Message>>> {
        self.0.messages(peer, ids).await
    }
    async fn history(&self, peer: i64, offset_id: i64, limit: usize) -> ax_telegram::Result<Vec<ax_telegram::Message>> {
        self.0.history(peer, offset_id, limit).await
    }
    async fn send_file(&self, peer: i64, upload: &ax_telegram::Upload, caption: &str) -> ax_telegram::Result<ax_telegram::Message> {
        self.0.send_file(peer, upload, caption).await
    }
    async fn edit_text(&self, peer: i64, id: i64, text: &str) -> ax_telegram::Result<ax_telegram::Message> {
        self.0.edit_text(peer, id, text).await
    }
    async fn forward(&self, to: i64, from: i64, ids: &[i64]) -> ax_telegram::Result<Vec<Option<ax_telegram::Message>>> {
        self.0.forward(to, from, ids).await
    }
    async fn delete(&self, peer: i64, ids: &[i64]) -> ax_telegram::Result<usize> {
        self.0.delete(peer, ids).await
    }
    async fn get_file(&self, location: &ax_telegram::FileLocation, offset: i64, limit: i64) -> ax_telegram::Result<Vec<u8>> {
        tokio::task::yield_now().await;
        self.0.get_file(location, offset, limit).await
    }
}

struct Quiet;

impl RangePacing for Quiet {
    fn status(&self, _: &str, _: u32) {}
    fn note_floodwait(&self, _: u32, _: i64, _: i64) -> bool {
        false
    }
    async fn sleep(&self, _: u32) {}
    fn reference_refreshed(&self, _: i64, _: i64) {}
}

async fn two_overlapping_reads(policy: CachePolicy) -> u64 {
    let world = json!({"channels": [{"id": -1001000000001_i64, "messages": [{"id": 10, "document": {"id": 7001, "name": "a", "size": 3_000_000}}]}]});
    let fake = FakeTelegram::new(&world);
    let tg = Yielding(&fake);
    let cache = RangeCache::new();
    let options = RangeOptions { cache_policy: policy, cache: Some(&cache), ..Default::default() };
    let mut first = tg.messages(-1001000000001, &[10]).await.unwrap().remove(0).unwrap();
    let mut second = first.clone();
    let (a, b) = tokio::join!(fetch_aligned_range(&tg, &mut first, 5, 2_000_000, options, &Quiet), fetch_aligned_range(&tg, &mut second, 1000, 1_500_000, options, &Quiet));
    assert_eq!(a.unwrap(), ax_telegram::fake::document_bytes(7001, 5, 2_000_000));
    assert_eq!(b.unwrap(), ax_telegram::fake::document_bytes(7001, 1000, 1_500_000));
    assert_eq!(cache.stats().inflight_ranges, 0);
    fake.calls()["get_file"]
}

/// Two readers of one range at once: with `Coalesce` the second waits for the first one's claim and answers from the cache, so the
/// bytes are fetched once; without it both fetch. (Python's cases run one reader at a time; this is what the claim is for.)
#[tokio::test]
async fn two_readers_of_one_range_fetch_it_once() {
    assert_eq!(two_overlapping_reads(CachePolicy::Coalesce).await, 2);
    assert_eq!(two_overlapping_reads(CachePolicy::Caller).await, 4);
}
