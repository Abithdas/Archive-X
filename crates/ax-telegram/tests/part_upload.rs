//! Replays `part_upload_cases.json`, recorded from Python's `engines/telegram_sender.py` (`_archive_x_upload_file`) through the Python fake
//! Telegram by `tools/parity/gen_part_upload_vectors.py`, on the Rust fake.

use std::collections::BTreeMap;
use std::fs;
use std::sync::Mutex;

use ax_telegram::fake::FakeTelegram;
use ax_telegram::part_upload::*;
use ax_telegram::send_retry::{Pause, UploadLedger};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const CASES: &str = include_str!("part_upload_cases.json");

/// The bytes of a test file: the same as `content` in the generator.
fn content(name: &str, size: usize) -> Vec<u8> {
    let seed: usize = name.bytes().map(usize::from).sum();
    (0..size).map(|i| ((seed + i * 31 + (i >> 9)) & 0xFF) as u8).collect()
}

#[derive(Default)]
struct Pauses(Mutex<Vec<f64>>);

impl Pause for Pauses {
    async fn sleep(&self, seconds: f64) {
        self.0.lock().unwrap().push(seconds);
        tokio::task::yield_now().await;
    }
}

/// An error as the recording keeps it. A part's failure ends with Telegram's own text, which the two fakes word differently (Telethon's
/// `FloodWaitError` says "A wait of 2 seconds is required (caused by …)"): up to the error's class they must agree.
fn comparable(v: &Value) -> Value {
    let text = v["text"].as_str().unwrap_or("").replace('\\', "/");
    let text = match text.strip_prefix("Telegram upload failed for ") {
        Some(rest) => {
            let mut parts = rest.splitn(3, ": ");
            format!("Telegram upload failed for {}: {}", parts.next().unwrap(), parts.next().unwrap_or(""))
        }
        None => text,
    };
    json!({"error": v["error"], "text": text})
}

#[tokio::test]
async fn uploads_are_pythons() {
    let c: Value = serde_json::from_str(CASES).unwrap();
    let bits: Vec<u64> = c["random_bits"].as_array().unwrap().iter().map(|b| b.as_str().unwrap().parse().unwrap()).collect();
    for case in c["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        for (name, size) in case["files"].as_object().unwrap() {
            fs::write(dir.path().join(name), content(name, size.as_u64().unwrap() as usize)).unwrap();
        }
        let folder = dir.path().to_string_lossy().into_owned();
        let fake = FakeTelegram::new(&json!({"channels": [], "faults": case["faults"]}));
        let ledger = Mutex::new(UploadLedger::default());
        let mut bits = bits.clone().into_iter();
        for up in case["uploads"].as_array().unwrap() {
            let step = format!("{label}, at {}", up["now"]);
            let before = fake.part_calls();
            let pauses = Pauses::default();
            let statuses: Mutex<Vec<Value>> = Mutex::new(Vec::new());
            let progress: Mutex<Vec<[i64; 2]>> = Mutex::new(Vec::new());
            let on_status = |m: &str, s: i64| statuses.lock().unwrap().push(json!([m, s]));
            let on_progress = |d: i64, t: i64| progress.lock().unwrap().push([d, t]);
            let report = Report { progress: Some(&on_progress), status: Some(&on_status) };
            let path = dir.path().join(up["file"].as_str().unwrap());
            let got = upload_file(&fake, &NoPacing, &ledger, up["now"].as_f64().unwrap(), || bits.next().unwrap(), &pauses, &path, up["name"].as_str(), &report).await;
            let result = match &got {
                Ok(f) => json!({"ok": {"id": f.id, "parts": f.parts, "name": f.name, "md5": f.md5}}),
                Err(e) => comparable(&json!({"error": e.py_class(), "text": e.to_string().replace(&folder, "<folder>")})),
            };
            let want = if up["result"].get("ok").is_some() { up["result"].clone() } else { comparable(&up["result"]) };
            assert_eq!(result, want, "{step}: the answer");

            let mut calls: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
            for ((method, part), n) in fake.part_calls() {
                let d = n - before.get(&(method.clone(), part)).copied().unwrap_or(0);
                if d > 0 {
                    calls.entry(method).or_default().insert(part.to_string(), d);
                }
            }
            assert_eq!(json!(calls), up["calls"], "{step}: the calls of each part");
            let held = match &got {
                Ok(f) => {
                    let u = fake.uploaded(f.id).expect("Telegram holds the upload");
                    let parts: BTreeMap<String, String> = u.parts.iter().map(|(i, b)| (i.to_string(), Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect())).collect();
                    json!({"big": u.big, "total_parts": u.total_parts, "parts": parts})
                }
                Err(_) => json!({}),
            };
            assert_eq!(held, up["held"], "{step}: the parts Telegram holds");
            let mut statuses = statuses.into_inner().unwrap();
            statuses.sort_by_key(|v| v.to_string());
            let mut want_statuses = up["statuses"].as_array().unwrap().clone();
            want_statuses.sort_by_key(|v| v.to_string());
            assert_eq!(statuses, want_statuses, "{step}: the status messages");
            let mut sleeps = pauses.0.into_inner().unwrap();
            sleeps.sort_by(f64::total_cmp);
            assert_eq!(json!(sleeps), up["sleeps"], "{step}: the pauses");
            let progress = progress.into_inner().unwrap();
            let sent: u64 = calls.values().flat_map(|m| m.values()).sum();
            let sequence = if sent == 1 { json!(progress) } else { Value::Null };
            assert_eq!(json!({"reports": progress.len(), "last": progress.last(), "sequence": sequence}), up["progress"], "{step}: the progress");
            assert_eq!(json!(ledger.lock().unwrap().len()), up["kept"], "{step}: the ledger");
        }
    }
}

#[test]
fn a_part_is_read_whole_or_refused() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("f");
    fs::write(&p, content("f", 1300)).unwrap();
    let mut f = fs::File::open(&p).unwrap();
    assert_eq!(read_part(&mut f, 1, 1000, 1300).unwrap(), content("f", 1300)[1000..].to_vec());
    assert_eq!(read_part(&mut f, 2, 1000, 1300).unwrap(), Vec::<u8>::new());
    let e = read_part(&mut f, 1, 1000, 2000).unwrap_err();
    assert_eq!(e.to_string(), "Could not read upload part 1: expected 1000 bytes, read 300");
    assert_eq!(md5_file(&p).unwrap().len(), 32);
}
