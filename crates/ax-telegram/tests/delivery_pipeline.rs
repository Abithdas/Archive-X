//! Replays `delivery_cases.json`, recorded from Python's delivery facade (`engines/delivery_pipeline.py`, with `media_utils`'s
//! `verify_destination_pair` and `upload_thumbnail_document`) through the Python fake Telegram by `tools/parity/gen_delivery_vectors.py`,
//! on the Rust fake, with the same stand-ins for FFmpeg.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use ax_telegram::cover::{CoverReuse, Sending};
use ax_telegram::delivery_pipeline::*;
use ax_telegram::fake::{progress_shape, FakeTelegram};
use ax_telegram::limits::{UploadPolicy, UploadPolicyCache};
use ax_telegram::local_send::{SendError, Uploader, VideoMeta};
use ax_telegram::part_upload::NoPacing;
use ax_telegram::send_retry::{Pause, UploadLedger};
use ax_telegram::split::{SplitError, SplitVolume, SplitVolumeSet};
use ax_telegram::split_send::{SplitTools, UploadedSplitPart};
use ax_telegram::transfer::TransferTimer;
use ax_telegram::{Message, TelegramApi};
use serde_json::{json, Value};

const CASES: &str = include_str!("delivery_cases.json");
const DST: i64 = -1001000000010;

fn content(name: &str, size: usize) -> Vec<u8> {
    let seed: usize = name.bytes().map(usize::from).sum();
    (0..size).map(|i| ((seed + i * 7 + (i >> 8)) & 0xFF) as u8).collect()
}

#[derive(Default)]
struct Pauses(Mutex<Vec<f64>>);

impl Pause for Pauses {
    async fn sleep(&self, seconds: f64) {
        self.0.lock().unwrap().push(seconds);
    }
}

fn cases() -> Value {
    serde_json::from_str(CASES).unwrap()
}

fn fake(c: &Value, case: &Value) -> FakeTelegram {
    let mut world = c["world"].clone();
    world["faults"] = case.get("faults").cloned().unwrap_or(json!([]));
    FakeTelegram::new(&world)
}

/// A reason holding Telegram's error is compared up to it: the two fakes word their errors differently.
fn comparable(reason: &str) -> String {
    for lead in ["error checking destination video: ", "error checking destination thumbnail: "] {
        if reason.starts_with(lead) {
            return lead.to_string();
        }
    }
    if let Some(rest) = reason.strip_prefix("Could not verify split volumes: ") {
        if !rest.starts_with("ValueError") {
            return format!("Could not verify split volumes: {}", rest.split(": ").next().unwrap());
        }
    }
    reason.to_string()
}

fn shown(m: &Message) -> Value {
    let d = m.document.as_ref();
    json!({"id": m.id, "name": d.map(|d| d.name.clone()), "mime": d.map(|d| d.mime.clone()), "size": d.map(|d| d.size), "cover": d.and_then(|d| d.cover)})
}

fn error(e: &SendError, folder: &Path) -> Value {
    let own = !matches!(e, SendError::Telegram(_) | SendError::Fault(_));
    // the text holds the path as Python's repr writes it: on Windows each backslash doubled
    let plain = folder.to_string_lossy().to_string();
    let text =
        if own { e.to_string().replace(&plain.replace('\\', "\\\\"), "<folder>").replace(&plain, "<folder>").replace("\\\\", "/").replace('\\', "/") } else { String::new() };
    json!({"error": e.class(), "text": text})
}

fn same_result(got: Value, case: &Value, label: &str) {
    let mut want = case["result"].clone();
    if got.get("error").is_some() && got["text"] == "" {
        want["text"] = json!("");
    }
    assert_eq!(got, want, "{label}");
}

fn left(rt: &tokio::runtime::Runtime, api: &FakeTelegram) -> Value {
    let ids: Vec<i64> = api.held(DST).iter().map(|h| h.0).collect();
    let found = rt.block_on(api.messages(DST, &ids)).unwrap();
    json!(ids
        .iter()
        .zip(found)
        .map(|(id, m)| {
            let d = m.and_then(|m| m.document);
            json!([id, d.as_ref().map(|d| d.name.clone()), d.as_ref().map(|d| d.mime.clone()), d.as_ref().map(|d| d.size), d.and_then(|d| d.cover)])
        })
        .collect::<Vec<_>>())
}

#[test]
fn each_pair_checked_as_python_checks_it() {
    let c = cases();
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    for case in c["pairs"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let api = fake(&c, case);
        let peer = case["peer"].as_i64().unwrap_or(DST);
        let (video, thumb, name) = (case["video"].as_i64().unwrap(), case["thumb"].as_i64().unwrap(), case["name"].as_str().unwrap());
        let (ok, why) = if case["kind"] == "delivery" {
            rt.block_on(verify_delivery(&api, peer, video, thumb, name))
        } else {
            let native = case["native"].as_bool().unwrap_or(true);
            let cover = case["cover"].as_bool().unwrap_or(false);
            rt.block_on(verify_destination_pair(&api, peer, video, thumb, name, native, cover))
        };
        let want = &case["result"]["ok"];
        assert_eq!((ok, comparable(&why)), (want[0].as_bool().unwrap(), comparable(want[1].as_str().unwrap())), "{label}");
        assert_eq!(serde_json::to_value(api.calls()).unwrap(), case["calls"], "{label}: calls");
    }
}

#[test]
fn each_split_checked_as_python_checks_it() {
    let c = cases();
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    for case in c["splits"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let api = fake(&c, case);
        let peer = case["peer"].as_i64().unwrap_or(DST);
        let (ok, why) = rt.block_on(verify_split_delivery(&api, peer, &case["data"]));
        let want = &case["result"]["ok"];
        assert_eq!((ok, comparable(&why)), (want[0].as_bool().unwrap(), comparable(want[1].as_str().unwrap())), "{label}");
        assert_eq!(split_verification_is_definite_failure(&why), want[2].as_bool().unwrap(), "{label}: definite");
        assert_eq!(serde_json::to_value(api.calls()).unwrap(), case["calls"], "{label}: calls");
    }
    for r in c["reasons"].as_array().unwrap() {
        assert_eq!(split_verification_is_definite_failure(r[0].as_str().unwrap()), r[1].as_bool().unwrap(), "{r}");
    }
}

/// What a send is given besides the case: the fake's sleeps, timer, statuses and request ids.
struct Rig {
    pauses: Pauses,
    timer: Mutex<TransferTimer>,
    statuses: Mutex<Vec<Value>>,
    bits: AtomicU64,
    ledger: Mutex<UploadLedger>,
    policy: tokio::sync::Mutex<UploadPolicyCache>,
    reuse: CoverReuse,
    progress: Mutex<Vec<(i64, i64)>>,
}

impl Rig {
    fn new(safe: i64) -> Self {
        Rig {
            pauses: Pauses::default(),
            timer: Mutex::new(TransferTimer::new()),
            statuses: Mutex::default(),
            bits: AtomicU64::new(1001),
            ledger: Mutex::default(),
            policy: tokio::sync::Mutex::new(UploadPolicyCache::seeded(UploadPolicy { premium: false, telegram_limit_bytes: safe + 100, safe_limit_bytes: safe }, 100.0)),
            reuse: CoverReuse::default(),
            progress: Mutex::default(),
        }
    }

    fn floods(&self) -> (u64, f64) {
        let s = self.timer.lock().unwrap().summary();
        (s.flood_waits, s.flood_wait_seconds)
    }
}

fn want_floods(case: &Value) -> (u64, f64) {
    let f = case["floods"].as_array().unwrap();
    (f.len() as u64, f.iter().map(|v| v.as_f64().unwrap()).sum())
}

#[test]
fn each_snapshot_published_as_python_publishes_it() {
    let c = cases();
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    for case in c["publishes"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let api = fake(&c, case);
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let sheet = folder.join("sheet_cache.jpg");
        if !case.get("file").is_some_and(Value::is_null) {
            std::fs::write(&sheet, content("sheet", 4000)).unwrap();
        }
        let rig = Rig::new(c["safe"].as_i64().unwrap());
        let say = |m: &str, s: i64| rig.statuses.lock().unwrap().push(json!([m, s]));
        let on_progress = |sent: i64, total: i64| rig.progress.lock().unwrap().push((sent, total));
        let random_bits = || rig.bits.fetch_add(1, Ordering::SeqCst);
        let up = Uploader {
            sending: Sending { pause: &rig.pauses, timer: &rig.timer, status: Some(&say), interval: 15.0 },
            pacing: &NoPacing,
            ledger: &rig.ledger,
            now: 100.0,
            random_bits: &random_bits,
            policy: &rig.policy,
            profile: None,
            reuse: &rig.reuse,
        };
        let peer = case["peer"].as_i64().unwrap_or(DST);
        let got = rt.block_on(publish_snapshot(
            &api,
            &up,
            peer,
            &sheet,
            case["file_name"].as_str(),
            case["random_id"].as_i64(),
            case["baseline"].as_i64(),
            Some(&on_progress),
        ));
        let result = match got {
            Ok(m) => json!({"ok": shown(&m)}),
            Err(e) => error(&e, folder),
        };
        same_result(result, case, label);
        assert_eq!(serde_json::to_value(api.calls()).unwrap(), case["calls"], "{label}: calls");
        assert_eq!(json!(*rig.pauses.0.lock().unwrap()), case["sleeps"], "{label}: sleeps");
        assert_eq!(rig.floods(), want_floods(case), "{label}: FloodWaits");
        assert_eq!(progress_shape(&rig.progress.lock().unwrap()), case["progress"], "{label}: progress");
        assert_eq!(left(&rt, &api), case["left"], "{label}: messages left");
    }
}

/// The generator's split: the bytes cut at the limit, the parts named as FFmpeg's are, and fixed facts for each.
struct Tools<'a>(&'a Value);

impl SplitTools for Tools<'_> {
    async fn split(&self, source: &Path, staging: &Path, max_part_bytes: i64, logical_filename: &str) -> Result<SplitVolumeSet, SplitError> {
        let data = std::fs::read(source).unwrap();
        let mut volumes = Vec::new();
        for (n, chunk) in data.chunks(max_part_bytes as usize).enumerate() {
            let index = n as i64 + 1;
            let path = staging.join(ax_core::split_names::playable_part_name(logical_filename, index));
            std::fs::write(&path, chunk).unwrap();
            volumes.push(SplitVolume { index, path, size: chunk.len() as i64 });
        }
        Ok(SplitVolumeSet { logical_filename: logical_filename.to_string(), volumes, total_size: data.len() as i64 })
    }

    async fn probe(&self, _part: &Path) -> Result<VideoMeta, String> {
        let p = self.0;
        Ok(VideoMeta { width: p["width"].as_i64(), height: p["height"].as_i64(), duration: p["duration"].as_f64(), audio_codec: p["audio_codec"].as_str().map(str::to_string) })
    }
}

/// The generator's optimizer: a file of the case's size, or the case's failure.
struct Optimize<'a> {
    case: &'a Value,
    reports: Mutex<Vec<Value>>,
}

impl Optimizer for Optimize<'_> {
    fn ffmpeg(&self) -> Option<String> {
        self.case["ffmpeg"].as_bool().unwrap_or(true).then(|| "ffmpeg".to_string())
    }

    async fn optimize(&self, ffmpeg: &str, src: &Path, out_dir: &Path, limit: i64, report: &mut dyn FnMut(String)) -> Result<(PathBuf, Value), SendError> {
        let name = src.file_name().unwrap().to_string_lossy().to_string();
        self.reports.lock().unwrap().push(json!([ffmpeg, name, limit]));
        report(format!("Compressing {name}: pass 1/3"));
        let made = &self.case["optimized"];
        if let Some(e) = made.as_str() {
            return Err(SendError::Runtime(e.to_string()));
        }
        let stem = src.file_stem().unwrap().to_string_lossy();
        let out = out_dir.join(format!("{stem}.telegram_opt_1.mp4"));
        let file = out.file_name().unwrap().to_string_lossy().to_string();
        std::fs::write(&out, content(&file, made.as_u64().unwrap() as usize)).unwrap();
        let result = match self.case.get("encoder") {
            Some(Value::Null) => json!({}),
            Some(e) if e == "null" => json!({"encoder": null}),
            Some(e) => json!({"encoder": e}),
            None => json!({"encoder": "libx264"}),
        };
        Ok((out, result))
    }
}

#[test]
fn each_local_video_sent_as_python_sends_it() {
    let c = cases();
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let meta = &c["meta"];
    let meta = VideoMeta {
        width: meta["width"].as_i64(),
        height: meta["height"].as_i64(),
        duration: meta["duration"].as_f64(),
        audio_codec: meta["audio_codec"].as_str().map(str::to_string),
    };
    for case in c["sends"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let api = fake(&c, case);
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let name = case.get("file").map(|v| v.as_str()).unwrap_or(Some("movie.mp4"));
        let source = folder.join(name.unwrap_or("absent.mp4"));
        if let Some(name) = name {
            std::fs::write(&source, content(name, case["size"].as_u64().unwrap_or(400_000) as usize)).unwrap();
        }
        let sheet = folder.join("movie.sheet.jpg");
        if case["sheet"].as_bool().unwrap_or(true) {
            std::fs::write(&sheet, content("sheet", 3000)).unwrap();
        }
        let rig = Rig::new(case["safe"].as_i64().unwrap_or(c["safe"].as_i64().unwrap()));
        let say = |m: &str, s: i64| rig.statuses.lock().unwrap().push(json!([m, s]));
        let on_progress = |sent: i64, total: i64| rig.progress.lock().unwrap().push((sent, total));
        let random_bits = || rig.bits.fetch_add(1, Ordering::SeqCst);
        let up = Uploader {
            sending: Sending { pause: &rig.pauses, timer: &rig.timer, status: Some(&say), interval: 15.0 },
            pacing: &NoPacing,
            ledger: &rig.ledger,
            now: 100.0,
            random_bits: &random_bits,
            policy: &rig.policy,
            profile: None,
            reuse: &rig.reuse,
        };
        let told = Mutex::new(Vec::<Value>::new());
        let callback = |p: &UploadedSplitPart| {
            told.lock().unwrap().push(json!([p.part_index, p.message_id]));
            Ok(())
        };
        let how = LocalDelivery {
            path: &source,
            snapshot_path: &sheet,
            caption: "<b>Movie</b>",
            meta: &meta,
            file_name: case["file_name"].as_str().unwrap_or("movie.mp4"),
            split_upload: case["split_upload"].as_bool().unwrap_or(false),
            oversized_file_policy: case["policy"].as_str(),
            split_group_id: Some("group-1"),
            part_callback: Some(&callback),
            message_random_id: Some(5151),
            baseline_message_id: Some(24),
            progress: Some(&on_progress),
        };
        let optimizer = Optimize { case, reports: Mutex::default() };
        let probe = |_: &Path| -> Result<VideoMeta, String> { panic!("the facts were given") };
        let peer = case["peer"].as_i64().unwrap_or(DST);
        let got = rt.block_on(send_local_video(&api, &up, &Tools(&c["probe"]), &optimizer, peer, &how, &probe));
        let result = match got {
            Ok(Delivered::Video(m)) => json!({"video": shown(&m)}),
            Ok(Delivered::Split(s)) => json!({"split": {
                "parts": s.parts.iter().map(|p| json!([p.part_index, p.message_id, p.telegram_filename, p.size_bytes])).collect::<Vec<_>>(),
                "primary": s.primary_message.id,
                "logical_filename": s.logical_filename,
                "total_size": s.total_size,
            }}),
            Err(e) => error(&e, folder),
        };
        same_result(result, case, label);
        assert_eq!(serde_json::to_value(api.calls()).unwrap(), case["calls"], "{label}: calls");
        assert_eq!(json!(api.sent()), case["sent"], "{label}: what was sent");
        assert_eq!(json!(*rig.statuses.lock().unwrap()), case["statuses"], "{label}: statuses");
        assert_eq!(json!(*rig.pauses.0.lock().unwrap()), case["sleeps"], "{label}: sleeps");
        assert_eq!(rig.floods(), want_floods(case), "{label}: FloodWaits");
        assert_eq!(json!(*told.lock().unwrap()), case["told_parts"], "{label}: parts told");
        let reports: Vec<Value> = case["reports"].as_array().unwrap().iter().map(|r| json!([r[0], r[1], r[2]])).collect();
        assert_eq!(json!(*optimizer.reports.lock().unwrap()), json!(reports), "{label}: optimizer asked");
        assert_eq!(rig.ledger.lock().unwrap().len() as u64, case["kept"].as_u64().unwrap(), "{label}: ledger");
        assert_eq!(progress_shape(&rig.progress.lock().unwrap()), case["progress"], "{label}: progress");
        assert_eq!(left(&rt, &api), case["left"], "{label}: messages left");
    }
}
