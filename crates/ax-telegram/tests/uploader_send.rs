//! How the local uploader sends its planned videos, against what Python's `run` did after its plan
//! (`tools/parity/gen_uploader_send_vectors.py`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use ax_telegram::fake::FakeTelegram;
use ax_telegram::transfer_manager::TransferError;
use ax_telegram::uploader::*;
use ax_telegram::{Document, Message};
use serde_json::{json, Value};

mod upload_world;
use upload_world::*;

const CASES: &str = include_str!("uploader_send_cases.json");

fn text(p: &Path) -> Value {
    json!(p.to_string_lossy())
}

impl Host<'_> {
    /// Adds one to a counter of the stand-ins and answers it.
    fn tick(&self, name: &str, from: i64) -> i64 {
        let mut c = self.counters.lock().unwrap();
        let n = c.get(name).and_then(Value::as_i64).unwrap_or(from) + 1;
        c[name] = json!(n);
        n
    }

    fn named<'v>(&'v self, key: &str, video: &Path) -> Option<&'v Value> {
        self.case.get(key).and_then(|m| m.get(&*video.file_name().unwrap().to_string_lossy()))
    }

    fn listed(&self, key: &str, video: &Path) -> bool {
        let name = video.file_name().unwrap().to_string_lossy().into_owned();
        self.case.get(key).and_then(Value::as_array).is_some_and(|l| l.iter().any(|x| x == name.as_str()))
    }

    fn verified(&self, name: &str) -> Result<(bool, String), TransferError> {
        match self.case.get("verify").and_then(|v| v.get(name)) {
            Some(v) if v == "raise" => Err(TransferError::new("TimeoutError", "Telegram did not answer")),
            Some(v) => Ok((v[0].as_bool().unwrap(), v[1].as_str().unwrap().into())),
            None => Ok((true, "verified".into())),
        }
    }

    /// The send's next step for this file: its steps in turn, the last one again and again.
    fn step(&self, name: &str) -> Value {
        let mut c = self.counters.lock().unwrap();
        let steps = c.get(format!("steps:{name}")).cloned().or_else(|| self.case.get("send").and_then(|s| s.get(name)).cloned()).unwrap_or(json!([{}]));
        let mut steps = steps.as_array().unwrap().clone();
        let step = if steps.len() > 1 { steps.remove(0) } else { steps[0].clone() };
        c[format!("steps:{name}")] = json!(steps);
        step
    }
}

impl SendHost for Host<'_> {
    async fn checkpoint(&self) -> Result<(), TransferError> {
        let n = self.tick("checkpoints", 0);
        self.push(json!(["checkpoint", n]));
        if self.case.get("skip_at").and_then(Value::as_i64) == Some(n) {
            return Err(TransferError::new("JobSkipped", "skipped by the user"));
        }
        if self.case.get("cancel_at").and_then(Value::as_i64) == Some(n) {
            return Err(TransferError::new("JobCancelled", "cancelled by the user"));
        }
        Ok(())
    }

    fn requested(&self) -> Option<&'static str> {
        match self.case.get("requested").and_then(Value::as_str) {
            Some("cancel") => Some("Cancel"),
            Some("pause") => Some("Pause"),
            Some("skip") => Some("Skip"),
            _ => None,
        }
    }

    fn report_status(&self, completed: i64, total: i64, current_item: &str, operation: &str) {
        self.push(json!(["report", {"completed": completed, "total": total, "current_item": current_item, "operation": operation, "progress": true, "force": true}]));
    }

    fn activity_at(&self, message: &str, operation: &str, current_item: &str, level: &str, event: &str, details: Value) {
        self.push(json!(["activity", {"message": message, "operation": operation, "current_item": current_item, "event": event, "details": details, "level": level}]));
    }

    fn telemetry(&self, telemetry: Value, min_interval: f64) {
        self.push(json!(["telemetry", [telemetry, min_interval]]));
    }

    fn unique_name(&self) -> String {
        format!("{:012x}", self.tick("uuid", 0))
    }

    fn random_id(&self) -> i64 {
        self.tick("random", 5000)
    }

    async fn sleep(&self, seconds: i64) -> Result<(), TransferError> {
        self.push(json!(["sleep", seconds]));
        Ok(())
    }

    async fn lock_video(&self, identity: &str, video: &Path) -> Result<(), TransferError> {
        self.push(json!(["lock", [identity, text(video)]]));
        if self.flag("lock_fail") {
            return Err(TransferError::new("RuntimeError", "another lane holds this video"));
        }
        Ok(())
    }

    async fn unlock_video(&self, video: &Path) {
        self.push(json!(["unlock", text(video)]));
    }

    async fn optimize(
        &self,
        ffmpeg: &str,
        video: &Path,
        out_dir: &Path,
        limit: i64,
        ffprobe: Option<&str>,
        report: &(dyn Fn(&str) + Sync),
    ) -> Result<(PathBuf, Value), TransferError> {
        self.push(json!(["optimize", [ffmpeg, text(video), text(out_dir), limit, ffprobe]]));
        report(&format!("Compressing {}", video.file_name().unwrap().to_string_lossy()));
        match self.case.get("optimize_fail") {
            Some(Value::String(skip)) if skip == "skip" => return Err(TransferError::new("JobSkipped", "skipped by the user")),
            Some(Value::String(text)) => return Err(TransferError::new("RuntimeError", text.as_str())),
            Some(Value::Bool(true)) => return Err(TransferError::new("RuntimeError", "")),
            _ => {}
        }
        fs::create_dir_all(out_dir).unwrap();
        let out = out_dir.join(format!("{}-small.mp4", video.file_stem().unwrap().to_string_lossy()));
        fs::write(&out, b"sssssssss").unwrap();
        Ok((out, json!({"encoder": "libx264", "attempts": 2})))
    }

    async fn prepare_video(&self, src: &Path, ffmpeg: Option<&str>, ffprobe: Option<&str>, index: i64, total: i64, work_dir: &Path) -> Result<Option<PathBuf>, TransferError> {
        self.push(json!(["prepare_video", [text(src), ffmpeg, ffprobe, index, total, text(work_dir)]]));
        match self.named("prepare", src).and_then(Value::as_str) {
            Some("none") => Ok(None),
            Some("fail") => Err(TransferError::new("RuntimeError", "ffmpeg could not remux")),
            Some("remux") => {
                fs::create_dir_all(work_dir).unwrap();
                let out = work_dir.join(src.file_name().unwrap());
                fs::write(&out, vec![b'r'; 40]).unwrap();
                Ok(Some(out))
            }
            _ => Ok(Some(src.to_path_buf())),
        }
    }

    async fn delivery_assets(&self, video: &Path, source_oshash: Option<&str>, meta: &Value, display_filename: Option<&str>) -> Result<(PathBuf, PathBuf), TransferError> {
        self.push(json!(["assets", [text(video), source_oshash, meta, display_filename]]));
        if self.flag("assets_fail") {
            return Err(TransferError::new("RuntimeError", "frames could not be read"));
        }
        let stem = video.file_stem().unwrap().to_string_lossy().into_owned();
        let place = self.folder.join(if display_filename.is_none() { "snaps" } else { "delivery" });
        fs::create_dir_all(&place).unwrap();
        let rep = match display_filename {
            None if self.flag("other_snapshot") => place.join(format!("{stem}-other.jpg")),
            None => self.playback_snapshot_path(video),
            Some(_) => place.join(format!("{stem}-rep.jpg")),
        };
        let sheet = place.join(format!("{stem}-sheet.jpg"));
        fs::write(&rep, b"rep").unwrap();
        let recovering = display_filename.is_none() && self.state.get("pending_delivery").and_then(|p| p.get(&*video.to_string_lossy())).is_some();
        let recover_sheet = self.case.get("recover_sheet").and_then(Value::as_str);
        if recover_sheet == Some("empty") && recovering {
            fs::write(&sheet, b"").unwrap();
        } else if !((self.flag("no_sheet") && display_filename.is_some()) || (recover_sheet == Some("missing") && recovering)) {
            fs::write(&sheet, b"sheet").unwrap();
        }
        Ok((rep, sheet))
    }

    fn playback_snapshot_path(&self, video: &Path) -> PathBuf {
        self.folder.join("snaps").join(format!("{}.jpg", video.file_stem().unwrap().to_string_lossy()))
    }

    async fn send_video(&self, send: &VideoSend<'_>, progress: &(dyn Fn(i64, i64) + Sync), status: &(dyn Fn(&str, i64) + Sync)) -> Result<SentVideo, SendFailure> {
        let name = send.video.file_name().unwrap().to_string_lossy().into_owned();
        self.push(json!(["send_video", {"path": text(send.video), "sheet": text(send.contact_sheet), "caption": send.caption, "meta": send.meta,
                                         "file_name": send.file_name, "split_upload": send.split_upload, "message_random_id": send.message_random_id,
                                         "baseline_message_id": send.baseline_message_id}]));
        let step = self.step(&name);
        let size = fs::metadata(send.video).unwrap().len() as i64;
        for p in step.get("progress").and_then(Value::as_array).cloned().unwrap_or_else(|| vec![json!([0, size]), json!([size, size])]) {
            progress(p[0].as_i64().unwrap(), p[1].as_i64().unwrap());
        }
        for s in step.get("status").and_then(Value::as_array).cloned().unwrap_or_default() {
            status(s[0].as_str().unwrap(), s[1].as_i64().unwrap());
        }
        let then = step.get("then").and_then(Value::as_str).unwrap_or("ok").to_string();
        let sent = self.tick("sent", 0);
        let message = |id: i64| Message { id, peer: -1001000000010, text: String::new(), date: String::new(), document: None, photo: None, forwarded_from: None };
        match then.as_str() {
            "flood" => Err(SendFailure::FloodWait(5)),
            "fail" => Err(SendFailure::Other(TransferError::new("RuntimeError", "Telegram refused the upload"))),
            "limit" => Err(SendFailure::Other(TransferError::new("UploadLimitExceeded", format!("{name} is larger than this account may upload")))),
            "zero" => Ok(SentVideo { message: message(0), split: None }),
            "split" => Ok(SentVideo { message: message(700 + sent), split: Some(self.counters.lock().unwrap()["split"].clone()) }),
            "ok" => Ok(SentVideo { message: message(700 + sent), split: None }),
            cover => Err(SendFailure::Cover {
                message_id: cover.trim_start_matches("cover:").parse().unwrap(),
                error: TransferError::new("LocalVideoCoverError", "the cover could not be attached"),
            }),
        }
    }

    async fn publish_snapshot(&self, sheet: &Path, file_name: &str, random_id: i64, baseline: i64) -> Result<i64, TransferError> {
        self.push(json!(["publish", [text(sheet), file_name, random_id, baseline]]));
        let video = format!("{}.mp4", Path::new(file_name).file_stem().unwrap().to_string_lossy());
        let how = self.case.get("publish").and_then(|p| p.get(&video)).and_then(Value::as_str);
        if how == Some("fail") {
            return Err(TransferError::new("ConnectionError", "the connection dropped"));
        }
        if how == Some("cancel") {
            return Err(TransferError::new("JobCancelled", "cancelled by the user"));
        }
        let n = self.tick("published", 0);
        Ok(if how == Some("zero") { 0 } else { 800 + n })
    }

    async fn verify_delivery(&self, video_id: i64, thumb_id: i64, expected_name: &str) -> Result<(bool, String), TransferError> {
        self.push(json!(["verify_delivery", [video_id, thumb_id, expected_name]]));
        self.verified(expected_name)
    }

    async fn verify_split(&self, split: &Value) -> Result<(bool, String), TransferError> {
        self.push(json!(["verify_split", split]));
        self.verified(split["logical_filename"].as_str().unwrap())
    }

    async fn get_message(&self, message_id: i64) -> Result<Option<Message>, TransferError> {
        self.push(json!(["get_message", message_id]));
        let fallback = if self.flag("thumb_missing") { "missing" } else { "other" };
        let kind = self.case.get("messages").and_then(|m| m.get(message_id.to_string())).and_then(Value::as_str).unwrap_or(fallback);
        let video = Document { id: 1, access_hash: 0, file_reference: vec![], name: String::new(), mime: "video/mp4".into(), size: 0, video: None, cover: None };
        match kind {
            "raise" => Err(TransferError::new("ConnectionError", "Telegram is unreachable")),
            "missing" => Ok(None),
            kind => Ok(Some(Message {
                id: message_id,
                peer: -1001000000010,
                text: String::new(),
                date: String::new(),
                document: (kind == "video").then_some(video),
                photo: None,
                forwarded_from: None,
            })),
        }
    }

    async fn verify_pair(&self, video_id: i64, thumb_id: i64, expected_name: &str) -> Result<(bool, String), TransferError> {
        self.push(json!(["verify_pair", [video_id, thumb_id, expected_name, true]]));
        Ok(match self.case.get("pair").and_then(|p| p.get(expected_name)) {
            Some(v) => (v[0].as_bool().unwrap(), v[1].as_str().unwrap().into()),
            None => (true, "verified".into()),
        })
    }

    async fn ensure_cover(&self, message_id: i64, cover: &[u8]) -> Result<(), TransferError> {
        self.push(json!(["ensure_cover", [message_id, cover.len()]]));
        if self.flag("cover_fail") {
            return Err(TransferError::new("RuntimeError", "the cover could not be repaired"));
        }
        Ok(())
    }

    fn finalize_split_group(&self, group_id: &str, status: &str) -> Result<(), TransferError> {
        self.push(json!(["finalize_split_group", [group_id, status]]));
        Ok(())
    }

    async fn commit(&self, c: &LocalCommit<'_>) -> Result<Value, TransferError> {
        self.push(json!(["commit", {"destination": ax_telegram::bare(c.destination.peer), "destination_channel": c.destination_channel,
                                     "source_path": text(c.source_path), "upload_path": c.upload_path.map(text), "prepared_media_id": c.prepared_media_id,
                                     "source_message_id": c.source_message_id, "source_oshash": c.source_oshash, "video_id": c.video_id, "thumb_id": c.thumb_id,
                                     "video_meta": c.video_meta, "caption": c.caption, "manifest_entry": c.manifest_entry,
                                     "representative_path": c.representative_path.map(text), "destination_message": c.destination_message.map(|m| m.id),
                                     "split_delivery": c.split_delivery}]));
        if self.flag("commit_fail") {
            return Err(TransferError::new("KeyError", "'media_id'"));
        }
        Ok(json!({"delivery": {"id": 1}}))
    }

    async fn delete_source(&self, video: &Path) -> bool {
        self.push(json!(["delete", text(video)]));
        !self.listed("delete_fails", video)
    }

    fn cleanup_delivery_artifacts(&self, video: &Path) -> Result<(), TransferError> {
        self.push(json!(["cleanup_artifacts", text(video)]));
        if self.flag("cleanup_fail") {
            return Err(TransferError::new("PermissionError", "the sheet is in use"));
        }
        Ok(())
    }

    fn cleanup_generated_snapshots(&self, upload_video: &Path) -> Result<(), TransferError> {
        self.push(json!(["cleanup_snapshots", text(upload_video)]));
        Ok(())
    }
}

#[tokio::test]
async fn planned_videos_sent_as_python_sends_them() {
    let c: Value = serde_json::from_str(CASES).unwrap();
    let wall = c["wall"].as_f64().unwrap();
    let mtime = c["mtime"].as_u64().unwrap();
    for case in c["sends"].as_array().unwrap() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let label = &case["label"];
        let files: Vec<Value> = case.get("files").and_then(Value::as_array).cloned().unwrap_or_else(|| c["two"].as_array().unwrap().clone());
        let conn = world(folder, case, &files, mtime, wall);
        for name in case.get("snapshot_ready").and_then(Value::as_array).cloned().unwrap_or_default() {
            let stem = Path::new(name.as_str().unwrap()).file_stem().unwrap().to_string_lossy().into_owned();
            fs::create_dir_all(folder.join("snaps")).unwrap();
            fs::write(folder.join("snaps").join(format!("{stem}.jpg")), b"snap").unwrap();
        }
        let api = FakeTelegram::new(&c["world"]);
        let state = norm_text_back(case.get("given_state").unwrap_or(&json!({})), folder);
        let host = Host::new(case, files, &c["hd"], wall, folder, state);
        host.counters.lock().unwrap()["split"] = c["split"].clone();
        let mut plan = plan_local_upload(&api, &conn, &host).await.unwrap_or_else(|e| panic!("{label}: {e:?}"));
        host.sending.store(true, Ordering::SeqCst);
        host.events.lock().unwrap().clear();
        for name in case.get("vanish").and_then(Value::as_array).cloned().unwrap_or_default() {
            fs::remove_file(folder.join(name.as_str().unwrap())).unwrap();
        }
        if let Some(limit) = case.get("limit").and_then(Value::as_i64) {
            plan.policy.safe_limit_bytes = limit;
        }
        let result = match send_planned_uploads(&api, &host, &mut plan).await {
            Ok(()) => json!({"ok": true}),
            Err(e) => json!({"error": e.class, "text": e.text}),
        };
        assert_eq!(norm(&result, folder), case["result"], "{label}: result");
        let events = host.events.into_inner().unwrap();
        let want = case["events"].as_array().unwrap();
        for (i, (e, w)) in events.iter().zip(want).enumerate() {
            assert_eq!(&norm(e, folder), w, "{label}: event {i}");
        }
        assert_eq!(events.len(), want.len(), "{label}: events");
        assert_eq!(json!(api.calls()), case["calls"], "{label}: calls");
    }
}
