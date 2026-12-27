//! Replays `local_send_cases.json`, recorded from Python's `engines/telegram_sender.py` (the public send operations) through the
//! Python fake Telegram by `tools/parity/gen_local_send_vectors.py`, on the Rust fake.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use ax_telegram::cover::{message_file_name, preupload_cover_file, CoverError, CoverReuse, Sending};
use ax_telegram::fake::{progress_shape, FakeTelegram};
use ax_telegram::limits::UploadPolicyCache;
use ax_telegram::local_send::*;
use ax_telegram::part_upload::NoPacing;
use ax_telegram::send_retry::{Pause, UploadLedger};
use ax_telegram::transfer::TransferTimer;
use ax_telegram::{Message, TelegramApi};
use serde_json::{json, Value};

const CASES: &str = include_str!("local_send_cases.json");
const TARGET: i64 = -1001000000005;
const SOURCE: i64 = -1001000000006;

/// The bytes of a test file: `content` in the generator.
fn content(name: &str, size: usize) -> Vec<u8> {
    let seed: usize = name.bytes().map(usize::from).sum();
    (0..size).map(|i| ((seed + i * 13 + (i >> 10)) & 0xFF) as u8).collect()
}

/// The contact sheet: `thumb_bytes` in the generator.
fn thumb() -> Vec<u8> {
    (0..40 * 1024).map(|i| ((i * 5 + 3) & 0xFF) as u8).collect()
}

#[derive(Default)]
struct Pauses(Mutex<Vec<f64>>);

impl Pause for Pauses {
    async fn sleep(&self, seconds: f64) {
        self.0.lock().unwrap().push(seconds);
    }
}

fn shown(m: &Message) -> Value {
    let d = m.document.as_ref();
    json!({
        "id": m.id,
        "text": m.text,
        "name": message_file_name(m),
        "size": d.map(|d| d.size),
        "mime": d.map(|d| d.mime.clone()),
        "video": d.and_then(|d| d.video.as_ref()).map(|v| json!([v.w, v.h, v.duration])),
        "cover": d.and_then(|d| d.cover),
        "document": d.map(|d| d.id),
    })
}

/// Whether the error's text is this module's own (compared whole) or Telegram's, which the two fakes word differently (compared by
/// class). Inside a text of its own, a Telegram error's text is compared up to its class.
fn own_text(e: &SendError) -> bool {
    match e {
        SendError::Telegram(_) | SendError::Fault(_) => false,
        SendError::Resolve(r) => matches!(r, ax_telegram::cover::ResolveError::Ambiguous(_)),
        SendError::Cover(c) => matches!(c, CoverError::LocalVideoCover { .. }),
        _ => true,
    }
}

const OURS: [&str; 4] = ["RuntimeError", "ValueError", "FileNotFoundError", "LocalVideoCoverError"];

fn comparable(text: &str, own: bool, folder: &Path) -> String {
    if !own {
        return String::new();
    }
    // Python's repr of a path doubles each backslash (Windows)
    let plain = folder.to_string_lossy().to_string();
    let text = text.replace(&plain.replace('\\', "\\\\"), "<folder>").replace(&plain, "<folder>").replace("\\\\", "/").replace('\\', "/");
    let mut from = 0;
    while let Some(i) = text[from..].find(": ").map(|i| from + i) {
        let rest = &text[i + 2..];
        if let Some(j) = rest.find(": ") {
            let inner = &rest[..j];
            if inner.ends_with("Error") && !inner.contains(' ') && !OURS.contains(&inner) {
                return format!("{}{inner}:", &text[..i + 2]);
            }
        }
        from = i + 2;
    }
    text
}

struct Run {
    result: Value,
    calls: BTreeMap<String, u64>,
}

fn calls_since(api: &FakeTelegram, before: &BTreeMap<String, u64>) -> BTreeMap<String, u64> {
    api.calls().into_iter().map(|(k, v)| (k.clone(), v - before.get(&k).copied().unwrap_or(0))).filter(|(_, v)| *v > 0).collect()
}

#[test]
fn each_send_as_python_makes_it() {
    let c: Value = serde_json::from_str(CASES).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let (thumb_size, clip_size) = (c["thumb_size"].as_u64().unwrap() as usize, c["clip_size"].as_u64().unwrap() as usize);
    for step in ["thumb", "video", "existing", "verify"] {
        for case in c[step].as_array().unwrap() {
            let label = format!("{step}: {}", case["label"].as_str().unwrap());
            let mut world = c["world"].clone();
            world["faults"] = case.get("faults").cloned().unwrap_or(json!([]));
            if step == "verify" {
                let cover = if case["cover"].as_bool().unwrap() { json!(800999) } else { Value::Null };
                let doc = world["channels"][0]["messages"][2]["document"].clone();
                world["channels"][0]["messages"].as_array_mut().unwrap().push(json!({"id": 20, "text": "", "document": doc, "cover": cover}));
            }
            let api = FakeTelegram::new(&world);
            let dir = tempfile::tempdir().unwrap();
            let folder = dir.path();
            let pauses = Pauses::default();
            let timer = Mutex::new(TransferTimer::new());
            let statuses = Mutex::new(Vec::<(String, i64)>::new());
            let say = |m: &str, s: i64| statuses.lock().unwrap().push((m.to_string(), s));
            let progress = Mutex::new(Vec::<(i64, i64)>::new());
            let on_progress = |sent: i64, total: i64| progress.lock().unwrap().push((sent, total));
            let listed: Vec<u64> = case["bits"].as_array().map(|b| b.iter().map(|v| v.as_u64().unwrap()).collect()).unwrap_or_default();
            let bits = AtomicU64::new(0);
            let random_bits = || {
                let i = bits.fetch_add(1, Ordering::SeqCst);
                listed.get(i as usize).copied().unwrap_or(1001 + i)
            };
            let ledger = Mutex::new(UploadLedger::default());
            let policy = tokio::sync::Mutex::new(UploadPolicyCache::new());
            let reuse = CoverReuse::default();
            let status: Option<&ax_telegram::part_upload::StatusFn> = if step == "video" { Some(&say) } else { None };
            let up = Uploader {
                sending: Sending { pause: &pauses, timer: &timer, status, interval: 15.0 },
                pacing: &NoPacing,
                ledger: &ledger,
                now: 100.0,
                random_bits: &random_bits,
                policy: &policy,
                profile: None,
                reuse: &reuse,
            };
            let peer = case["peer"].as_i64().unwrap_or(TARGET);
            let run = rt.block_on(async {
                let mut before = BTreeMap::new();
                let got = match step {
                    "thumb" => {
                        let name = case["file"].as_str().unwrap_or("sheet.jpg");
                        if name != "absent.jpg" {
                            std::fs::write(folder.join(name), content(name, thumb_size)).unwrap();
                        }
                        let random = case.get("random_id").map(|v| v.as_i64().unwrap()).unwrap_or(777);
                        let file_name = case.get("file_name").map(|v| v.as_str().unwrap()).unwrap_or("sheet.jpg");
                        send_local_thumbnail_document(&api, &up, peer, &folder.join(name), file_name, random, case["baseline"].as_i64(), Some(&on_progress)).await
                    }
                    "video" => {
                        let name = case["file"].as_str().unwrap_or("clip.mp4");
                        if name != "absent.mp4" {
                            std::fs::write(folder.join(name), content(name, clip_size)).unwrap();
                        }
                        let given = case.get("meta").unwrap_or(&c["meta"]);
                        let meta = VideoMeta {
                            width: given["width"].as_i64(),
                            height: given["height"].as_i64(),
                            duration: given["duration"].as_f64(),
                            audio_codec: given["audio_codec"].as_str().map(str::to_string),
                        };
                        let probed = case.get("probe").cloned();
                        let probe = move |_: &Path| match &probed {
                            Some(Value::String(e)) => Err(e.clone()),
                            p => {
                                let p = p.clone().unwrap_or(json!({}));
                                Ok(VideoMeta {
                                    width: p["width"].as_i64(),
                                    height: p["height"].as_i64(),
                                    duration: p["duration"].as_f64(),
                                    audio_codec: p["audio_codec"].as_str().map(str::to_string),
                                })
                            }
                        };
                        let sheet = if case["thumb"].as_bool().unwrap_or(true) { thumb() } else { Vec::new() };
                        let path = folder.join(name);
                        let video = LocalVideo {
                            path: &path,
                            thumb: &sheet,
                            caption: case["caption"].as_str().unwrap_or(c["caption"].as_str().unwrap()),
                            supports_streaming: case["streaming"].as_bool().unwrap_or(true),
                            meta: &meta,
                            file_name_override: case["override"].as_str(),
                            message_random_id: match case.get("random_id") {
                                None => Some(4242),
                                Some(v) => v.as_i64(),
                            },
                            baseline_message_id: match case.get("baseline") {
                                None => Some(3),
                                Some(v) => v.as_i64(),
                            },
                            progress: Some(&on_progress),
                        };
                        send_local_video_with_cover(&api, &up, peer, &video, &probe).await
                    }
                    "existing" => {
                        let source = api.messages(SOURCE, &[case["source"].as_i64().unwrap_or(50)]).await.unwrap()[0].clone().unwrap();
                        let sheet = thumb();
                        let shared = if case["shared"].as_bool().unwrap_or(false) { preupload_cover_file(&api, &reuse, &sheet, "cover.jpg").await } else { None };
                        before = api.calls();
                        send_existing_video_with_cover(&api, &up.sending, &reuse, &random_bits, TARGET, &source, &sheet, "<b>Again</b>", shared.as_ref()).await
                    }
                    _ => {
                        api.channel(TARGET).await.unwrap();
                        verify_video_cover_message(&api, TARGET, case["message"].as_i64().unwrap()).await
                    }
                };
                let result = match got {
                    Ok(m) => json!({"ok": shown(&m)}),
                    Err(e) => {
                        let id = match &e {
                            SendError::Cover(CoverError::LocalVideoCover { message_id, .. }) => json!(message_id),
                            _ => Value::Null,
                        };
                        json!({"error": e.class(), "text": comparable(&e.to_string(), own_text(&e), folder), "message_id": id, "own": own_text(&e)})
                    }
                };
                Run { result, calls: calls_since(&api, &before) }
            });
            let mut result = run.result;
            let mut want = case["result"].clone();
            if let Some(own) = result.as_object_mut().and_then(|o| o.remove("own")) {
                let text = want["text"].as_str().unwrap_or("").to_string();
                want["text"] = json!(comparable(&text, own.as_bool().unwrap(), Path::new("<folder>")));
            }
            assert_eq!(result, want, "{label}");
            assert_eq!(serde_json::to_value(&run.calls).unwrap(), case["calls"], "{label}: calls");
            assert_eq!(json!(api.sent()), case["sent"], "{label}: what was sent");
            let got_statuses: Vec<Value> = statuses.lock().unwrap().iter().map(|(m, s)| json!([m, s])).collect();
            assert_eq!(json!(got_statuses), case["statuses"], "{label}: statuses");
            assert_eq!(progress_shape(&progress.lock().unwrap()), case["progress"], "{label}: progress");
            assert_eq!(json!(*pauses.0.lock().unwrap()), case["sleeps"], "{label}: sleeps");
            let told = case["told"].as_array().unwrap();
            let floods: Vec<f64> = told.iter().filter(|t| t[0] == "flood").map(|t| t[1].as_f64().unwrap()).collect();
            let refused = told.iter().filter(|t| t[0] == "reuse" && t[1] == false).count() as u64;
            let summary = timer.lock().unwrap().summary();
            assert_eq!((summary.flood_waits, summary.flood_wait_seconds), (floods.len() as u64, floods.iter().sum::<f64>()), "{label}: FloodWaits");
            assert_eq!(summary.sheet_upload_refused, refused, "{label}: refused reuse");
            let left: Vec<i64> = api.held(TARGET).iter().map(|h| h.0).collect();
            assert_eq!(json!(left), case["left"], "{label}: messages left");
            assert_eq!(ledger.lock().unwrap().len() as u64, case["kept"].as_u64().unwrap(), "{label}: ledger");
            assert_eq!(reuse.enabled(), case["reuse"].as_bool().unwrap(), "{label}: reuse");
        }
    }
}

#[test]
fn a_name_is_the_last_part_of_its_path() {
    assert_eq!(path_name("dir/other.jpg"), "other.jpg");
    assert_eq!(path_name("a/b/"), "b");
    assert_eq!(path_name("a/.."), "..");
    assert_eq!(path_name("."), "");
    assert_eq!(path_name(""), "");
}
