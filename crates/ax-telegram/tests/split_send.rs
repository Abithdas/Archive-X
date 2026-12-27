//! Replays `split_send_cases.json`, recorded from Python's `send_split_local_video` through the Python fake Telegram by
//! `tools/parity/gen_split_send_vectors.py`, on the Rust fake, with the same stand-ins for FFmpeg and FFprobe.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use ax_telegram::cover::{CoverReuse, Sending};
use ax_telegram::fake::{progress_shape, FakeTelegram};
use ax_telegram::limits::{UploadPolicy, UploadPolicyCache};
use ax_telegram::local_send::{SendError, Uploader, VideoMeta};
use ax_telegram::part_upload::NoPacing;
use ax_telegram::send_retry::{Pause, UploadLedger};
use ax_telegram::split::{SplitError, SplitVolume, SplitVolumeSet};
use ax_telegram::split_send::*;
use ax_telegram::transfer::TransferTimer;
use serde_json::{json, Value};

const CASES: &str = include_str!("split_send_cases.json");
const TARGET: i64 = -1001000000007;

/// The bytes of the source: `content` in the generator.
fn content(name: &str, size: usize) -> Vec<u8> {
    let seed: usize = name.bytes().map(usize::from).sum();
    (0..size).map(|i| ((seed + i * 11 + (i >> 9)) & 0xFF) as u8).collect()
}

#[derive(Default)]
struct Pauses(Mutex<Vec<f64>>);

impl Pause for Pauses {
    async fn sleep(&self, seconds: f64) {
        self.0.lock().unwrap().push(seconds);
    }
}

/// The generator's `split` and `probe`.
struct Tools<'a> {
    case: &'a Value,
    probe: &'a Value,
}

impl SplitTools for Tools<'_> {
    async fn split(&self, source: &Path, staging: &Path, max_part_bytes: i64, logical_filename: &str) -> Result<SplitVolumeSet, SplitError> {
        if let Some(e) = self.case["split"].as_str() {
            return Err(SplitError::Invalid(e.to_string()));
        }
        let data = std::fs::read(source).unwrap();
        let mut volumes = Vec::new();
        for (n, chunk) in data.chunks(max_part_bytes as usize).enumerate() {
            let index = n as i64 + 1;
            let path = staging.join(ax_core::split_names::playable_part_name(logical_filename, index));
            std::fs::write(&path, chunk).unwrap();
            let size = chunk.len() as i64 + i64::from(self.case["misreport_part"].as_i64() == Some(index));
            volumes.push(SplitVolume { index, path, size });
        }
        let total_size = data.len() as i64 + i64::from(self.case["misreport_total"].as_bool() == Some(true));
        Ok(SplitVolumeSet { logical_filename: logical_filename.to_string(), volumes, total_size })
    }

    async fn probe(&self, _part: &Path) -> Result<VideoMeta, String> {
        let p = match self.case.get("probe") {
            Some(Value::Null) => return Err("ffprobe failed".into()),
            Some(p) => p,
            None => self.probe,
        };
        Ok(VideoMeta { width: p["width"].as_i64(), height: p["height"].as_i64(), duration: p["duration"].as_f64(), audio_codec: p["audio_codec"].as_str().map(str::to_string) })
    }
}

/// This module's own error texts are compared whole; Telegram's, which the two fakes word differently, by class.
fn own_text(e: &SendError) -> bool {
    !matches!(e, SendError::Telegram(_) | SendError::Fault(_))
}

fn part_json(p: &UploadedSplitPart) -> Value {
    json!({
        "part_index": p.part_index,
        "message_id": p.message_id,
        "logical_filename": p.logical_filename,
        "telegram_filename": p.telegram_filename,
        "size_bytes": p.size_bytes,
    })
}

#[test]
fn each_split_upload_as_python_makes_it() {
    let c: Value = serde_json::from_str(CASES).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let (safe, size) = (c["safe"].as_i64().unwrap(), c["size"].as_u64().unwrap() as usize);
    for case in c["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let mut world = c["world"].clone();
        world["faults"] = case.get("faults").cloned().unwrap_or(json!([]));
        let api = FakeTelegram::new(&world);
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let pauses = Pauses::default();
        let timer = Mutex::new(TransferTimer::new());
        let statuses = Mutex::new(Vec::<Value>::new());
        let say = |m: &str, s: i64| statuses.lock().unwrap().push(json!([m, s]));
        let progress = Mutex::new(Vec::<(i64, i64)>::new());
        let on_progress = |sent: i64, total: i64| progress.lock().unwrap().push((sent, total));
        let listed: Vec<u64> = case["bits"].as_array().map(|b| b.iter().map(|v| v.as_u64().unwrap()).collect()).unwrap_or_default();
        let bits = AtomicU64::new(0);
        let random_bits = || {
            let i = bits.fetch_add(1, Ordering::SeqCst);
            if listed.is_empty() {
                1001 + i
            } else {
                listed.get(i as usize).copied().unwrap_or(20000 + i - listed.len() as u64)
            }
        };
        let ledger = Mutex::new(UploadLedger::default());
        let limit = case["safe"].as_i64().unwrap_or(safe);
        let policy = tokio::sync::Mutex::new(UploadPolicyCache::seeded(UploadPolicy { premium: false, telegram_limit_bytes: limit + 100, safe_limit_bytes: limit }, 100.0));
        let reuse = CoverReuse::default();
        let up = Uploader {
            sending: Sending { pause: &pauses, timer: &timer, status: Some(&say), interval: 15.0 },
            pacing: &NoPacing,
            ledger: &ledger,
            now: 100.0,
            random_bits: &random_bits,
            policy: &policy,
            profile: None,
            reuse: &reuse,
        };
        let told_parts = Mutex::new(Vec::<Value>::new());
        let fails_on = case["callback_fails"].as_i64();
        let callback = |p: &UploadedSplitPart| {
            told_parts.lock().unwrap().push(part_json(p));
            if fails_on == Some(p.part_index) {
                return Err("the delivery could not be saved".to_string());
            }
            Ok(())
        };
        let tools = Tools { case, probe: &c["probe"] };
        let name = case.get("file").map(|v| v.as_str()).unwrap_or(Some("movie.mp4"));
        let source = folder.join(name.unwrap_or("absent.mp4"));
        if let Some(name) = name {
            std::fs::write(&source, content(name, case["size"].as_u64().map_or(size, |s| s as usize))).unwrap();
        }
        let file_name = match case.get("file_name") {
            Some(v) => v.as_str(),
            None => name,
        };
        let new_group = case.get("group").is_some_and(Value::is_null);
        let how = SplitUpload {
            caption: case["caption"].as_str().unwrap_or("Movie"),
            file_name,
            max_part_bytes: Some(case["max_part"].as_i64().unwrap_or(safe)),
            group_id: if new_group { None } else { Some("group-1") },
            part_callback: Some(&callback),
            progress: Some(&on_progress),
        };
        let peer = case["peer"].as_i64().unwrap_or(TARGET);
        let got = rt.block_on(send_split_local_video(&api, &up, &tools, peer, &source, &how));
        let result = match got {
            Ok(r) => {
                let group = if new_group {
                    json!({"length": r.group_id.len(), "hex": r.group_id.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())})
                } else {
                    json!(r.group_id)
                };
                assert_eq!(r.message_ids(), r.parts.iter().map(|p| p.message_id).collect::<Vec<_>>(), "{label}");
                json!({"ok": {
                    "parts": r.parts.iter().map(part_json).collect::<Vec<_>>(),
                    "primary": r.primary_message.id,
                    "group_id": group,
                    "logical_filename": r.logical_filename,
                    "total_size": r.total_size,
                    "mime_type": r.mime_type,
                }})
            }
            Err(e) => {
                let text = if own_text(&e) {
                    {
                        let plain = folder.to_string_lossy().to_string();
                        e.to_string().replace(&plain.replace('\\', "\\\\"), "<folder>").replace(&plain, "<folder>").replace("\\\\", "/").replace('\\', "/")
                    }
                } else {
                    String::new()
                };
                json!({"error": e.class(), "text": text})
            }
        };
        let mut want = case["result"].clone();
        if result.get("error").is_some() && result["text"] == "" {
            want["text"] = json!("");
        }
        assert_eq!(result, want, "{label}");
        assert_eq!(serde_json::to_value(api.calls()).unwrap(), case["calls"], "{label}: calls");
        assert_eq!(json!(api.sent()), case["sent"], "{label}: what was sent");
        assert_eq!(json!(*statuses.lock().unwrap()), case["statuses"], "{label}: statuses");
        assert_eq!(progress_shape(&progress.lock().unwrap()), case["progress"], "{label}: progress");
        assert_eq!(json!(*pauses.0.lock().unwrap()), case["sleeps"], "{label}: sleeps");
        let floods: Vec<f64> = case["told"].as_array().unwrap().iter().filter(|t| t[0] == "flood").map(|t| t[1].as_f64().unwrap()).collect();
        let summary = timer.lock().unwrap().summary();
        assert_eq!((summary.flood_waits, summary.flood_wait_seconds), (floods.len() as u64, floods.iter().sum::<f64>()), "{label}: FloodWaits");
        assert_eq!(json!(*told_parts.lock().unwrap()), case["told_parts"], "{label}: parts told");
        let left: Vec<i64> = api.held(TARGET).iter().map(|h| h.0).collect();
        assert_eq!(json!(left), case["left"], "{label}: messages left");
        assert_eq!(ledger.lock().unwrap().len() as u64, case["kept"].as_u64().unwrap(), "{label}: ledger");
    }
}
