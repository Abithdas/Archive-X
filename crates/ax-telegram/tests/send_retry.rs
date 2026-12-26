//! Replays `send_retry_cases.json`, recorded from Python's `engines/telegram_sender.py` by `tools/parity/gen_send_retry_vectors.py`.

use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

use ax_telegram::send_retry::*;
use serde_json::{json, Value};

const CASES: &str = include_str!("send_retry_cases.json");

fn cases() -> Value {
    serde_json::from_str(CASES).unwrap()
}

#[derive(Debug)]
struct TestFault {
    text: String,
    seconds: i64,
    stop: bool,
}

impl fmt::Display for TestFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl Fault for TestFault {
    fn seconds(&self) -> i64 {
        self.seconds
    }
}

fn fault(spec: &Value) -> TestFault {
    TestFault { text: spec["text"].as_str().unwrap_or("").to_string(), seconds: spec["seconds"].as_i64().unwrap_or(0), stop: spec["stop"].as_bool().unwrap_or(false) }
}

#[derive(Default)]
struct Pauses(Mutex<Vec<f64>>);

impl Pause for Pauses {
    async fn sleep(&self, seconds: f64) {
        self.0.lock().unwrap().push(seconds);
    }
}

#[test]
fn constants_are_pythons() {
    let c = cases();
    let k = &c["constants"];
    assert_eq!(k["inline_max"], FLOODWAIT_INLINE_MAX_SECONDS);
    assert_eq!(k["part_bytes"], UPLOAD_PART_BYTES);
    assert_eq!(k["small_file"], UPLOAD_SMALL_FILE_BYTES);
    assert_eq!(k["stall"], UPLOAD_PART_STALL_SECONDS);
    assert_eq!(k["max_attempts"], UPLOAD_PART_MAX_ATTEMPTS);
    assert_eq!(k["max_workers"], UPLOAD_MAX_WORKERS);
    assert_eq!(k["resume_ttl"], UPLOAD_RESUME_TTL_SECONDS);
}

#[test]
fn flood_waits_and_missing_parts_are_read_as_python_reads_them() {
    let c = cases();
    for f in c["floods"].as_array().unwrap() {
        // a number past i64 (Python's int has no limit) is i64::MAX here: either way far more than a wait sent inline
        let want = f["flood"].as_i64().unwrap_or(i64::MAX);
        assert_eq!(flood_wait_seconds(&fault(f)), want, "{f}");
    }
    for u in c["uploads"].as_array().unwrap() {
        assert_eq!(json!(is_missing_or_expired_upload(u["type"].as_str().unwrap(), u["text"].as_str().unwrap())), u["missing"], "{u}");
    }
    for (bits, id) in [(0u64, 0i64), (5, 5), (1 << 63, i64::MIN), (u64::MAX, -1), ((1 << 63) - 1, i64::MAX)] {
        assert_eq!(signed_file_id(bits), id);
    }
}

#[tokio::test]
async fn retries_are_pythons() {
    let c = cases();
    for case in c["retries"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let outcomes = case["outcomes"].as_array().unwrap();
        let calls = Mutex::new(0usize);
        let pauses = Pauses::default();
        let mut floods = Vec::new();
        let stop = |e: &TestFault| e.stop;
        let stop_if: Option<&(dyn Fn(&TestFault) -> bool + Sync)> = if case["stop_if"].as_bool().unwrap_or(false) { Some(&stop) } else { None };
        let got = retry(
            || {
                let mut n = calls.lock().unwrap();
                let o = &outcomes[*n];
                *n += 1;
                let out = if o.get("ok").is_some() { Ok(o["ok"].as_i64().unwrap()) } else { Err(fault(&o["error"])) };
                async move { out }
            },
            case["attempts"].as_i64().unwrap(),
            case["base_delay"].as_f64().unwrap_or(1.0),
            case["max_delay"].as_f64().unwrap_or(30.0),
            stop_if,
            &pauses,
            &mut |s| floods.push(s),
        )
        .await;
        let result = match got {
            Ok(v) => json!({"ok": v}),
            Err(e) => json!({"error": e.text}),
        };
        assert_eq!(result, case["result"], "{label}: the answer");
        assert_eq!(json!(*pauses.0.lock().unwrap()), case["sleeps"], "{label}: the pauses");
        assert_eq!(json!(floods), case["floods"], "{label}: the FloodWaits told to the timer");
        assert_eq!(json!(*calls.lock().unwrap()), case["calls"], "{label}: the tries");
    }
}

#[tokio::test(start_paused = true)]
async fn upload_stages_say_what_python_says() {
    let c = cases();
    for case in c["stages"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let finish = Duration::from_secs_f64(case["finish"].as_f64().unwrap());
        let work = async move {
            tokio::time::sleep(finish).await;
            "sent"
        };
        let mut messages: Vec<String> = Vec::new();
        let mut record = |m: &str| messages.push(m.to_string());
        let status: Option<&mut (dyn FnMut(&str) + Send)> = if case["status"] == "no" { None } else { Some(&mut record) };
        let result = await_upload_stage(work, status, "Registering the cover", case["interval"].as_f64().unwrap()).await;
        assert_eq!(result, case["result"].as_str().unwrap(), "{label}");
        // a status that fails in Python is swallowed after it was recorded: the same messages
        assert_eq!(json!(messages), case["messages"], "{label}: the status messages");
    }
}

#[test]
fn the_upload_ledger_is_pythons() {
    let c = cases();
    let bits: Vec<u64> = c["random_bits"].as_array().unwrap().iter().map(|b| b.as_str().unwrap().parse().unwrap()).collect();
    let mut bits = bits.into_iter();
    let dir = tempfile::tempdir().unwrap();
    let mut ledger = UploadLedger::default();
    for step in c["ledger"].as_array().unwrap() {
        let file = dir.path().join(Path::new(step["file"].as_str().unwrap()));
        if step["op"] == "mkdir" {
            fs::create_dir(&file).unwrap();
            continue;
        }
        if step["op"] == "write" {
            fs::write(&file, vec![b'x'; step["bytes"].as_u64().unwrap() as usize]).unwrap();
            let t = UNIX_EPOCH + Duration::from_nanos(step["mtime_ns"].as_u64().unwrap());
            fs::File::options().write(true).open(&file).unwrap().set_modified(t).unwrap();
            continue;
        }
        let got = ledger.entry(&file, step["size"].as_i64().unwrap(), step["big"].as_bool().unwrap(), step["now"].as_f64().unwrap(), || bits.next().unwrap());
        match got {
            Ok((_, entry)) => {
                if step["op"] == "confirm" {
                    entry.confirmed.extend(step["parts"].as_array().unwrap().iter().map(|p| p.as_i64().unwrap()));
                }
                let (id, confirmed) = (entry.file_id, entry.confirmed.iter().copied().collect::<Vec<_>>());
                assert_eq!(json!(id), step["file_id"], "{step}: the file id");
                assert_eq!(json!(confirmed), step["confirmed"], "{step}: the parts");
            }
            Err(e) => assert_eq!(step["error"], "FileNotFoundError", "{step}: {e}"),
        }
        assert_eq!(json!(ledger.len()), step["kept"], "{step}: the entries kept");
    }
}
