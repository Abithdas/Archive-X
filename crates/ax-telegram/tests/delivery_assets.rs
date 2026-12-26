//! Replays `delivery_assets_cases.json`, recorded from Python's `prepare_local_delivery_assets` and
//! `register_verified_playback_assets` by `tools/parity/gen_delivery_assets_vectors.py`, with an [`AssetHost`] that answers as the
//! generator's stand-ins do, the Rust fake Telegram, and the tables of Python's `Database()`.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ax_db::rusqlite::{types::ValueRef, Connection};
use ax_telegram::delivery_assets::*;
use ax_telegram::fake::FakeTelegram;
use ax_telegram::{Message, TelegramApi};
use serde_json::{json, Value};

const CASES: &str = include_str!("delivery_assets_cases.json");
const DST: i64 = -1001000000011;

fn content(size: usize) -> Vec<u8> {
    (0..size).map(|i| ((i * 13 + 1) & 0xFF) as u8).collect()
}

/// Every text with the case's folder in it, as the generator keeps it.
fn norm(v: Value, folder: &Path) -> Value {
    let f = folder.to_string_lossy().to_string();
    match v {
        Value::String(s) => Value::String(s.replace(&f, "<folder>").replace('\\', "/")),
        Value::Array(a) => Value::Array(a.into_iter().map(|x| norm(x, folder)).collect()),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, x)| (k, norm(x, folder))).collect()),
        other => other,
    }
}

struct Host<'a> {
    case: &'a Value,
    folder: PathBuf,
    good: &'a Value,
    stage: &'a Value,
    clock: f64,
    now: String,
    calls: Mutex<Vec<Value>>,
    activity: Mutex<Vec<Value>>,
    logs: Mutex<Vec<Value>>,
}

impl Host<'_> {
    fn call(&self, v: Value) {
        self.calls.lock().unwrap().push(v);
    }

    fn raising(&self, key: &str) -> Result<(), AssetError> {
        if self.case[key] == "raise" {
            return Err(AssetError::new("OSError", format!("{key} failed")));
        }
        Ok(())
    }

    fn flag(&self, key: &str) -> bool {
        self.case[key].as_bool().unwrap_or(true)
    }
}

fn path(p: &Path) -> Value {
    json!(p.to_string_lossy())
}

impl AssetHost for Host<'_> {
    async fn ensure_assets(&self, video: &Path, oshash: Option<&str>, meta: &Value, force: bool, ctx: bool) -> Result<PathBuf, AssetError> {
        self.call(json!(["ensure_assets", path(video), oshash, meta, force, ctx]));
        self.raising("still")?;
        let p = self.folder.join("rep.jpg");
        if !self.case.get("still").is_some_and(Value::is_null) {
            std::fs::write(&p, content(self.case["still"].as_u64().unwrap_or(1500) as usize)).unwrap();
        }
        Ok(p)
    }

    async fn ensure_contact_sheet(&self, video: &Path, oshash: Option<&str>, meta: &Value, force: bool, ctx: bool, display: Option<&str>) -> Result<PathBuf, AssetError> {
        self.call(json!(["ensure_contact_sheet", path(video), oshash, meta, force, ctx, display]));
        let p = self.folder.join("sheet.jpg");
        std::fs::write(&p, content(self.case["sheet"].as_u64().unwrap_or(2500) as usize)).unwrap();
        Ok(p)
    }

    fn frames_dir(&self, _video: &Path) -> PathBuf {
        self.folder.join("frames")
    }

    fn frame_quality(&self, frames: &Path) -> Result<Value, AssetError> {
        self.call(json!(["frame_quality", path(frames)]));
        self.raising("quality")?;
        Ok(self.case.get("quality").unwrap_or(self.good).clone())
    }

    fn save_frame_validation(&self, frames: &Path, quality: &Value) -> Result<bool, AssetError> {
        self.call(json!(["save_frame_validation", path(frames), quality]));
        Ok(self.flag("receipt"))
    }

    fn build_grid_sprite(&self, frames: &Path) -> Result<bool, AssetError> {
        self.call(json!(["build_grid_sprite", path(frames)]));
        Ok(self.flag("sprite"))
    }

    fn oshash_file(&self, p: &Path) -> Result<String, AssetError> {
        self.call(json!(["oshash_file", path(p)]));
        self.raising("hash")?;
        Ok("up-hash".into())
    }

    fn phash(&self, frames: &Path, duration: f64) -> Result<String, AssetError> {
        self.call(json!(["phash", path(frames), duration]));
        Ok(match self.case.get("phash") {
            Some(Value::Null) => String::new(),
            Some(v) => v.as_str().unwrap().into(),
            None => "up-ph".into(),
        })
    }

    fn prepare_index(&self, p: &Path) -> Result<Value, AssetError> {
        self.call(json!(["prepare_index", path(p)]));
        self.raising("stage")?;
        Ok(if self.case.get("stage").is_some_and(Value::is_null) { Value::Null } else { self.stage.clone() })
    }

    fn cache_dir(&self) -> PathBuf {
        self.folder.join("cache")
    }

    fn update_location(&self, channel: i64, message_id: i64, message: &Message) -> Result<bool, AssetError> {
        self.call(json!(["update_location", channel, message_id, message.id]));
        self.raising("location")?;
        if let Some(told) = self.case["location"].as_array() {
            let n = self.calls.lock().unwrap().iter().filter(|c| c[0] == "update_location").count();
            return Ok(told[n - 1].as_bool().unwrap());
        }
        Ok(self.flag("location"))
    }

    fn copy_index(&self, src_channel: i64, src_message: i64, dst_channel: i64, dst_message: i64, size: i64) -> Result<bool, AssetError> {
        self.call(json!(["copy_index", src_channel, src_message, dst_channel, dst_message, size]));
        self.raising("copy")?;
        Ok(self.flag("copy"))
    }

    fn remove_stage(&self, p: &Path) -> Result<(), AssetError> {
        self.call(json!(["remove_stage", path(p)]));
        self.raising("remove")
    }

    fn persist_index(&self, channel: i64, message_id: i64, p: &Path, message: &Message) -> Result<bool, AssetError> {
        self.call(json!(["persist_index", channel, message_id, path(p), message.id]));
        self.raising("persist")?;
        Ok(self.flag("persist"))
    }

    fn log(&self, message: &str, level: &str) {
        self.logs.lock().unwrap().push(json!([message, level]));
    }

    fn activity(&self, message: &str, operation: &str, current_item: &str, event: &str, details: Value) {
        self.activity.lock().unwrap().push(json!([message, operation, current_item, event, details]));
    }

    fn now_iso(&self) -> String {
        self.now.clone()
    }

    fn now(&self) -> f64 {
        self.clock
    }
}

fn host<'a>(c: &'a Value, case: &'a Value, folder: &Path) -> Host<'a> {
    Host {
        case,
        folder: folder.to_path_buf(),
        good: &c["good"],
        stage: &c["stage"],
        clock: c["clock"].as_f64().unwrap(),
        now: c["now"].as_str().unwrap().into(),
        calls: Mutex::default(),
        activity: Mutex::default(),
        logs: Mutex::default(),
    }
}

fn resolved(p: &Path) -> String {
    let text = std::fs::canonicalize(p).unwrap().to_string_lossy().to_string();
    text.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(text)
}

fn mtime_ns(p: &Path) -> i64 {
    std::fs::metadata(p).unwrap().modified().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as i64
}

#[test]
fn the_manifest_is_named_as_python_names_it() {
    let c: Value = serde_json::from_str(CASES).unwrap();
    for n in c["names"].as_array().unwrap() {
        let mtime = n["mtime_ns"].as_i64().unwrap() as i128;
        let name = format!("{}.json", manifest_key(n["resolved"].as_str().unwrap(), n["size"].as_u64().unwrap(), mtime));
        assert_eq!(name, n["name"].as_str().unwrap(), "{n}");
    }
}

#[test]
fn each_delivery_prepared_as_python_prepares_it() {
    let c: Value = serde_json::from_str(CASES).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    for case in c["prepares"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let video = folder.join(case["name"].as_str().unwrap_or("movie.mp4"));
        if !case.get("source").is_some_and(Value::is_null) {
            std::fs::write(&video, content(case["source"].as_u64().unwrap_or(c["size"].as_u64().unwrap()) as usize)).unwrap();
        }
        let h = host(&c, case, folder);
        let meta = case.get("meta").unwrap_or(&c["meta"]);
        let ctx = case["ctx"].as_bool().unwrap_or(false);
        let force = case["force"].as_bool().unwrap_or(false);
        let got = rt.block_on(prepare_local_delivery_assets(&h, &video, case["oshash"].as_str(), meta, force, ctx, case["display"].as_str()));
        let result = match got {
            Ok((rep, sheet)) => json!({"ok": [path(&rep), path(&sheet)]}),
            Err(e) => json!({"error": e.class, "text": e.text}),
        };
        assert_eq!(norm(result, folder), case["result"], "{label}");
        assert_eq!(norm(json!(*h.calls.lock().unwrap()), folder), case["calls"], "{label}: calls");
        assert_eq!(norm(json!(*h.activity.lock().unwrap()), folder), case["activity"], "{label}: activity");
        assert_eq!(norm(json!(*h.logs.lock().unwrap()), folder), case["logs"], "{label}: log");
        let root = folder.join("cache").join("prepared_delivery_assets");
        let mut written = Vec::new();
        if root.is_dir() {
            for entry in std::fs::read_dir(&root).unwrap() {
                let file = entry.unwrap().path();
                assert_eq!(Some(file.clone()), manifest_path(&root, &video), "{label}: where the manifest is");
                let mut m: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
                if m["mtime_ns"].as_i64() == Some(mtime_ns(&video)) {
                    m["mtime_ns"] = json!("<mtime>");
                }
                if m["path"].as_str() == Some(resolved(&video).as_str()) {
                    m["path"] = json!("<path>");
                }
                written.push(m);
            }
        }
        assert_eq!(norm(json!(written), folder), case["manifests"], "{label}: manifests");
    }
}

fn dump(conn: &Connection) -> Value {
    let rows = |sql: &str| -> Vec<Value> {
        let mut stmt = conn.prepare(sql).unwrap();
        let n = stmt.column_count();
        stmt.query_map([], |r| {
            Ok(Value::Array(
                (0..n)
                    .map(|i| match r.get_ref(i).unwrap() {
                        ValueRef::Null => Value::Null,
                        ValueRef::Integer(v) => json!(v),
                        ValueRef::Real(v) => json!(v),
                        ValueRef::Text(t) | ValueRef::Blob(t) => json!(String::from_utf8_lossy(t)),
                    })
                    .collect(),
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    };
    json!({
        "media": rows("SELECT id,source_channel,source_message_id,uploaded_oshash,uploaded_probe_json,video_phash,oshash,updated_at FROM media ORDER BY id"),
        "resource_state": rows("SELECT media_id,catalogue_state,fingerprint_state,last_reason,updated_at FROM resource_state ORDER BY media_id"),
    })
}

#[test]
fn each_delivery_registered_as_python_registers_it() {
    let c: Value = serde_json::from_str(CASES).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    for case in c["registers"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let video = folder.join("movie.mp4");
        std::fs::write(&video, content(case["file_size"].as_u64().unwrap_or(c["size"].as_u64().unwrap()) as usize)).unwrap();
        let mut world = c["world"].clone();
        world["faults"] = case.get("faults").cloned().unwrap_or(json!([]));
        let api = FakeTelegram::new(&world);
        let root = folder.join("cache").join("prepared_delivery_assets");
        let manifest = match case.get("manifest") {
            None | Some(Value::Null) => None,
            Some(given) => {
                std::fs::create_dir_all(&root).unwrap();
                let at = manifest_path(&root, &video).unwrap();
                let text = match given {
                    Value::Object(o) => {
                        let mut m = serde_json::Map::new();
                        for (k, v) in o {
                            let v = match v.as_str() {
                                Some("<path>") => json!(resolved(&video)),
                                Some("<size>") => json!(c["size"]),
                                Some("<mtime>") => json!(mtime_ns(&video)),
                                _ => v.clone(),
                            };
                            m.insert(k.clone(), v);
                        }
                        Value::Object(m).to_string()
                    }
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                std::fs::write(&at, text).unwrap();
                Some(at)
            }
        };
        let conn = Connection::open_in_memory().unwrap();
        for sql in c["schema"].as_array().unwrap().iter().chain(c["rows"].as_array().unwrap()) {
            conn.execute_batch(sql.as_str().unwrap()).unwrap();
        }
        let conn = Mutex::new(conn);
        let h = host(&c, case, folder);
        let given = match &case["given"] {
            Value::Bool(true) => Some(25),
            Value::Number(n) => n.as_i64(),
            _ => None,
        };
        let given = given.map(|id| rt.block_on(api.messages(DST, &[id])).unwrap().into_iter().next().flatten().unwrap());
        if given.is_some() {
            api.reset_calls();
        }
        let file = match case.get("file") {
            Some(Value::Null) => None,
            Some(Value::String(s)) if s == "absent" => Some(folder.join("absent.mp4")),
            _ => Some(video.clone()),
        };
        let source = case.get("source").cloned().unwrap_or(json!(["", 0]));
        let meta = case.get("meta").unwrap_or(&c["meta"]);
        let destination = match case.get("destination") {
            Some(Value::Null) => None,
            Some(v) => v.as_i64(),
            None => Some(DST),
        };
        let r = Registration {
            destination,
            destination_channel: case["channel"].as_str().unwrap_or(""),
            destination_message_id: case["message"].as_i64().unwrap_or(25),
            source_channel: source[0].as_str().unwrap(),
            source_message_id: source[1].as_i64().unwrap(),
            file_path: file.as_deref(),
            video_meta: meta,
            destination_message: given.as_ref(),
        };
        let client = case["client"].as_bool().unwrap_or(true).then_some(&api);
        let result = rt.block_on(register_verified_playback_assets(client, &h, &conn, &r));
        assert_eq!(result, case["result"], "{label}");
        assert_eq!(norm(json!(*h.calls.lock().unwrap()), folder), case["calls"], "{label}: calls");
        assert_eq!(norm(json!(*h.logs.lock().unwrap()), folder), case["logs"], "{label}: log");
        assert_eq!(serde_json::to_value(api.calls()).unwrap(), case["calls_telegram"], "{label}: Telegram calls");
        assert_eq!(json!(manifest.map(|m| m.exists())), case["manifest_left"], "{label}: manifest left");
        assert_eq!(dump(&conn.lock().unwrap()), case["tables"], "{label}: tables");
    }
}
