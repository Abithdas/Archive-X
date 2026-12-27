//! The local uploader's catalogue step against what Python's `_prepare_local_upload_catalogue` did
//! (`tools/parity/gen_uploader_catalogue_vectors.py`).

mod winpath;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};
use winpath::*;

use ax_db::rusqlite::{params, Connection};
use ax_telegram::transfer_manager::TransferError;
use ax_telegram::uploader::*;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

const CASES: &str = include_str!("uploader_catalogue_cases.json");
const MTIME_NS: u64 = 1_700_000_000_123_456_700;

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

struct Host<'a> {
    case: &'a Value,
    folder: PathBuf,
    events: Mutex<Vec<Value>>,
    checks: Mutex<Vec<Value>>,
}

impl Host<'_> {
    fn push(&self, e: Value) {
        self.events.lock().unwrap().push(e);
    }

    fn check(&self, e: Value) {
        self.checks.lock().unwrap().push(e);
    }
}

impl ReadyHost for Host<'_> {
    fn frames_dir(&self, video: &Path) -> PathBuf {
        video.parent().unwrap().join("frames").join(video.file_name().unwrap())
    }

    fn frame_quality(&self, frames: &Path) -> Result<Value, TransferError> {
        self.check(json!(["frame_quality", frames.to_string_lossy()]));
        let name = frames.file_name().unwrap().to_string_lossy().into_owned();
        let bad = self.case.get("bad").and_then(Value::as_array).is_some_and(|b| b.iter().any(|x| x == name.as_str()));
        Ok(if bad { json!({"ready": false}) } else { json!({"ready": true, "frame_count": 36, "corrupt_frames": []}) })
    }

    fn ensure_resource_tables(&self) -> Result<(), TransferError> {
        self.check(json!(["ensure"]));
        Ok(())
    }

    fn log(&self, message: &str, level: &str) {
        self.check(json!(["log", [message, level]]));
    }
}

impl CatalogueHost for Host<'_> {
    fn job_id(&self) -> String {
        "job-1".into()
    }

    fn job(&self) -> Value {
        self.case.get("job").cloned().unwrap_or(json!({"destination_channel": "-100999"}))
    }

    fn report(&self, completed: i64, total: i64, current_item: &str, operation: &str, progress: Option<f64>, force: bool) {
        self.push(json!(["report", {"completed": completed, "total": total, "current_item": current_item, "operation": operation, "progress": progress, "force": force}]));
    }

    fn activity(&self, message: &str, operation: &str, current_item: &str, event: &str, details: Value) {
        self.push(json!(["activity", {"message": message, "operation": operation, "current_item": current_item, "event": event, "details": details}]));
    }

    fn log_event(&self, message: &str, level: &str, event: &str, details: Value) {
        self.push(json!(["log", [message, level, event, details]]));
    }

    fn save_state(&self, state: &Value) {
        self.push(json!(["save_state", state]));
    }

    fn oshash_file(&self, path: &Path) -> Result<String, TransferError> {
        self.push(json!(["oshash_file", path.to_string_lossy()]));
        Ok(format!("{}-oshash", path.file_stem().unwrap().to_string_lossy()))
    }

    fn get_job(&self, job_id: &str) -> Option<Value> {
        self.push(json!(["get_job", job_id]));
        self.case.get("child").filter(|c| !c.is_null()).cloned()
    }

    fn create_job(&self, job_type: &str, source: &str, channel: &str, detail: &str, priority: i64, max_retries: i64) -> Result<String, TransferError> {
        let detail: Value = serde_json::from_str(detail).unwrap();
        self.push(json!(["create_job", [job_type, source, channel, detail, priority, max_retries]]));
        Ok("child-new".into())
    }

    async fn wait_for_child(&self, child_id: &str) -> Result<Value, TransferError> {
        self.push(json!(["wait_for_child", child_id]));
        if let Some(detail) = self.case.get("child_detail") {
            return Ok(json!({"status": "COMPLETED", "detail": detail}));
        }
        let videos: Vec<Value> = self
            .case
            .get("child_videos")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|c| {
                let mut m = c.as_object().unwrap().clone();
                if let Some(name) = m.remove("name") {
                    m.insert("path".into(), json!(self.folder.join(name.as_str().unwrap()).to_string_lossy()));
                }
                Value::Object(m)
            })
            .collect();
        Ok(json!({"status": "COMPLETED", "detail": json!({"channel_queue": [{"videos": videos}]}).to_string()}))
    }

    async fn build_caption(&self, video: &Path, meta: &Value, oshash: &str, media_id: i64) -> Result<String, TransferError> {
        self.check(json!(["build_caption", [video.to_string_lossy(), meta, oshash, media_id]]));
        let name = video.file_name().unwrap().to_string_lossy().into_owned();
        if let Some(text) = self.case.get("caption_fail").and_then(|f| f.get(&name)) {
            return Err(TransferError::new("RuntimeError", text.as_str().unwrap()));
        }
        Ok(format!("<b>{}</b>", video.file_stem().unwrap().to_string_lossy()))
    }
}

/// The case's videos: given, or (a brief case) the thousand the generator made.
fn specs(case: &Value) -> Vec<Value> {
    match case.get("videos") {
        Some(Value::Array(v)) => v.clone(),
        _ => (0..1001).map(|i| json!({"name": format!("w{i:04}.mp4"), "row": 100 + i})).collect(),
    }
}

fn world(folder: &Path, case: &Value) -> (Connection, Vec<PathBuf>, Map<String, Value>) {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE media(id INTEGER PRIMARY KEY, source_channel TEXT, source_message_id INTEGER, filename TEXT, size INTEGER);
         CREATE TABLE resource_state(media_id INTEGER PRIMARY KEY, catalogue_state TEXT, snapshot_state TEXT);
         CREATE TABLE asset_registry(id INTEGER PRIMARY KEY, media_id INTEGER, asset_type TEXT, state TEXT, path TEXT, updated_at TEXT);",
    )
    .unwrap();
    let mut videos = Vec::new();
    let mut manifest = Map::new();
    for spec in specs(case) {
        let name = spec["name"].as_str().unwrap();
        let video = folder.join(name);
        videos.push(video.clone());
        if spec.get("file") != Some(&Value::Null) {
            fs::write(&video, vec![b'v'; spec.get("file").and_then(Value::as_u64).unwrap_or(5) as usize]).unwrap();
            fs::File::options().write(true).open(&video).unwrap().set_modified(UNIX_EPOCH + Duration::from_nanos(MTIME_NS)).unwrap();
        }
        let key = video.to_string_lossy().into_owned();
        if spec.get("manifest").is_some() || spec.get("oshash").is_some() {
            let mut entry = spec.get("manifest").cloned().unwrap_or(json!({}));
            if let (Some(m), Some(h)) = (entry.as_object_mut(), spec.get("oshash")) {
                m.insert("oshash".into(), h.clone());
            }
            manifest.insert(key, entry);
        }
        if let Some(row) = spec.get("row").and_then(Value::as_i64) {
            let given = spec.get("oshash").and_then(Value::as_str).unwrap_or("").trim().to_string();
            let oshash = if given.is_empty() { format!("{}-oshash", video.file_stem().unwrap().to_string_lossy()) } else { given };
            let message_id = if spec.get("row_match").and_then(Value::as_bool).unwrap_or(true) { local_message_id(&oshash) } else { 999 };
            conn.execute(
                "INSERT INTO media VALUES(?,'local_upload',?,?,?)",
                params![row, message_id, name, spec.get("row_size").and_then(Value::as_i64).unwrap_or(5)],
            )
            .unwrap();
            conn.execute("INSERT INTO resource_state VALUES(?,'COMPLETE',?)", params![row, spec.get("row_state").and_then(Value::as_str).unwrap_or("READY")])
                .unwrap();
            let rep = folder.join(format!("rep-{row}.jpg"));
            fs::write(&rep, b"rrr").unwrap();
            conn.execute(
                "INSERT INTO asset_registry(media_id,asset_type,state,path,updated_at) VALUES(?,'PLAYBACK_REPRESENTATIVE','READY',?,'2026-01-02')",
                params![row, rep.to_string_lossy()],
            )
            .unwrap();
        }
    }
    (conn, videos, manifest)
}

/// The preparation signature of the parts Python digested, rebuilt with this folder's paths.
fn signature(text: &Value, folder: &Path) -> Option<String> {
    let parts: Vec<Value> = serde_json::from_str(text.as_str()?).unwrap();
    let rebuilt: Vec<Value> = parts
        .iter()
        .map(|p| {
            let name = p[0].as_str().unwrap().rsplit('/').next().unwrap();
            let path = ax_telegram::local_videos::realpath(&folder.join(name)).to_string_lossy().into_owned();
            json!([ax_core::text::casefold(&path), p[1], p[2], p[3]])
        })
        .collect();
    Some(format!("{:x}", Sha256::digest(serde_json::to_string(&rebuilt).unwrap().as_bytes())))
}

fn sorted(items: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = items.iter().map(|v| v.to_string()).collect();
    out.sort();
    out
}

#[tokio::test]
async fn the_catalogue_prepared_as_python_prepares_it() {
    let c: Value = serde_json::from_str(CASES).unwrap();
    for case in c["catalogues"].as_array().unwrap() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let label = &case["label"];
        let (conn, videos, mut manifest) = world(folder, case);
        let expected_signature = signature(&case["signature_text"], folder);
        let mut state = case["given_state"].as_object().cloned().unwrap_or_default();
        if state.get("metadata_assets_signature") == Some(&json!("<signature>")) {
            state.insert("metadata_assets_signature".into(), json!(expected_signature.clone().unwrap()));
        }
        let mut failed = case.get("failed").and_then(Value::as_object).cloned().unwrap_or_default();
        let parallel = case.get("parallel").and_then(Value::as_u64).unwrap_or(8) as usize;
        let host = Host { case, folder: folder.to_path_buf(), events: Mutex::new(Vec::new()), checks: Mutex::new(Vec::new()) };
        let result = match prepare_local_upload_catalogue(&conn, &host, &videos, &mut manifest, &mut state, &mut failed, parallel).await {
            Ok(()) => json!({"ok": true}),
            Err(e) => json!({"error": e.class, "text": e.text}),
        };
        let mut events = host.events.into_inner().unwrap();
        let mut checks = host.checks.into_inner().unwrap();
        let brief = case.get("brief").and_then(Value::as_bool).unwrap_or(false);
        if brief {
            let logs = events.iter().filter(|e| e[0] == "log").cloned();
            let first = events.iter().find(|e| e[0] == "report").cloned();
            events = logs.chain(first).collect();
            checks.clear();
        }
        let mut got = json!({"result": result, "events": events, "checks": checks});
        if !brief {
            got["manifest"] = Value::Object(manifest);
            got["failed"] = Value::Object(failed);
            got["state"] = Value::Object(state);
        }
        let mut text = norm(&got, folder).to_string();
        if let Some(sig) = &expected_signature {
            text = text.replace(sig.as_str(), "<signature>");
        }
        let got: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(got["result"], case["result"], "{label}: result");
        let (have, want) = (got["events"].as_array().unwrap(), case["events"].as_array().unwrap());
        for (i, (e, w)) in have.iter().zip(want).enumerate() {
            assert_eq!(e, w, "{label}: event {i}");
        }
        assert_eq!(have.len(), want.len(), "{label}: events");
        assert_eq!(sorted(got["checks"].as_array().unwrap()), sorted(case["checks"].as_array().unwrap()), "{label}: checks");
        if !brief {
            for k in ["manifest", "failed", "state"] {
                assert_eq!(got[k], case[k], "{label}: {k}");
            }
        }
    }
}
