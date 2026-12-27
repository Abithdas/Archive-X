//! Replays `cover_cases.json`, recorded from Python's `engines/telegram_sender.py` (cover photos and the search for an upload's
//! message) through the Python fake Telegram by `tools/parity/gen_cover_vectors.py`, on the Rust fake.

use std::collections::BTreeMap;
use std::sync::Mutex;

use ax_telegram::cover::*;
use ax_telegram::fake::FakeTelegram;
use ax_telegram::send_retry::Pause;
use ax_telegram::transfer::TransferTimer;
use ax_telegram::TelegramApi;
use serde_json::{json, Value};

const CASES: &str = include_str!("cover_cases.json");

fn cases() -> Value {
    serde_json::from_str(CASES).unwrap()
}

const PEER: i64 = -1001000000001;

/// The sheet's bytes: the same as `thumb` in the generator.
fn thumb(size: usize) -> Vec<u8> {
    (0..size).map(|i| ((i * 7 + (i >> 8)) & 0xFF) as u8).collect()
}

fn expected(e: &Value) -> Expected<'_> {
    Expected {
        file_name: e["file_name"].as_str().unwrap(),
        baseline_message_id: e["baseline"].as_i64().unwrap(),
        caption_text: e["caption"].as_str().unwrap_or(""),
        image: e["image"].as_bool().unwrap_or(false),
        expected_size: e["size"].as_i64(),
    }
}

#[derive(Default)]
struct Pauses(Mutex<Vec<f64>>);

impl Pause for Pauses {
    async fn sleep(&self, seconds: f64) {
        self.0.lock().unwrap().push(seconds);
    }
}

/// An error's text as the recording keeps it. Where it ends with Telegram's own text (a refusal, a lost connection), the two fakes word
/// that text differently, so up to the class of Telegram's error they must agree; the texts of this module are compared whole.
fn comparable(class: &str, text: &str) -> String {
    if let Some(i) = text.find(": ") {
        let (head, rest) = text.split_at(i + 2);
        if let Some(j) = rest.find(": ") {
            let inner = &rest[..j];
            if inner.ends_with("Error") && inner != "RuntimeError" {
                return format!("{head}{inner}:");
            }
        }
    }
    match class {
        "LocalVideoCoverError" | "RuntimeError" => text.to_string(),
        _ => String::new(),
    }
}

#[test]
fn what_is_read_off_each_message_and_what_it_matches() {
    let c = cases();
    let api = FakeTelegram::new(&c["world"]);
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    let ids: Vec<i64> = c["messages"].as_array().unwrap().iter().map(|m| m["id"].as_i64().unwrap()).collect();
    let found = rt.block_on(api.messages(PEER, &ids)).unwrap();
    let wants: Vec<Expected> = c["expectations"].as_array().unwrap().iter().map(expected).collect();
    for (m, want) in found.iter().zip(c["messages"].as_array().unwrap()) {
        let m = m.as_ref().unwrap();
        let id = m.id;
        assert_eq!(message_file_name(m), want["file_name"].as_str().unwrap(), "{id}");
        assert_eq!(message_has_custom_cover(m), want["cover"].as_bool().unwrap(), "{id}");
        for (i, (e, hit)) in wants.iter().zip(want["matches"].as_array().unwrap()).enumerate() {
            assert_eq!(matches_local_upload_message(m, e), hit.as_bool().unwrap(), "message {id}, expectation {i}: {e:?}");
        }
    }
}

#[test]
fn the_upload_s_message_is_found_once_or_not_at_all() {
    let c = cases();
    let api = FakeTelegram::new(&c["world"]);
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    for r in c["resolve"].as_array().unwrap() {
        let got = rt.block_on(resolve_local_upload_message(&api, PEER, &expected(r)));
        match (&r["error"], got) {
            (Value::Null, Ok(m)) => assert_eq!(m.map(|m| m.id), r["found"].as_i64(), "{r}"),
            (Value::String(class), Err(ResolveError::Ambiguous(text))) => {
                assert_eq!(class, "RuntimeError");
                assert_eq!(text, r["text"].as_str().unwrap(), "{r}");
            }
            (_, got) => panic!("{r}: {got:?}"),
        }
    }
    assert_eq!(rt.block_on(latest_message_id(&api, PEER)).unwrap(), c["latest"]["uploads"].as_i64().unwrap());
    assert_eq!(rt.block_on(latest_message_id(&api, -1001000000002)).unwrap(), c["latest"]["empty"].as_i64().unwrap());
}

#[test]
fn which_errors_are_a_refused_upload() {
    for r in cases()["refusals"].as_array().unwrap() {
        let (class, text) = (r["class"].as_str().unwrap(), r["text"].as_str().unwrap());
        assert_eq!(upload_was_refused(class, text), r["refused"].as_bool().unwrap(), "{class}: {text}");
    }
}

#[test]
fn each_cover_step_as_python_takes_it() {
    let c = cases();
    let sheet = thumb(c["thumb_size"].as_u64().unwrap() as usize);
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    for case in c["covers"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let mut world = c["world"].clone();
        world["faults"] = case["faults"].clone();
        let api = FakeTelegram::new(&world);
        let pauses = Pauses::default();
        let timer = Mutex::new(TransferTimer::new());
        let statuses = Mutex::new(Vec::<String>::new());
        let say = |m: &str, _seconds: i64| statuses.lock().unwrap().push(m.to_string());
        let ctx = Sending { pause: &pauses, timer: &timer, status: Some(&say), interval: 15.0 };
        let reuse = CoverReuse::default();
        let peer = case["peer"].as_i64().unwrap_or(PEER);
        let step = case["step"].as_str().unwrap();
        let mut result = serde_json::Map::new();
        if step == "ensure" {
            let message = case["message"].as_i64().unwrap();
            match rt.block_on(ensure_local_video_cover(&api, peer, message, &sheet, &reuse, &ctx)) {
                Ok(m) => {
                    let cover = m.document.as_ref().and_then(|d| d.cover);
                    result.insert("ok".into(), json!({"id": m.id, "cover": cover}));
                }
                Err(e) => {
                    let id = match &e {
                        CoverError::LocalVideoCover { message_id, .. } => json!(message_id),
                        CoverError::Other(_) => Value::Null,
                    };
                    result.insert("error".into(), json!(e.class()));
                    result.insert("text".into(), json!(comparable(e.class(), &e.to_string())));
                    result.insert("message_id".into(), id);
                }
            }
        } else {
            if step == "preupload_off" {
                reuse.disable();
            }
            let bytes: &[u8] = if step == "preupload_empty" { &[] } else { &sheet };
            let uploaded = rt.block_on(preupload_cover_file(&api, &reuse, bytes, "cover.jpg"));
            let shown = uploaded.as_ref().map(|u| json!({"id": u.id, "parts": u.parts, "name": u.name, "md5": u.md5}));
            result.insert("preuploaded".into(), shown.unwrap_or(Value::Null));
            if step == "upload_shared" {
                match rt.block_on(upload_cover_photo(&api, peer, &sheet, uploaded.as_ref(), &reuse, &ctx)) {
                    Ok(photo) => {
                        result.insert("ok".into(), json!({"photo": photo}));
                    }
                    Err(e) => {
                        result.insert("error".into(), json!(e.class()));
                        result.insert("text".into(), json!(comparable(e.class(), &e.to_string())));
                    }
                }
            }
        }
        let mut want = case["result"].clone();
        if let (Some(class), Some(text)) = (want["error"].as_str().map(str::to_string), want["text"].as_str().map(str::to_string)) {
            want["text"] = json!(comparable(&class, &text));
        }
        assert_eq!(Value::Object(result), want, "{label}");
        let mut calls: BTreeMap<String, u64> = api.calls();
        if step != "ensure" {
            calls.remove("get_entity");
        }
        assert_eq!(serde_json::to_value(calls).unwrap(), case["calls"], "{label}: calls");
        assert_eq!(json!(*statuses.lock().unwrap()), case["statuses"], "{label}: statuses");
        assert_eq!(json!(*pauses.0.lock().unwrap()), case["sleeps"], "{label}: sleeps");
        let told = case["told"].as_array().unwrap();
        let floods: Vec<f64> = told.iter().filter(|t| t[0] == "flood").map(|t| t[1].as_f64().unwrap()).collect();
        let refused = told.iter().filter(|t| t[0] == "reuse" && t[1] == false).count() as u64;
        let summary = timer.lock().unwrap().summary();
        assert_eq!(summary.flood_waits, floods.len() as u64, "{label}: FloodWaits told");
        assert_eq!(summary.flood_wait_seconds, floods.iter().sum::<f64>(), "{label}: FloodWait seconds told");
        assert_eq!(summary.sheet_upload_refused, refused, "{label}: refused reuse told");
        assert_eq!(reuse.enabled(), case["reuse"].as_bool().unwrap(), "{label}: reuse still on");
    }
}

#[test]
fn reuse_is_one_switch() {
    let reuse = CoverReuse::default();
    assert!(reuse.enabled());
    reuse.disable();
    assert!(!reuse.enabled());
    reuse.reset();
    assert!(reuse.enabled());
}
