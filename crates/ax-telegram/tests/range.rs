//! `ax_telegram::range::fetch_aligned_range` reads as Python's `fetch_aligned_range` does: every case of `range_cases.json`, recorded
//! from Python on the Python fake Telegram by `tools/parity/gen_range_vectors.py`, is run here on the Rust fake over the same world.
//! Compared: the answer (its length and SHA-256, or the error), every `get_file` request, the count of each call, and what was done
//! around them in order (the status shown, the sleeps, what the governor was told).

use std::sync::Mutex;

use ax_telegram::fake::FakeTelegram;
use ax_telegram::range::{fetch_aligned_range, plan, RangeError, RangeOptions, RangePacing};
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
        let options = RangeOptions { message_scoped_floodwait: case["scoped"].as_bool().unwrap() };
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
    }
}

#[tokio::test]
async fn the_plan_is_the_requests_python_makes() {
    // the reads Python made on a clean run are exactly the plan of the aligned span
    let cases: Value = serde_json::from_str(include_str!("range_cases.json")).unwrap();
    for case in cases["cases"].as_array().unwrap() {
        if case["world"].get("faults").is_some() || case["world"].get("reference_lifetime").is_some() || case["answer"].get("error").is_some() {
            continue;
        }
        let size = case["world"]["channels"][0]["messages"][0]["document"]["size"].as_i64().unwrap();
        let start = case["offset"].as_i64().unwrap();
        let end = (start + case["amount"].as_i64().unwrap()).min(size);
        let planned: Vec<Value> = if end > start { plan(start, end, size) } else { vec![] }.into_iter().map(|(o, l)| json!([7001, o, l])).collect();
        assert_eq!(Value::Array(planned), case["reads"], "{}", case["name"]);
    }
}
