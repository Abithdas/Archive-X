//! The local uploader's preparation and readiness checks against what Python's `engines/uploader.py` did
//! (`tools/parity/gen_uploader_prepare_vectors.py`).

mod winpath;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Mutex;
use winpath::*;

use ax_db::rusqlite::{params, Connection};
use ax_telegram::transfer_manager::TransferError;
use ax_telegram::uploader::*;
use serde_json::{json, Map, Value};

const CASES: &str = include_str!("uploader_prepare_cases.json");
const OSHASH: &str = "clip-one-oshash";

fn cases() -> Value {
    serde_json::from_str(CASES).unwrap()
}

fn list(c: &Value, key: &str) -> Vec<Value> {
    c[key].as_array().unwrap().clone()
}

/// The case folder written `<folder>` (as resolved and case folded, as resolved, as given), and `/` between parts.
fn norm_text(s: &str, folder: &Path) -> String {
    let real = ax_telegram::local_videos::realpath(folder).to_string_lossy().into_owned();
    let bases = [ax_core::text::casefold(&real), real, folder.to_string_lossy().into_owned()];
    // each spelling as written, in Python's repr and with `/` (`posix`), then `/` between parts
    posix(s, &bases.iter().map(|b| (b.as_str(), "<folder>")).collect::<Vec<_>>()).replace('\\', "/")
}

fn norm(v: &Value, folder: &Path) -> Value {
    match v {
        Value::String(s) => json!(norm_text(s, folder)),
        Value::Array(items) => json!(items.iter().map(|x| norm(x, folder)).collect::<Vec<_>>()),
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (norm_text(k, folder), norm(x, folder))).collect()),
        other => other.clone(),
    }
}

fn error(e: &TransferError) -> Value {
    json!({"error": e.class, "text": e.text})
}

fn box_bytes(kind: &str, size: u32) -> Vec<u8> {
    let mut b = size.to_be_bytes().to_vec();
    b.extend(kind.as_bytes());
    b.resize(size as usize, 0);
    b
}

#[test]
fn a_streamable_file_known_as_python_knows_it() {
    for case in list(&cases(), "streamable") {
        let got = is_telegram_direct_streamable_meta(&case["meta"], case["filename"].as_str());
        assert_eq!(got, case["streamable"].as_bool().unwrap(), "{case}");
    }
}

#[test]
fn the_encoder_set_up_as_python_sets_it_up() {
    for case in list(&cases(), "encoders") {
        let got = encoder_args(case["encoder"].as_str().unwrap(), case["style"].as_str().unwrap(), case["height"].as_i64().unwrap(), case["fps"].as_f64().unwrap());
        assert_eq!(json!(got), case["args"], "{case}");
    }
}

struct Prep<'a> {
    case: &'a Value,
    reports: Mutex<Vec<Value>>,
    calls: Mutex<Vec<Value>>,
}

impl PrepareHost for Prep<'_> {
    async fn probe(&self, _src: &Path) -> Result<Value, TransferError> {
        match &self.case["meta"] {
            Value::Null => Err(TransferError::new("RuntimeError", "Media probe failed for Clip.mp4: no streams")),
            meta => Ok(meta.clone()),
        }
    }

    fn report(&self, completed: i64, total: i64, current_item: &str, operation: &str, progress: Option<f64>) {
        self.reports.lock().unwrap().push(json!([completed, total, current_item, operation, progress]));
    }

    async fn encoder(&self) -> String {
        self.case.get("encoder").map_or("libx264".into(), |e| e[0].as_str().unwrap().to_string())
    }

    fn encoder_style(&self, _encoder: &str) -> String {
        self.case.get("encoder").map_or("full".into(), |e| e[1].as_str().unwrap().to_string())
    }

    async fn remux(&self, cmd: &[String]) -> Result<(i64, String), TransferError> {
        self.calls.lock().unwrap().push(json!(cmd));
        let r = &self.case["remux"];
        if r.get("missing").is_some() {
            return Err(TransferError::new("FileNotFoundError", "[Errno 2] No such file or directory: 'ffmpeg'"));
        }
        if r.get("timeout").is_some() {
            return Err(TransferError::new("RuntimeError", "FFmpeg faststart remux timed out"));
        }
        let out = PathBuf::from(cmd.last().unwrap());
        if let Some(size) = r.get("out").and_then(Value::as_u64) {
            if r.get("slow").is_some() {
                fs::write(&out, vec![b'm'; size as usize / 2]).unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
            }
            fs::write(&out, vec![b'm'; size as usize]).unwrap();
        }
        Ok((r.get("code").and_then(Value::as_i64).unwrap_or(0), r.get("stderr").and_then(Value::as_str).unwrap_or("").to_string()))
    }

    async fn encode(&self, cmd: &[String], line: &(dyn Fn(&str) + Sync)) -> Result<(i64, String), TransferError> {
        self.calls.lock().unwrap().push(json!(cmd));
        let e = &self.case["encode"];
        if e.get("missing").is_some() {
            return Err(TransferError::new("FileNotFoundError", "[Errno 2] No such file or directory: 'ffmpeg'"));
        }
        for l in e.get("lines").and_then(Value::as_array).cloned().unwrap_or_default() {
            line(&format!("{}\n", l.as_str().unwrap()));
        }
        if e.get("out").is_some_and(|v| v == true) {
            fs::write(cmd.last().unwrap(), b"eeeeeeeeee").unwrap();
        }
        Ok((e.get("code").and_then(Value::as_i64).unwrap_or(0), e.get("stderr").and_then(Value::as_str).unwrap_or("").to_string()))
    }
}

#[tokio::test]
async fn a_video_prepared_as_python_prepares_it() {
    let first = [box_bytes("ftyp", 16), box_bytes("moov", 24), box_bytes("mdat", 64)].concat();
    let later = [box_bytes("ftyp", 16), box_bytes("mdat", 64), box_bytes("moov", 24)].concat();
    for case in list(&cases(), "prepares") {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let src = folder.join(case["name"].as_str().unwrap());
        fs::write(&src, if case["bytes"] == "first" { &first } else { &later }).unwrap();
        let host = Prep { case: &case, reports: Mutex::new(Vec::new()), calls: Mutex::new(Vec::new()) };
        let ffmpeg = match case.get("ffmpeg") {
            None => Some("ffmpeg"),
            Some(v) => v.as_str(),
        };
        let work = case.get("work").map(|_| folder.join(".archivex_upload_work"));
        let index = case.get("index").and_then(Value::as_i64).unwrap_or(0);
        let total = case.get("total").and_then(Value::as_i64).unwrap_or(1);
        let got = match prepare_video(&host, &src, ffmpeg, index, total, work.as_deref()).await {
            Ok(p) => json!({"ok": p.to_string_lossy()}),
            Err(e) => error(&e),
        };
        let label = &case["label"];
        assert_eq!(norm(&got, folder), case["result"], "{label}");
        assert_eq!(norm(&json!(host.reports.into_inner().unwrap()), folder), case["reports"], "{label}");
        assert_eq!(norm(&json!(host.calls.into_inner().unwrap()), folder), case["calls"], "{label}");
    }
}

struct Ready<'a> {
    case: &'a Value,
    logs: Mutex<Vec<Value>>,
    calls: Mutex<Vec<Value>>,
}

impl ReadyHost for Ready<'_> {
    fn frames_dir(&self, video: &Path) -> PathBuf {
        video.parent().unwrap().join("frames").join(video.file_name().unwrap())
    }

    fn frame_quality(&self, frames: &Path) -> Result<Value, TransferError> {
        self.calls.lock().unwrap().push(json!(["frame_quality", frames.to_string_lossy()]));
        match self.case.get("quality") {
            Some(Value::String(s)) if s == "raise" => Err(TransferError::new("OSError", "[Errno 5] Input/output error")),
            Some(q) => Ok(q.clone()),
            None => Ok(json!({"ready": true, "frame_count": 36, "corrupt_frames": []})),
        }
    }

    fn ensure_resource_tables(&self) -> Result<(), TransferError> {
        self.calls.lock().unwrap().push(json!(["ensure"]));
        Ok(())
    }

    fn log(&self, message: &str, level: &str) {
        self.logs.lock().unwrap().push(json!([message, level]));
    }
}

fn overlay(base: Value, over: Option<&Value>) -> Map<String, Value> {
    let mut m = base.as_object().unwrap().clone();
    if let Some(Value::Object(o)) = over {
        for (k, v) in o {
            m.insert(k.clone(), v.clone());
        }
    }
    m
}

/// The case's database and files, as the generator makes them.
fn world(folder: &Path, case: &Value) -> (Connection, PathBuf) {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE media(id INTEGER PRIMARY KEY, source_channel TEXT, source_message_id INTEGER, filename TEXT, size INTEGER);
         CREATE TABLE resource_state(media_id INTEGER PRIMARY KEY, catalogue_state TEXT, snapshot_state TEXT);
         CREATE TABLE asset_registry(id INTEGER PRIMARY KEY, media_id INTEGER, asset_type TEXT, state TEXT, path TEXT, updated_at TEXT);",
    )
    .unwrap();
    let video = folder.join("Clip One.mp4");
    fs::create_dir(folder.join("sub")).unwrap();
    match case.get("file") {
        Some(Value::Null) => {}
        Some(n) => fs::write(&video, vec![b'v'; n.as_u64().unwrap() as usize]).unwrap(),
        None => fs::write(&video, b"vvvvv").unwrap(),
    }
    let row = overlay(json!({"source_channel": "local_upload", "filename": "Clip One.mp4"}), case.get("row"));
    conn.execute(
        "INSERT INTO media VALUES(7,?,?,?,?)",
        params![row["source_channel"].as_str(), local_message_id(OSHASH), row["filename"].as_str(), case.get("size").map_or(Some(5), Value::as_i64)],
    )
    .unwrap();
    if case.get("state") != Some(&Value::Null) {
        let state = overlay(json!({"catalogue_state": "COMPLETE", "snapshot_state": "READY"}), case.get("state"));
        conn.execute("INSERT INTO resource_state VALUES(7,?,?)", params![state["catalogue_state"].as_str(), state["snapshot_state"].as_str()])
            .unwrap();
    }
    if case.get("asset") != Some(&Value::Null) {
        let asset = overlay(json!({"file": 3, "state": "READY"}), case.get("asset"));
        let rep = folder.join("rep.jpg");
        if let Some(n) = asset["file"].as_u64() {
            fs::write(&rep, vec![b'r'; n as usize]).unwrap();
        }
        conn.execute(
            "INSERT INTO asset_registry(media_id,asset_type,state,path,updated_at) VALUES(7,'PLAYBACK_REPRESENTATIVE',?,?,'2026-01-02')",
            params![asset["state"].as_str(), rep.to_string_lossy()],
        )
        .unwrap();
        if asset.contains_key("older") {
            conn.execute(
                "INSERT INTO asset_registry(media_id,asset_type,state,path,updated_at) VALUES(7,'PLAYBACK_REPRESENTATIVE','READY',?,'2026-01-01')",
                params![folder.join("gone.jpg").to_string_lossy()],
            )
            .unwrap();
        }
    }
    (conn, video)
}

#[test]
fn a_staged_video_checked_as_python_checks_it() {
    for case in list(&cases(), "ready") {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let (conn, video) = world(folder, &case);
        let host = Ready { case: &case, logs: Mutex::new(Vec::new()), calls: Mutex::new(Vec::new()) };
        let media_id = case.get("media_id").and_then(Value::as_i64).unwrap_or(7);
        let log = case.get("log").and_then(Value::as_bool).unwrap_or(true);
        let ensure = case.get("ensure").and_then(Value::as_bool).unwrap_or(false);
        let got = match require_local_upload_assets_ready(&conn, &host, media_id, &video, log, ensure) {
            Ok(details) => json!({"ok": details}),
            Err(e) => error(&e),
        };
        let label = &case["label"];
        assert_eq!(norm(&got, folder), case["result"], "{label}");
        assert_eq!(norm(&json!(host.logs.into_inner().unwrap()), folder), case["logs"], "{label}");
        assert_eq!(norm(&json!(host.calls.into_inner().unwrap()), folder), case["calls"], "{label}");
    }
}

#[test]
fn videos_staged_before_reused_as_python_reuses_them() {
    for case in list(&cases(), "prepared") {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let (conn, _video) = world(folder, &case);
        let host = Ready { case: &case, logs: Mutex::new(Vec::new()), calls: Mutex::new(Vec::new()) };
        let items: Vec<Value> = case["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| match i {
                Value::Object(m) => {
                    Value::Object(m.iter().map(|(k, v)| (k.clone(), v.as_str().map_or(v.clone(), |s| json!(s.replace("{f}", &folder.to_string_lossy()))))).collect())
                }
                other => other.clone(),
            })
            .collect();
        let done = AtomicI64::new(0);
        let ready = already_prepared_local_media(&conn, &host, &items, &done).unwrap();
        let label = &case["label"];
        assert_eq!(norm(&Value::Object(ready), folder), case["ready"], "{label}");
        assert_eq!(done.load(Ordering::SeqCst), case["done"].as_i64().unwrap(), "{label}");
        // the checks run eight at a time in Python, so their order there is not fixed: compare them as a set
        let mut calls: Vec<String> = host.calls.into_inner().unwrap().iter().map(|c| norm(c, folder).to_string()).collect();
        let mut want: Vec<String> = case["calls"].as_array().unwrap().iter().map(Value::to_string).collect();
        calls.sort();
        want.sort();
        assert_eq!(calls, want, "{label}");
    }
}

#[test]
fn content_automation_s_videos_held_back_as_python_holds_them() {
    for case in list(&cases(), "filters") {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let at = |s: &Value| s.as_str().unwrap().replace("{f}", &folder.to_string_lossy());
        let conn = Connection::open_in_memory().unwrap();
        if case.get("table").is_none() {
            conn.execute_batch("CREATE TABLE automation_items(id INTEGER PRIMARY KEY, local_path TEXT)").unwrap();
            for p in case["owned"].as_array().unwrap() {
                conn.execute("INSERT INTO automation_items(local_path) VALUES(?)", [at(p)]).unwrap();
            }
        }
        let videos: Vec<PathBuf> = case["videos"].as_array().unwrap().iter().map(|v| PathBuf::from(at(v))).collect();
        let (allowed, blocked) = filter_local_upload_candidates(&conn, &videos);
        let shown = |ps: Vec<PathBuf>| norm(&json!(ps.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>()), folder);
        assert_eq!(shown(allowed), case["allowed"], "{case}");
        assert_eq!(shown(blocked), case["blocked"], "{case}");
    }
}
