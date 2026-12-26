//! Replays `router_prepare_cases.json` (recorded from Python by `tools/parity/gen_router_prepare_vectors.py`): the destination's
//! representative still, the two captions and the clean-up after a verified send, against stand-ins for the app.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use ax_config::pyfmt::py_repr_str;
use ax_telegram::duplicate_finder::Chan;
use ax_telegram::organizer::{OrgFile, OrgMsg};
use ax_telegram::router_prepare::{
    cleanup_verified_delivery_artifacts, prepare_manager_video_delivery, prepare_transfer_catalogue_caption, store_delivery_representative_snapshot, PrepareHost, StillRequest,
};
use ax_telegram::smart_router::RouterMsg;
use ax_telegram::thumbnail_capture::PyError;
use ax_telegram::vertical_archiver::DimsInput;
use serde_json::{json, Map, Value};

const CASES: &str = include_str!("router_prepare_cases.json");

fn blob(name: &str) -> Vec<u8> {
    let (c, n) = match name {
        "big" => (b'B', 300),
        "small" => (b'S', 10),
        "local" => (b'L', 300),
        "cached" => (b'C', 20),
        "empty" => (b' ', 0),
        other => panic!("{other}"),
    };
    vec![c; n]
}

fn raise(a: &Value) -> Result<Value, PyError> {
    if let Some(rest) = a.as_str().and_then(|s| s.strip_prefix("error:")) {
        let (class, text) = rest.split_once(':').unwrap();
        let text = if class == "KeyError" { py_repr_str(text) } else { text.to_string() };
        return Err((class.into(), text));
    }
    Ok(a.clone())
}

/// Keys in order at every level, as Python's `json.dumps(sort_keys=True)` writes them.
fn sorted(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            Value::Object(keys.into_iter().map(|k| (k.clone(), sorted(&m[k]))).collect())
        }
        Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

struct Host {
    case: Value,
    dir: PathBuf,
    calls: RefCell<Vec<Value>>,
}

impl Host {
    fn call(&self, v: Value) {
        self.calls.borrow_mut().push(v);
    }
    fn get(&self, k: &str) -> Result<Value, PyError> {
        raise(&self.case[k])
    }
    fn file_of(&self, name: &str) -> PathBuf {
        let p = self.dir.join(format!("{name}.bin"));
        std::fs::write(&p, blob(name)).unwrap();
        p
    }
}

fn name(p: &Path) -> String {
    p.file_name().unwrap().to_string_lossy().into_owned()
}

impl PrepareHost for Host {
    fn has_db(&self) -> bool {
        self.case["db"].as_bool().unwrap_or(true)
    }
    fn peer_id(&self, entity: &Chan) -> Result<String, PyError> {
        self.call(json!(["peer", entity.id]));
        let a = self.case["peers"].get(entity.id.to_string()).cloned().unwrap_or_else(|| json!(entity.id.to_string()));
        Ok(raise(&a)?.as_str().unwrap().to_string())
    }
    fn local_snapshot_path(&self, video: &Path) -> Result<PathBuf, PyError> {
        self.call(json!(["rep_path", name(video)]));
        Ok(self.get("rep_path")?.as_str().map(|n| self.file_of(n)).unwrap_or_else(|| self.dir.join("missing.bin")))
    }
    fn snapshot_cached(&self, channel_id: i64, message_id: i64) -> Result<Option<Vec<u8>>, PyError> {
        self.call(json!(["still", channel_id, message_id]));
        Ok(self.get("still")?.as_str().map(blob))
    }
    fn store_thumb(&self, destination: &str, video_id: i64, thumb_id: Option<i64>, data: &[u8]) -> Result<(), PyError> {
        self.call(json!(["store", destination, video_id, thumb_id, String::from_utf8_lossy(data), ["image/jpeg", 0, 0, "playback-snapshot", false]]));
        self.get("store").map(drop)
    }
    fn copy_frames_local(&self, destination: &str, video_id: i64, video: &Path) -> Result<(), PyError> {
        self.call(json!(["frames_local", destination, video_id, name(video)]));
        self.get("frames_local").map(drop)
    }
    fn media_row(&self, channel: &str, message_id: i64) -> Result<Option<Map<String, Value>>, PyError> {
        self.call(json!(["row", channel, message_id]));
        Ok(self.get("row")?.as_object().cloned())
    }
    fn copy_frames_source(&self, destination: &str, video_id: i64, row: &Map<String, Value>) -> Result<(), PyError> {
        self.call(json!(["frames_source", destination, video_id, row]));
        self.get("frames_source").map(drop)
    }
    fn log_warn(&self, text: &str) -> Result<(), PyError> {
        self.call(json!(["log", text, "WARN"]));
        self.get("log").map(drop)
    }
    fn stored_oshash(&self, channel: &str, message_id: i64) -> Result<Option<Value>, PyError> {
        self.call(json!(["stored", channel, message_id]));
        let a = self.get("stored")?;
        Ok((!a.is_null()).then(|| a["oshash"].clone()))
    }
    fn oshash_file(&self, video: &Path) -> Result<String, PyError> {
        self.call(json!(["oshash_file", name(video)]));
        Ok(self.get("oshash_file")?.as_str().unwrap().into())
    }
    fn oshash_telegram(&self, message: &RouterMsg) -> Result<String, PyError> {
        self.call(json!(["oshash_tg", message.msg.id]));
        Ok(self.get("oshash_tg")?.as_str().unwrap().into())
    }
    fn save_oshash(&self, oshash: &str, channel: &str, message_id: i64) -> Result<(), PyError> {
        self.call(json!(["save", oshash, channel, message_id]));
        self.get("save").map(drop)
    }
    fn identify(&self, channel_id: i64, message_id: i64, filename: &str, oshash: Option<&str>) -> Result<Value, PyError> {
        self.call(json!(["identify", channel_id, message_id, filename, oshash]));
        self.get("identify")
    }
    fn video_fields(&self, channel_id: i64, message_id: i64, _message: &RouterMsg) -> Result<Map<String, Value>, PyError> {
        self.call(json!(["fields", channel_id, message_id]));
        let a = self.case.get("fields").cloned().unwrap_or_else(|| json!({"title": "T"}));
        Ok(raise(&a)?.as_object().unwrap().clone())
    }
    fn render_caption(&self, values: &Map<String, Value>) -> Result<String, PyError> {
        self.call(json!(["render", 1024]));
        self.get("render")?;
        Ok(format!("CAP:{}", serde_json::to_string(&sorted(&Value::Object(values.clone()))).unwrap()))
    }
    fn cleanup_telegram_sheet(&self, channel_id: i64, message_id: i64) -> Result<(), PyError> {
        self.call(json!(["cleanup_sheet", channel_id, message_id]));
        self.get("cleanup_sheet").map(drop)
    }
    fn cleanup_local_snapshot_set(&self, video: &Path) -> Result<(), PyError> {
        self.call(json!(["cleanup_set", name(video)]));
        self.get("cleanup_set").map(drop)
    }
    fn cleanup_local_artifacts(&self, video: &Path) -> Result<(), PyError> {
        self.call(json!(["cleanup_local", name(video)]));
        self.get("cleanup_local").map(drop)
    }
    fn print(&self, line: &str) {
        self.call(json!(["print", line]));
    }
}

fn video(v: &Value) -> Option<RouterMsg> {
    (!v.is_null()).then(|| RouterMsg {
        msg: OrgMsg {
            id: v["id"].as_i64().unwrap(),
            video: true,
            photo: false,
            document: None,
            file: v["file"].as_object().map(|f| OrgFile { name: f["name"].as_str().map(str::to_string), mime: None }),
        },
        dims: DimsInput::default(),
        size: 0,
        date: None,
        file_duration: None,
    })
}

fn chan(v: &Value) -> Option<Chan> {
    v.as_i64().map(|id| Chan { id, title: None, username: None })
}

fn check(case: &Value, host: &Host, got: Result<Value, PyError>) {
    let label = case["label"].as_str().unwrap();
    match got {
        Ok(v) => {
            assert!(case.get("error").is_none(), "{label}: Python failed with {}", case["error"]);
            assert_eq!(v, case["result"], "{label}");
        }
        Err((class, text)) => assert_eq!(json!([class, text]), case["error"], "{label}"),
    }
    assert_eq!(Value::Array(host.calls.borrow().clone()), case["calls"], "{label}: calls");
}

fn host(case: &Value) -> (Host, tempfile::TempDir) {
    let td = tempfile::tempdir().unwrap();
    (Host { case: case.clone(), dir: td.path().to_path_buf(), calls: RefCell::new(vec![]) }, td)
}

#[test]
fn stills_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["stills"].as_array().unwrap() {
        let (h, td) = host(case);
        let sheet = case["sheet"].as_str().map(|s| {
            let p = td.path().join("Clip_contact-sheet.jpg");
            std::fs::write(&p, b"GRID").unwrap();
            if s != "none" {
                std::fs::write(td.path().join("Clip_representative.jpg"), blob(s)).unwrap();
            }
            p
        });
        let local = case["local"].as_str().map(|l| td.path().join(l));
        let (dest, source, v) = (chan(&case["dest"]).unwrap(), chan(&case["source"]), video(&case["video"]));
        let r = StillRequest {
            destination: &dest,
            destination_video_id: case["video_id"].as_i64().unwrap(),
            destination_thumb_id: case["thumb_id"].as_i64().unwrap_or(0),
            source: source.as_ref(),
            source_video: v.as_ref(),
            generated_sheet: sheet.as_deref(),
            local_video_path: local.as_deref(),
        };
        let got = store_delivery_representative_snapshot(&h, &r).map(Value::Bool);
        check(case, &h, got);
    }
}

#[test]
fn captions_and_cleanups_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["transfers"].as_array().unwrap() {
        let (h, _td) = host(case);
        let source = chan(case.get("source").unwrap_or(&json!(-1))).unwrap();
        let v = video(case.get("video").unwrap_or(&json!({"id": 5, "file": {"name": "Clip.mp4"}}))).unwrap();
        let got = prepare_transfer_catalogue_caption(&h, &source, &v).map(Value::String);
        check(case, &h, got);
    }
    for case in all["preps"].as_array().unwrap() {
        let (h, td) = host(case);
        let source = chan(case.get("source").unwrap_or(&json!(-1))).unwrap();
        let v = video(case.get("video").unwrap_or(&json!({"id": 5, "file": {"name": "Clip.mp4"}}))).unwrap();
        let local = case["local"].as_str().map(|l| td.path().join(l));
        let got = prepare_manager_video_delivery(&h, &source, &v, local.as_deref()).map(Value::String);
        check(case, &h, got);
    }
    for case in all["cleans"].as_array().unwrap() {
        let (h, td) = host(case);
        let local = case["local"].as_str().map(|l| td.path().join(l));
        let (source, v) = (chan(&case["source"]), video(&case["video"]));
        cleanup_verified_delivery_artifacts(&h, source.as_ref(), v.as_ref(), local.as_deref(), case["temporary"].as_bool().unwrap_or(false));
        check(case, &h, Ok(Value::Null));
    }
}
