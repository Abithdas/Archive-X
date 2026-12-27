//! The commit of a verified local upload against what Python's `_commit_verified_local_delivery` did
//! (`tools/parity/gen_uploader_commit_vectors.py`).

mod winpath;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};
use winpath::*;

use ax_db::rusqlite::{params, Connection};
use ax_telegram::fake::FakeTelegram;
use ax_telegram::transfer_manager::{Destination, TransferError};
use ax_telegram::uploader::*;
use ax_telegram::{Message, TelegramApi};
use serde_json::{json, Value};

const CASES: &str = include_str!("uploader_commit_cases.json");
const DST: i64 = -1001000000010;
const OSHASH: &str = "clip-one-oshash";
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
    channels: Mutex<Vec<Value>>,
    state: Value,
    events: Mutex<Vec<Value>>,
}

impl Host<'_> {
    fn push(&self, e: Value) {
        self.events.lock().unwrap().push(e);
    }

    fn failing(&self, name: &str) -> Result<(), TransferError> {
        if self.case.get("fail").and_then(Value::as_array).is_some_and(|f| f.iter().any(|x| x == name)) {
            return Err(TransferError::new("RuntimeError", format!("{name} failed")));
        }
        Ok(())
    }
}

impl ReadyHost for Host<'_> {
    fn frames_dir(&self, video: &Path) -> PathBuf {
        video.parent().unwrap().join("frames").join(video.file_name().unwrap())
    }

    fn frame_quality(&self, frames: &Path) -> Result<Value, TransferError> {
        self.push(json!(["frame_quality", frames.to_string_lossy()]));
        Ok(self.case.get("quality").cloned().unwrap_or(json!({"ready": true, "frame_count": 36, "corrupt_frames": []})))
    }

    fn ensure_resource_tables(&self) -> Result<(), TransferError> {
        self.push(json!(["ensure"]));
        Ok(())
    }

    fn log(&self, message: &str, level: &str) {
        self.push(json!(["log", [message, level]]));
    }
}

impl CommitHost for Host<'_> {
    fn load_state(&self) -> Value {
        self.state.clone()
    }

    async fn prepare_assets(&self, source: &Path, oshash: Option<&str>, meta: &Value) -> Result<PathBuf, TransferError> {
        self.push(json!(["prepare_assets", [source.to_string_lossy(), oshash, meta]]));
        let made = self.folder.join("made.jpg");
        fs::write(&made, b"made still").unwrap();
        Ok(made)
    }

    async fn build_caption(&self, source: &Path, meta: &Value, oshash: Option<&str>, media_id: i64) -> Result<String, TransferError> {
        self.push(json!(["build_caption", [source.to_string_lossy(), meta, oshash, media_id]]));
        Ok("<i>Built</i>".into())
    }

    fn store_thumb(&self, channel: &str, video_id: i64, thumb_id: i64, image: &[u8]) -> Result<(), TransferError> {
        self.push(json!(["store_thumb", [channel, video_id, thumb_id, String::from_utf8_lossy(image)]]));
        Ok(())
    }

    fn store_split_group(&self, group: &Value) -> Result<(), TransferError> {
        self.push(json!(["store_split_group", group]));
        Ok(())
    }

    fn record_verified_delivery(&self, delivery: &Value) -> Result<Value, TransferError> {
        self.failing("record_verified_delivery")?;
        self.push(json!(["record_verified_delivery", delivery]));
        Ok(self.case.get("ledger").cloned().unwrap_or(json!({"library_media_id": 77})))
    }

    fn carry_identity(&self, source: &Path, media_id: i64) -> Result<(), TransferError> {
        self.failing("carry_identity")?;
        self.push(json!(["carry_identity", [source.to_string_lossy(), media_id]]));
        Ok(())
    }

    async fn register_playback_assets(&self, registration: &Value, message: Option<&Message>) -> Result<(), TransferError> {
        self.failing("register_playback_assets")?;
        self.push(json!(["register_playback_assets", [registration, message.map(|m| m.id)]]));
        Ok(())
    }

    fn register_known_message(&self, channel: &str, message_id: i64, record: &Value, media_id: Option<i64>, thumb_id: i64) -> Result<(), TransferError> {
        self.failing("register_known_message")?;
        self.push(json!(["register_known_message", [channel, message_id, record, media_id, thumb_id]]));
        Ok(())
    }

    fn mark_prepared(&self, channel: &str, message_id: i64, prepared: &Value, oshash: &str, phash: &str) -> Result<(), TransferError> {
        self.push(json!(["mark_prepared", [channel, message_id, prepared, oshash, phash]]));
        Ok(())
    }

    fn remember_channel(&self, channel: &str, title: &str, username: &str) -> Result<(), TransferError> {
        let mut rows = self.channels.lock().unwrap();
        if !rows.iter().any(|r| r[0] == channel) {
            rows.push(json!([channel, title, username]));
        }
        Ok(())
    }

    fn advance_high_water(&self, channel: &str, message_id: i64, status: &str) -> Result<(), TransferError> {
        self.failing("advance_high_water")?;
        self.push(json!(["advance_high_water", [channel, message_id, status]]));
        Ok(())
    }

    async fn sync_caption(&self, media_id: i64) -> Result<Value, TransferError> {
        self.push(json!(["sync_caption", media_id]));
        Ok(self.case.get("caption_sync").cloned().unwrap_or(json!({"status": "synced", "ok": true})))
    }

    fn activity(&self, message: &str, operation: &str, current_item: &str, level: &str, event: &str, details: Value) {
        self.push(json!(["activity", {"message": message, "operation": operation, "current_item": current_item, "level": level, "event": event,
                                      "details": details, "progress": true}]));
    }

    fn finalize_split_group(&self, group_id: &str, status: &str) -> Result<(), TransferError> {
        self.failing("finalize_split_group")?;
        self.push(json!(["finalize_split_group", [group_id, status]]));
        Ok(())
    }
}

/// The case's database and files, as the generator makes them.
fn world(folder: &Path, case: &Value) -> (Connection, PathBuf) {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE media(id INTEGER PRIMARY KEY, source_channel TEXT, source_message_id INTEGER, filename TEXT, size INTEGER, oshash TEXT, identity_key TEXT);
         CREATE TABLE resource_state(media_id INTEGER PRIMARY KEY, catalogue_state TEXT, snapshot_state TEXT);
         CREATE TABLE asset_registry(id INTEGER PRIMARY KEY, media_id INTEGER, asset_type TEXT, state TEXT, path TEXT, updated_at TEXT);",
    )
    .unwrap();
    let source = folder.join("Clip One.mp4");
    fs::create_dir(folder.join("sub")).unwrap();
    if case.get("file") != Some(&Value::Null) {
        fs::write(&source, vec![b'v'; case.get("file").and_then(Value::as_u64).unwrap_or(5) as usize]).unwrap();
        let at = UNIX_EPOCH + Duration::from_nanos(MTIME_NS);
        fs::File::options().write(true).open(&source).unwrap().set_modified(at).unwrap();
    }
    let row_message = match case.get("row_message") {
        Some(v) => v.as_i64(),
        None => Some(local_message_id(OSHASH)),
    };
    conn.execute("INSERT INTO media VALUES(7,'local_upload',?,'Clip One.mp4',5,?,?)", params![row_message, OSHASH, format!("os-{OSHASH}")])
        .unwrap();
    conn.execute("INSERT INTO media(id,source_channel,source_message_id,filename,size) VALUES(8,?,40,'Clip One.ts',5000)", [DST.to_string()])
        .unwrap();
    conn.execute("INSERT INTO resource_state VALUES(7,'COMPLETE','READY')", []).unwrap();
    let rep = folder.join("rep.jpg");
    fs::write(&rep, b"rrr").unwrap();
    conn.execute(
        "INSERT INTO asset_registry(media_id,asset_type,state,path,updated_at) VALUES(7,'PLAYBACK_REPRESENTATIVE','READY',?,'2026-01-02')",
        [rep.to_string_lossy()],
    )
    .unwrap();
    (conn, source)
}

#[tokio::test]
async fn a_verified_upload_committed_as_python_commits_it() {
    let c: Value = serde_json::from_str(CASES).unwrap();
    for case in c["commits"].as_array().unwrap() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let label = &case["label"];
        let (conn, source) = world(folder, case);
        let state_text = case.get("state").map_or("{}".to_string(), |s| s.to_string());
        let state: Value = serde_json::from_str(&state_text.replace("<folder>/Clip One.mp4", &source.to_string_lossy().replace('\\', "\\\\"))).unwrap();
        let representative = match case.get("representative") {
            Some(Value::Null) => None,
            Some(v) if v == "empty" => {
                let p = folder.join("empty.jpg");
                fs::write(&p, b"").unwrap();
                Some(p)
            }
            _ => Some(folder.join("rep.jpg")),
        };
        let upload = case.get("upload").map(|size| {
            let p = folder.join("Clip One_upload.mp4");
            if let Some(n) = size.as_u64() {
                fs::write(&p, vec![b'u'; n as usize]).unwrap();
            }
            p
        });
        let api = FakeTelegram::new(&c["world"]);
        let given: Option<Message> = match case.get("given_message").and_then(Value::as_i64) {
            Some(id) => FakeTelegram::new(&c["world"]).messages(DST, &[id]).await.unwrap().into_iter().next().flatten(),
            None => None,
        };
        let title = match case.get("title") {
            Some(Value::Null) => None,
            _ => Some("Library".to_string()),
        };
        let destination = Destination { peer: DST, title, username: case.get("username").and_then(Value::as_str).map(str::to_string) };
        let meta = case.get("meta").cloned().unwrap_or(json!({"duration": 30.0, "width": 1920, "height": 1080, "fps": 25.0, "bitrate": 4000000,
                                                              "video_codec": "h264", "audio_codec": "aac", "video_phash": "ab12"}));
        let manifest = case.get("manifest").filter(|m| !m.is_null()).cloned();
        let split = case.get("split").cloned();
        let host = Host { case, folder: folder.to_path_buf(), channels: Mutex::new(Vec::new()), state, events: Mutex::new(Vec::new()) };
        let commit = LocalCommit {
            destination: &destination,
            destination_channel: &DST.to_string(),
            source_path: &source,
            upload_path: upload.as_deref(),
            prepared_media_id: case.get("prepared_media_id").and_then(Value::as_i64).unwrap_or(7),
            source_message_id: case.get("source_message_id").and_then(Value::as_i64).unwrap_or(0),
            source_oshash: case.get("oshash").and_then(Value::as_str).unwrap_or(OSHASH),
            video_id: case.get("video_id").and_then(Value::as_i64).unwrap_or(40),
            thumb_id: 41,
            video_meta: &meta,
            caption: case.get("caption").and_then(Value::as_str).unwrap_or("<b>Clip</b>"),
            manifest_entry: manifest.as_ref(),
            representative_path: representative.as_deref(),
            destination_message: given.as_ref(),
            split_delivery: split.as_ref(),
        };
        let got = match commit_verified_local_delivery(&api, &conn, &host, &commit).await {
            Ok(v) => json!({"ok": v}),
            Err(e) => json!({"error": e.class, "text": e.text}),
        };
        assert_eq!(norm(&got, folder), case["result"], "{label}: result");
        let channels = json!(host.channels.lock().unwrap().clone());
        let events = host.events.into_inner().unwrap();
        let want = case["events"].as_array().unwrap();
        for (i, (e, w)) in events.iter().zip(want).enumerate() {
            assert_eq!(&norm(e, folder), w, "{label}: event {i}");
        }
        assert_eq!(events.len(), want.len(), "{label}: events");
        let rows = |sql: &str| -> Value {
            let mut stmt = conn.prepare(sql).unwrap();
            let n = stmt.column_count();
            let out: Vec<Value> = stmt
                .query_map([], |r| {
                    Ok(json!((0..n)
                        .map(|i| match r.get_ref(i).unwrap() {
                            ax_db::rusqlite::types::ValueRef::Integer(v) => json!(v),
                            ax_db::rusqlite::types::ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
                            _ => Value::Null,
                        })
                        .collect::<Vec<_>>()))
                })
                .unwrap()
                .map(Result::unwrap)
                .collect();
            json!(out)
        };
        assert_eq!(rows("SELECT id,filename FROM media ORDER BY id"), case["media"], "{label}: media");
        assert_eq!(channels, case["channels"], "{label}: channels");
        assert_eq!(json!(api.calls()), case["calls"], "{label}: calls");
    }
}
