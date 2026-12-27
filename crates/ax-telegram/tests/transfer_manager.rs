//! Replays `transfer_manager_cases.json`, recorded from Python's transfer manager (`engines/transfer_manager.py`) by
//! `tools/parity/gen_transfer_manager_vectors.py`: `transfer_source`, `run`'s routing, and `deliver_prepared_local_media` on the
//! Rust fake with the same stand-ins for the asset preparation, the video's send and the stores, compared event by event.

mod winpath;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use winpath::*;

use ax_telegram::delivery_pipeline::{upload_thumbnail_document, Delivered};
use ax_telegram::fake::FakeTelegram;
use ax_telegram::part_upload::{ProgressFn, StatusFn};
use ax_telegram::send_retry::Pause;
use ax_telegram::split_send::{SplitDelivery, UploadedSplitPart};
use ax_telegram::transfer_manager::*;
use ax_telegram::{Message, TelegramApi};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const CASES: &str = include_str!("transfer_manager_cases.json");
const DST: i64 = -1001000000010;

fn cases() -> Value {
    serde_json::from_str(CASES).unwrap()
}

fn failure(spec: &Value) -> TransferError {
    TransferError::new(spec[0].as_str().unwrap(), spec[1].as_str().unwrap())
}

fn fails(case: &Value, name: &str) -> Result<(), TransferError> {
    match case["fail"].get(name) {
        Some(spec) => Err(failure(spec)),
        None => Ok(()),
    }
}

fn got(result: Result<Value, TransferError>) -> Value {
    match result {
        Ok(v) => json!({"ok": v}),
        Err(e) => json!({"error": e.class, "text": e.text}),
    }
}

#[test]
fn each_source_read_as_python_reads_it() {
    let c = cases();
    for case in c["sources"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        assert_eq!(got(transfer_source(&case["job"]).map(|s| json!(s))), case["result"], "{label}");
    }
}

struct Job<'a> {
    case: &'a Value,
    events: Mutex<Vec<Value>>,
}

impl Job<'_> {
    fn push(&self, e: Value) {
        self.events.lock().unwrap().push(e);
    }
}

impl TransferJob for Job<'_> {
    fn log(&self, message: &str, level: &str, event: &str, details: Option<Value>) {
        self.push(json!(["log", {"message": message, "level": level, "event": event, "details": details}]));
    }

    fn report_counts(&self, completed: i64, total: i64, progress: Option<f64>, current_item: &str, operation: &str) {
        let mut kw = json!({"completed": completed, "total": total, "current_item": current_item, "operation": operation, "force": true});
        if let Some(p) = progress {
            kw["progress"] = json!(p);
        }
        self.push(json!(["report", kw]));
    }

    fn update_job_detail(&self, detail: &str) -> Result<(), TransferError> {
        fails(self.case, "update_job")?;
        self.push(json!(["update_job", detail]));
        Ok(())
    }

    fn home(&self) -> PathBuf {
        PathBuf::from("/home/tester")
    }

    async fn run_workflow(&self, workflow: Workflow) -> Result<Value, TransferError> {
        self.push(json!(["workflow", workflow.name()]));
        fails(self.case, workflow.name())?;
        Ok(json!({"ran": workflow.name()}))
    }

    async fn resolve_destination(&self, value: &Value) -> Result<Destination, TransferError> {
        self.push(json!(["resolve_destination", value]));
        fails(self.case, "resolve_destination")?;
        Ok(Destination { peer: DST, title: Some("Library".into()), username: None })
    }

    async fn deliver(&self, d: &PreparedDelivery<'_>) -> Result<(i64, i64), TransferError> {
        self.push(json!(["deliver", {
            "destination": d.destination.peer, "video_path": unix(&d.video_path.to_string_lossy()),
            "snapshot_path": unix(&d.snapshot_path.to_string_lossy()), "caption": d.caption, "video_meta": d.video_meta, "file_name": d.file_name,
            "source_channel": d.source_channel, "source_message_id": d.source_message_id, "source_media_id": d.source_media_id,
            "identity_key": d.identity_key, "action": d.action, "split_upload": d.split_upload, "oversized_file_policy": d.oversized_file_policy,
        }]));
        fails(self.case, "deliver")?;
        Ok((40, 45))
    }
}

fn unix(s: &str) -> String {
    s.replace('\\', "/")
}

#[test]
fn each_job_routed_as_python_routes_it() {
    let c = cases();
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    for case in c["runs"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let job = Job { case, events: Mutex::default() };
        let result = rt.block_on(run(&job, &case["job"]));
        assert_eq!(got(result), case["result"], "{label}: result");
        assert_eq!(json!(*job.events.lock().unwrap()), case["events"], "{label}: events");
    }
}

/// The generator's clock: a quarter second at each reading, the case's jumps, and the send's ticks.
struct Clock {
    t: f64,
    n: u64,
}

struct Host<'a> {
    case: &'a Value,
    api: &'a FakeTelegram,
    folder: PathBuf,
    events: Mutex<Vec<Value>>,
    clock: Mutex<Clock>,
    stored: Mutex<String>,
}

struct NoPause;

impl Pause for NoPause {
    async fn sleep(&self, _seconds: f64) {}
}

impl Host<'_> {
    fn push(&self, e: Value) {
        self.events.lock().unwrap().push(e);
    }

    fn tick(&self, seconds: f64) {
        self.clock.lock().unwrap().t += seconds;
    }

    fn fail(&self, name: &str) -> Result<(), TransferError> {
        fails(self.case, name)
    }

    fn path(&self, p: &Path) -> String {
        unix(&p.to_string_lossy())
    }
}

impl TransferHost for Host<'_> {
    fn connected(&self) -> bool {
        self.case["connected"].as_bool().unwrap_or(true)
    }

    fn monotonic(&self) -> f64 {
        let mut c = self.clock.lock().unwrap();
        c.n += 1;
        let jump = self.case["jump"].get(c.n.to_string()).and_then(Value::as_f64).unwrap_or(0.0);
        c.t += 0.25 + jump;
        c.t
    }

    fn job_detail(&self) -> Value {
        if self.fail("get_job").is_err() {
            return json!({});
        }
        serde_json::from_str::<Value>(&self.stored.lock().unwrap()).ok().filter(Value::is_object).unwrap_or(json!({}))
    }

    async fn save_job_detail(&self, detail: &str) -> Result<(), TransferError> {
        self.fail("update_job")?;
        self.push(json!(["update_job", detail]));
        *self.stored.lock().unwrap() = detail.to_string();
        Ok(())
    }

    fn activity(&self, message: &str, operation: &str, current_item: &str, event: &str, details: Value) {
        self.push(json!(["activity", {"message": message, "operation": operation, "current_item": current_item, "event": event, "details": details}]));
    }

    fn report(&self, current_item: &str, operation: &str, force: bool) {
        self.push(json!(["report", {"current_item": current_item, "operation": operation, "force": force}]));
    }

    fn log(&self, message: &str, level: &str, event: Option<&str>, job: bool, details: Option<Value>) {
        self.push(json!(["log", {"message": message, "level": level, "event": event, "job": job, "details": details}]));
    }

    fn heartbeat(&self, progress: bool, reason: &str, metadata: Value) {
        self.push(json!(["heartbeat", {"progress": progress, "reason": reason, "metadata": metadata}]));
    }

    async fn checkpoint(&self) -> Result<(), TransferError> {
        self.push(json!(["checkpoint"]));
        self.fail("checkpoint")
    }

    async fn prepare_assets(&self, video: &Path, meta: &Value) -> Result<(PathBuf, PathBuf), TransferError> {
        self.push(json!(["prepare", {"video": self.path(video), "meta": meta}]));
        self.fail("prepare")?;
        let (still, sheet) = (self.folder.join("still.jpg"), self.folder.join("sheet.jpg"));
        if self.case["still"].as_bool().unwrap_or(true) {
            std::fs::write(&still, vec![b's'; 700]).unwrap();
        }
        if self.case["sheet"].as_bool().unwrap_or(true) {
            std::fs::write(&sheet, vec![b'c'; 900]).unwrap();
        }
        Ok((still, sheet))
    }

    async fn send_video(&self, d: &PreparedDelivery<'_>, contact_sheet: &Path, progress: &ProgressFn<'_>, status: &StatusFn<'_>) -> Result<Delivered, TransferError> {
        self.push(json!(["send_video", {
            "video": self.path(d.video_path), "sheet": self.path(contact_sheet), "caption": d.caption, "meta": d.video_meta,
            "file_name": d.file_name, "split_upload": d.split_upload, "policy": d.oversized_file_policy,
        }]));
        let c = cases();
        let steps = self.case.get("upload").unwrap_or(&c["up"]);
        for step in steps.as_array().unwrap() {
            match step[0].as_str().unwrap() {
                "progress" => progress(step[1].as_i64().unwrap(), step[2].as_i64().unwrap()),
                "status" => status(step[1].as_str().unwrap(), step[2].as_i64().unwrap()),
                _ => self.tick(step[1].as_f64().unwrap()),
            }
        }
        let sent = self.case.get("sent").cloned().unwrap_or(json!({"video": 40}));
        if let Some(e) = sent.get("error") {
            return Err(failure(e));
        }
        if sent["no_id"].as_bool() == Some(true) {
            return Ok(Delivered::Video(Message { id: 0, peer: DST, text: String::new(), date: String::new(), document: None, photo: None, forwarded_from: None }));
        }
        if let Some(ids) = sent.get("split") {
            let ids: Vec<i64> = ids.as_array().unwrap().iter().map(|v| v.as_i64().unwrap()).collect();
            let found: Vec<Message> = self.api.messages(DST, &ids).await?.into_iter().map(Option::unwrap).collect();
            let parts: Vec<UploadedSplitPart> = found
                .iter()
                .enumerate()
                .map(|(i, m)| {
                    let doc = m.document.as_ref().unwrap();
                    UploadedSplitPart {
                        part_index: i as i64 + 1,
                        message_id: m.id,
                        logical_filename: "Movie One.mp4".into(),
                        telegram_filename: doc.name.clone(),
                        size_bytes: doc.size,
                    }
                })
                .collect();
            let total_size = parts.iter().map(|p| p.size_bytes).sum();
            return Ok(Delivered::Split(SplitDelivery {
                primary_message: found[0].clone(),
                parts,
                group_id: "group-1".into(),
                logical_filename: "Movie One.mp4".into(),
                total_size,
                mime_type: "video/mp4".into(),
            }));
        }
        let id = sent["video"].as_i64().unwrap();
        Ok(Delivered::Video(self.api.messages(DST, &[id]).await?.remove(0).unwrap()))
    }

    async fn publish_snapshot(&self, destination: &Destination, contact_sheet: &Path, file_name: &str) -> Result<Message, TransferError> {
        upload_thumbnail_document(self.api, &NoPause, destination.peer, contact_sheet, Some(file_name))
            .await
            .map_err(|e| TransferError::new("RuntimeError", e.to_string()))
    }

    fn finalize_split_group(&self, group_id: &str, status: &str) -> Result<(), TransferError> {
        self.push(json!(["finalize_split_group", [group_id, status]]));
        self.fail("finalize_split_group")
    }

    fn store_thumb(&self, channel: &str, video_id: i64, thumb_id: i64, image: &[u8]) -> Result<(), TransferError> {
        self.fail("store_thumb")?;
        let hash: String = Sha256::digest(image).iter().map(|b| format!("{b:02x}")).collect();
        self.push(json!(["store_thumb", {"channel": channel, "video": video_id, "thumb": thumb_id, "image": {"len": image.len(), "sha256": &hash[..16]}}]));
        Ok(())
    }

    fn store_split_group(&self, group: &Value) -> Result<(), TransferError> {
        self.fail("store_split_group")?;
        self.push(json!(["store_split_group", group]));
        Ok(())
    }

    fn record_verified_delivery(&self, delivery: &Value) -> Result<Value, TransferError> {
        let mut shown = delivery.clone();
        shown["file_path"] = json!(unix(delivery["file_path"].as_str().unwrap()));
        self.push(json!(["record_verified_delivery", shown]));
        self.fail("record_verified_delivery")?;
        Ok(self.case.get("ledger").cloned().unwrap_or(json!({"library_media_id": 77})))
    }

    async fn register_playback_assets(&self, registration: &Value, message: Option<&Message>) -> Result<(), TransferError> {
        let mut shown = registration.clone();
        shown["file_path"] = json!(unix(registration["file_path"].as_str().unwrap()));
        shown["message"] = json!(message.map(|m| m.id));
        self.push(json!(["register_playback_assets", shown]));
        self.fail("register_playback_assets")
    }

    async fn sync_caption(&self, media_id: i64) -> Result<(), TransferError> {
        self.push(json!(["sync_caption", media_id]));
        self.fail("sync_caption")
    }

    fn register_known_message(&self, channel: &str, message_id: i64, record: &Value, media_id: Option<i64>, thumb_id: i64) -> Result<(), TransferError> {
        self.fail("register_known_message")?;
        self.push(json!(["register_known_message", {"channel": channel, "message_id": message_id, "record": record, "media_id": media_id, "thumb": thumb_id}]));
        Ok(())
    }

    fn mark_prepared(&self, channel: &str, message_id: i64, prepared: &Value, oshash: &str, phash: &str) -> Result<(), TransferError> {
        self.fail("mark_prepared")?;
        self.push(json!(["mark_prepared", {"channel": channel, "message_id": message_id, "prepared": prepared, "oshash": oshash, "phash": phash}]));
        Ok(())
    }

    fn remember_channel(&self, channel: &str, title: &str, username: &str) -> Result<(), TransferError> {
        self.fail("remember_channel")?;
        self.push(json!(["remember_channel", [channel, title, username]]));
        Ok(())
    }

    fn advance_high_water(&self, channel: &str, message_id: i64, status: &str) -> Result<(), TransferError> {
        self.fail("advance_high_water")?;
        self.push(json!(["advance_high_water", [channel, message_id, status]]));
        Ok(())
    }

    fn cleanup_artifacts(&self, video: &Path) -> Result<(), TransferError> {
        self.push(json!(["cleanup", self.path(video)]));
        self.fail("cleanup")
    }
}

/// Paths in the case's folder as `<folder>`, separators as `/`; the Rust fake's connection error worded as Python's.
fn norm(v: &Value, folder: &str) -> Value {
    match v {
        Value::String(s) => {
            // the folder as written, in Python's repr and with `/` (the events' paths are written with `/` already)
            let s = posix(s, &[(folder, "<folder>")]).replace('\\', "/");
            json!(s.replace("Connection to Telegram failed: Connection to Telegram failed", "Connection to Telegram failed"))
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| norm(x, folder)).collect()),
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (k.clone(), norm(x, folder))).collect()),
        other => other.clone(),
    }
}

#[test]
fn each_delivery_made_as_python_makes_it() {
    let c = cases();
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    for case in c["deliveries"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let mut world = c["world"].clone();
        world["faults"] = case.get("faults").cloned().unwrap_or(json!([]));
        let api = FakeTelegram::new(&world);
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().to_path_buf();
        let video = folder.join("Movie One.mp4");
        if case["source"].as_bool().unwrap_or(true) {
            std::fs::write(&video, vec![b'v'; 4000]).unwrap();
        }
        // the job's detail as Python stored it (the recording sorts the case's keys; the text keeps their order)
        let stored = case["initial"].as_str().unwrap().to_string();
        let host = Host { case, api: &api, folder: folder.clone(), events: Mutex::default(), clock: Mutex::new(Clock { t: 1000.0, n: 0 }), stored: Mutex::new(stored) };
        let destination = Destination {
            peer: DST,
            title: match case.get("title") {
                None => Some("Library".into()),
                Some(v) => v.as_str().map(str::to_string),
            },
            username: case["username"].as_str().map(str::to_string),
        };
        let meta = case.get("meta").cloned().unwrap_or(c["meta"].clone());
        let given = folder.join("given.jpg");
        let delivery = PreparedDelivery {
            destination: &destination,
            video_path: &video,
            snapshot_path: &given,
            caption: case["caption"].as_str().unwrap_or("<b>Movie</b>"),
            video_meta: &meta,
            file_name: case["file_name"].as_str().unwrap_or("Movie One.mp4"),
            source_channel: case["source_channel"].as_str().unwrap_or("local"),
            source_message_id: case["source_message_id"].as_i64().unwrap_or(0),
            source_media_id: case["source_media_id"].as_i64(),
            identity_key: case["identity_key"].as_str().unwrap_or(""),
            action: case["action"].as_str().unwrap_or("TRANSFER"),
            split_upload: case["split_upload"].as_bool().unwrap_or(false),
            oversized_file_policy: case["policy"].as_str(),
        };
        let result = rt.block_on(deliver_prepared_local_media(&api, &host, &delivery)).map(|(v, t)| json!([v, t]));
        let shown = folder.to_string_lossy().into_owned();
        assert_eq!(norm(&got(result), &shown), case["result"], "{label}: result");
        let events = norm(&json!(*host.events.lock().unwrap()), &shown);
        let want = case["events"].as_array().unwrap();
        for (i, (g, w)) in events.as_array().unwrap().iter().zip(want).enumerate() {
            assert_eq!(g, w, "{label}: event {i}");
        }
        assert_eq!(events.as_array().unwrap().len(), want.len(), "{label}: events");
        assert_eq!(norm(&json!(*host.stored.lock().unwrap()), &shown), case["stored"], "{label}: stored detail");
        assert_eq!(json!(api.calls()), case["calls"], "{label}: calls");
        assert_eq!(host.clock.lock().unwrap().n, case["clock_reads"].as_u64().unwrap(), "{label}: clock readings");
    }
}

#[test]
fn a_message_recorded_as_python_records_it() {
    let c = cases();
    let api = FakeTelegram::new(&c["world"]);
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    let m = rt.block_on(api.messages(DST, &[40])).unwrap().remove(0).unwrap();
    let record = make_record(&m).unwrap();
    let delivered = c["deliveries"][0]["events"].as_array().unwrap().iter().find(|e| e[0] == "register_known_message").unwrap();
    let mut want = delivered[1]["record"].clone();
    let map = want.as_object_mut().unwrap();
    map.remove("oshash");
    map.remove("phash");
    assert_eq!(record, want);
    let note = rt.block_on(api.messages(DST, &[30])).unwrap().remove(0).unwrap();
    assert_eq!(make_record(&note), None);
}
