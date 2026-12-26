//! How the local uploader plans its job, against what Python's `run` did up to its first send
//! (`tools/parity/gen_uploader_plan_vectors.py`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

use ax_db::rusqlite::{params, Connection};
use ax_telegram::fake::FakeTelegram;
use ax_telegram::transfer_manager::TransferError;
use ax_telegram::uploader::*;
use serde_json::{json, Value};

const CASES: &str = include_str!("uploader_plan_cases.json");

fn norm_text(s: &str, folder: &Path) -> String {
    let real = ax_telegram::local_videos::realpath(folder).to_string_lossy().into_owned();
    let mut out = s.to_string();
    for f in [ax_core::text::casefold(&real), real, folder.to_string_lossy().into_owned()] {
        out = out.replace(&f, "<folder>");
    }
    out.replace('\\', "/")
}

/// The folder written as `<folder>`, and the preparation signature (a digest of this folder's paths, which
/// `tests/uploader_catalogue.rs` checks) as `<signature>`.
fn norm(v: &Value, folder: &Path) -> Value {
    match v {
        Value::String(s) => json!(norm_text(s, folder)),
        Value::Array(items) => json!(items.iter().map(|x| norm(x, folder)).collect::<Vec<_>>()),
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, x)| (norm_text(k, folder), if k == "metadata_assets_signature" { json!("<signature>") } else { norm(x, folder) }))
                .collect(),
        ),
        other => other.clone(),
    }
}

struct Host<'a> {
    case: &'a Value,
    files: Vec<Value>,
    hd: &'a Value,
    wall: f64,
    folder: PathBuf,
    state: Value,
    clock: Mutex<f64>,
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

    fn file(&self, path: &Path) -> Value {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        self.files.iter().find(|f| f["name"].as_str().unwrap().rsplit('/').next() == Some(name.as_str())).cloned().unwrap()
    }
}

impl ReadyHost for Host<'_> {
    fn frames_dir(&self, video: &Path) -> PathBuf {
        video.parent().unwrap().join("frames").join(video.file_name().unwrap())
    }

    fn frame_quality(&self, frames: &Path) -> Result<Value, TransferError> {
        self.check(json!(["frame_quality", frames.to_string_lossy()]));
        let name = frames.file_name().unwrap().to_string_lossy().into_owned();
        let losing = self.case.get("lose").and_then(Value::as_array).is_some_and(|l| l.iter().any(|x| x == name.as_str()));
        let catalogued = self.events.lock().unwrap().iter().any(|e| e[0] == "save_state" && e[1].get("metadata_assets_media_ids").is_some());
        Ok(if losing && catalogued { json!({"ready": false}) } else { json!({"ready": true, "frame_count": 36, "corrupt_frames": []}) })
    }

    fn ensure_resource_tables(&self) -> Result<(), TransferError> {
        self.check(json!(["ensure"]));
        Ok(())
    }

    fn log(&self, message: &str, level: &str) {
        self.check(json!(["log", [message, level]]));
    }
}

impl PrefetchHost for Host<'_> {
    fn report(&self, completed: i64, total: i64, current_item: &str, operation: &str) {
        self.push(json!(["report", {"completed": completed, "total": total, "current_item": current_item, "operation": operation, "progress": null, "force": false}]));
    }

    fn save_state(&self, state: &Value) {
        self.push(json!(["save_state", state]));
    }

    fn now(&self) -> f64 {
        let mut clock = self.clock.lock().unwrap();
        *clock += 1.0;
        *clock
    }

    fn probe(&self, ffprobe: Option<&str>, path: &Path) -> Result<Value, TransferError> {
        self.check(json!(["probe", [ffprobe, path.to_string_lossy()]]));
        match self.file(path).get("probe") {
            Some(v) if v == "fail" => Err(TransferError::new("RuntimeError", "ffprobe failed")),
            Some(v) => Ok(v.clone()),
            None => Ok(self.hd.clone()),
        }
    }

    fn oshash_file(&self, path: &Path) -> Result<String, TransferError> {
        self.check(json!(["oshash_file", path.to_string_lossy()]));
        Ok(format!("{}-oshash", path.file_stem().unwrap().to_string_lossy()))
    }

    fn display_rotation(&self, path: &Path) -> Result<i64, TransferError> {
        self.check(json!(["display_rotation", path.to_string_lossy()]));
        Ok(self.file(path).get("rotation").and_then(Value::as_i64).unwrap_or(0))
    }
}

impl CatalogueHost for Host<'_> {
    fn job_id(&self) -> String {
        "job-1".into()
    }

    fn job(&self) -> Value {
        let mut cfg = json!({"folder": self.folder.to_string_lossy()});
        for (k, v) in self.case.get("cfg").and_then(Value::as_object).cloned().unwrap_or_default() {
            cfg[k] = json!(norm_text_back(&v, &self.folder));
        }
        let detail = self.case.get("detail").cloned().unwrap_or_else(|| json!(cfg.to_string()));
        let mut job = json!({"detail": detail, "destination_channel": "-1001000000010"});
        for (k, v) in self.case.get("job").and_then(Value::as_object).cloned().unwrap_or_default() {
            job[k] = v;
        }
        job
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
        PrefetchHost::oshash_file(self, path)
    }

    fn get_job(&self, job_id: &str) -> Option<Value> {
        self.push(json!(["get_job", job_id]));
        None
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
        let renamed = self.case.get("manifest_media").cloned().unwrap_or(json!({}));
        let videos: Vec<Value> = self
            .case
            .get("child_videos")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|c| {
                let mut m = c.as_object().unwrap().clone();
                let name = m.remove("name").unwrap();
                if let Some(id) = renamed.get(name.as_str().unwrap()) {
                    m.insert("media_id".into(), id.clone());
                }
                m.insert("path".into(), json!(self.folder.join(name.as_str().unwrap()).to_string_lossy()));
                Value::Object(m)
            })
            .collect();
        Ok(json!({"status": "COMPLETED", "detail": json!({"channel_queue": [{"videos": videos}]}).to_string()}))
    }

    async fn build_caption(&self, video: &Path, meta: &Value, oshash: &str, media_id: i64) -> Result<String, TransferError> {
        self.check(json!(["build_caption", [video.to_string_lossy(), meta, oshash, media_id]]));
        Ok(format!("<b>{}</b>", video.file_stem().unwrap().to_string_lossy()))
    }
}

impl PlanHost for Host<'_> {
    fn load_state(&self, default: &Value) -> Value {
        if self.state.as_object().is_some_and(|m| !m.is_empty()) {
            self.state.clone()
        } else {
            default.clone()
        }
    }

    fn validate_folder(&self, _folder: &Path) -> Result<(), String> {
        match self.case.get("blocked").and_then(Value::as_str) {
            Some(why) => Err(why.into()),
            None => Ok(()),
        }
    }

    fn ffmpeg_tools(&self) -> (Option<String>, Option<String>) {
        (Some("/usr/bin/ffmpeg".into()), Some("/usr/bin/ffprobe".into()))
    }

    fn wall_now(&self) -> f64 {
        self.wall
    }
}

/// A case's `{folder}` (the generator's placeholder) as this folder.
fn norm_text_back(v: &Value, folder: &Path) -> Value {
    let text = v.to_string().replace("{folder}", &folder.to_string_lossy().replace('\\', "\\\\"));
    serde_json::from_str(&text).unwrap()
}

fn world(folder: &Path, case: &Value, files: &[Value], mtime_ns: u64, wall: f64) -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE media(id INTEGER PRIMARY KEY, source_channel TEXT, source_message_id INTEGER, filename TEXT, size INTEGER);
         CREATE TABLE resource_state(media_id INTEGER PRIMARY KEY, catalogue_state TEXT, snapshot_state TEXT);
         CREATE TABLE asset_registry(id INTEGER PRIMARY KEY, media_id INTEGER, asset_type TEXT, state TEXT, path TEXT, updated_at TEXT);
         CREATE TABLE automation_items(id INTEGER PRIMARY KEY, local_path TEXT);",
    )
    .unwrap();
    for name in case.get("owned").and_then(Value::as_array).cloned().unwrap_or_default() {
        conn.execute("INSERT INTO automation_items(local_path) VALUES(?)", [folder.join(name.as_str().unwrap()).to_string_lossy()]).unwrap();
    }
    fs::create_dir(folder.join("sub")).unwrap();
    for spec in files {
        let video = folder.join(spec["name"].as_str().unwrap());
        let size = spec["size"].as_u64().unwrap();
        fs::write(&video, vec![b'v'; size as usize]).unwrap();
        let at = if spec.get("busy").and_then(Value::as_bool).unwrap_or(false) { (wall * 1e9) as u64 - 1_000_000_000 } else { mtime_ns };
        fs::File::options().write(true).open(&video).unwrap().set_modified(UNIX_EPOCH + Duration::from_nanos(at)).unwrap();
        if let Some(row) = spec.get("row").and_then(Value::as_i64) {
            let oshash = format!("{}-oshash", video.file_stem().unwrap().to_string_lossy());
            let message_id = if spec.get("row_match").and_then(Value::as_bool).unwrap_or(true) { local_message_id(&oshash) } else { 999 };
            let name = video.file_name().unwrap().to_string_lossy().into_owned();
            conn.execute("INSERT INTO media VALUES(?,'local_upload',?,?,?)", params![row, message_id, name, size as i64]).unwrap();
            conn.execute("INSERT INTO resource_state VALUES(?,'COMPLETE','READY')", [row]).unwrap();
            let rep = folder.join(format!("rep-{row}.jpg"));
            fs::write(&rep, b"rrr").unwrap();
            conn.execute(
                "INSERT INTO asset_registry(media_id,asset_type,state,path,updated_at) VALUES(?,'PLAYBACK_REPRESENTATIVE','READY',?,'2026-01-02')",
                params![row, rep.to_string_lossy()],
            )
            .unwrap();
        }
    }
    conn
}

fn sorted_texts(items: impl IntoIterator<Item = String>) -> Value {
    let mut out: Vec<String> = items.into_iter().map(|s| s.trim_start_matches(NOT_A_PATH).to_string()).collect();
    out.sort();
    json!(out)
}

/// A value with its objects' keys in order (`preserve_order` keeps them as inserted), for a stable text.
fn canon(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            Value::Object(keys.into_iter().map(|k| (k.clone(), canon(&m[k]))).collect())
        }
        Value::Array(items) => json!(items.iter().map(canon).collect::<Vec<_>>()),
        other => other.clone(),
    }
}

fn sorted(items: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = items.iter().map(|v| canon(v).to_string()).collect();
    out.sort();
    out
}

#[tokio::test]
async fn a_local_upload_planned_as_python_plans_it() {
    let c: Value = serde_json::from_str(CASES).unwrap();
    let wall = c["wall"].as_f64().unwrap();
    let mtime = c["mtime"].as_u64().unwrap();
    for case in c["plans"].as_array().unwrap() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let label = &case["label"];
        let brief = case.get("brief").and_then(Value::as_bool).unwrap_or(false);
        let files: Vec<Value> = match case.get("files") {
            Some(Value::Array(f)) => f.clone(),
            _ if brief => (0..1001).map(|i| json!({"name": format!("w{i:04}.mp4"), "size": 3, "row": 100 + i})).collect(),
            _ => c["two"].as_array().unwrap().clone(),
        };
        let conn = world(folder, case, &files, mtime, wall);
        let mut world_json = c["world"].clone();
        if let Some(me) = case.get("me") {
            world_json["me"] = me.clone();
        }
        let api = FakeTelegram::new(&world_json);
        let state = norm_text_back(case.get("given_state").unwrap_or(&json!({})), folder);
        let host =
            Host { case, files, hd: &c["hd"], wall, folder: folder.to_path_buf(), state, clock: Mutex::new(0.0), events: Mutex::new(Vec::new()), checks: Mutex::new(Vec::new()) };
        let (result, plan) = match plan_local_upload(&api, &conn, &host).await {
            Ok(p) => {
                let key = |v: &PathBuf| json!(v.to_string_lossy());
                let plan = json!({
                    "dest_id": p.dest_id, "resolution_filter": p.resolution_filter, "max_minutes": p.max_minutes, "orientation": p.orientation,
                    "include_subfolders": p.include_subfolders, "delete_local_after_delivery": p.delete_local_after_delivery,
                    "oversized_file_policy": p.oversized_file_policy, "split_upload": p.split_upload, "ffmpeg": p.ffmpeg, "ffprobe": p.ffprobe,
                    "failed": p.failed, "pending_delivery": p.pending_delivery, "manifest": p.manifest, "total": p.total, "state": p.state,
                    "uploaded": sorted_texts(p.uploaded.clone()), "uploaded_hashes": sorted_texts(p.uploaded_hashes.clone()),
                    "skipped_limit": sorted_texts(p.skipped_limit.clone()), "videos": p.videos.iter().map(key).collect::<Vec<_>>(),
                    "pending": p.pending.iter().map(key).collect::<Vec<_>>(), "automation_owned": p.automation_owned, "work_root": key(&p.work_root),
                });
                (json!({"ok": true}), if brief { json!({"total": p.total}) } else { plan })
            }
            Err(e) => (json!({"error": e.class, "text": e.text}), json!({})),
        };
        assert_eq!(norm(&result, folder), case["result"], "{label}: result");
        let mut events = host.events.into_inner().unwrap();
        let mut checks = host.checks.into_inner().unwrap();
        if brief {
            events.retain(|e| e[0] == "log");
            checks.clear();
        }
        let want = case["events"].as_array().unwrap();
        for (i, (e, w)) in events.iter().zip(want).enumerate() {
            assert_eq!(&norm(e, folder), w, "{label}: event {i}");
        }
        assert_eq!(events.len(), want.len(), "{label}: events");
        let checks: Vec<Value> = checks.iter().map(|v| norm(v, folder)).collect();
        assert_eq!(sorted(&checks), sorted(case["checks"].as_array().unwrap()), "{label}: checks");
        let plan = norm(&plan, folder);
        for (k, w) in case["plan"].as_object().unwrap() {
            assert_eq!(&plan[k], w, "{label}: plan {k}");
        }
        assert_eq!(plan.as_object().map_or(0, |m| m.len()), case["plan"].as_object().unwrap().len(), "{label}: plan");
        assert_eq!(json!(api.calls()), case["calls"], "{label}: calls");
    }
}
