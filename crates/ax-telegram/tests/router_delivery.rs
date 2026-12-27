//! Replays `router_delivery_cases.json` (recorded from Python by `tools/parity/gen_router_delivery_vectors.py`): the provider match laid
//! over caption values, and the contact-sheet choice and its retry against stand-ins for the thumbnail cache.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ax_telegram::organizer::{OrgFile, OrgMsg};
use ax_telegram::router_delivery::{
    caption_values_with_provider_match, select_manager_thumbnail, select_manager_thumbnail_with_retry, SheetBytes, SheetHost, SheetRequest, SHEET_KIND,
};
use ax_telegram::smart_router::RouterMsg;
use ax_telegram::thumbnail_capture::PyError;
use ax_telegram::vertical_archiver::DimsInput;
use serde_json::{json, Value};

const CASES: &str = include_str!("router_delivery_cases.json");

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

#[test]
fn provider_matches_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["matches"].as_array().unwrap() {
        let m = (!case["match"].is_null()).then_some(&case["match"]);
        match caption_values_with_provider_match(case["values"].as_object().unwrap(), m) {
            Ok(out) => assert_eq!(Value::Object(out), case["out"], "{case}"),
            Err((class, text)) => assert_eq!(json!([class, text]), case["error"], "{case}"),
        }
    }
}

struct Host {
    case: Value,
    jpeg: Vec<u8>,
    store: PathBuf,
    calls: RefCell<Vec<Value>>,
    queues: RefCell<BTreeMap<String, Vec<Value>>>,
}

impl Host {
    fn take(&self, k: &str) -> Value {
        match self.queues.borrow_mut().get_mut(k) {
            Some(q) => q.remove(0),
            None => self.case[k].clone(),
        }
    }
    fn blob(&self, name: &str) -> Vec<u8> {
        match name {
            "jpeg" => self.jpeg.clone(),
            "garbage" => b"not an image at all".to_vec(),
            "empty" => vec![],
            "rep" => vec![b'R'; 300],
            other => panic!("{other}"),
        }
    }
    fn file_of(&self, name: &str) -> PathBuf {
        let p = self.store.join(format!("{name}.bin"));
        std::fs::write(&p, self.blob(name)).unwrap();
        p
    }
    fn answer(&self, a: Value) -> Result<Value, PyError> {
        if let Some(rest) = a.as_str().and_then(|s| s.strip_prefix("error:")) {
            let (class, text) = rest.split_once(':').unwrap();
            return Err((class.rsplit('.').next().unwrap().into(), text.into()));
        }
        Ok(a)
    }
    fn sheet(&self, a: Value) -> Option<SheetBytes> {
        (!a.is_null()).then(|| (self.blob(a[0].as_str().unwrap()), a[1].as_str().map(str::to_string)))
    }
    fn call(&self, v: Value) {
        self.calls.borrow_mut().push(v);
    }
}

fn name(p: &Path) -> String {
    p.file_name().unwrap().to_string_lossy().into_owned()
}

impl SheetHost for Host {
    fn has_db(&self) -> bool {
        self.case["db"].as_bool().unwrap_or(true)
    }
    fn local_sheet_cached(&self, video: &Path) -> Result<Option<PathBuf>, PyError> {
        self.call(json!(["local_cached", name(video)]));
        let a = self.answer(self.take("local_cached"))?;
        Ok(a.as_str().map(|n| self.file_of(n)))
    }
    fn probe(&self, video: &Path) -> Result<Value, PyError> {
        self.call(json!(["probe", name(video)]));
        self.answer(self.case["probe"].clone())
    }
    fn ensure_local_sheet(&self, video: &Path, metadata: &Value, force: bool) -> Result<PathBuf, PyError> {
        self.call(json!(["ensure_local", name(video), metadata, force]));
        let a = self.answer(self.take("ensure_local"))?;
        Ok(self.file_of(a.as_str().unwrap()))
    }
    fn local_snapshot_path(&self, video: &Path) -> Result<PathBuf, PyError> {
        self.call(json!(["rep_path", name(video)]));
        let a = self.answer(self.case["rep_path"].clone())?;
        Ok(a.as_str().map(|n| self.file_of(n)).unwrap_or_else(|| self.store.join("missing.bin")))
    }
    fn saved_frames_sheet(&self, channel_id: i64, message_id: i64) -> Result<Option<SheetBytes>, PyError> {
        self.call(json!(["saved", channel_id, message_id]));
        let a = self.answer(self.take("saved"))?;
        Ok(self.sheet(a))
    }
    fn ensure_sheet(&self, channel_id: i64, message: &RouterMsg, force: bool) -> Result<Option<SheetBytes>, PyError> {
        self.call(json!(["ensure", channel_id, message.msg.id, message.msg.id, force]));
        let a = self.answer(self.take("ensure"))?;
        Ok(self.sheet(a))
    }
    fn verify_image(&self, path: &Path) -> bool {
        std::fs::read(path).unwrap() == self.jpeg
    }
    fn snapshot_cached(&self, channel_id: i64, message_id: i64) -> Result<Option<Vec<u8>>, PyError> {
        self.call(json!(["still", channel_id, message_id]));
        let a = self.answer(self.case["still"].clone())?;
        Ok(a.as_str().map(|n| self.blob(n)))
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
            document: Some(vec![]),
            file: Some(OrgFile { name: v["file"]["name"].as_str().map(str::to_string), mime: None }),
        },
        dims: DimsInput::default(),
        size: 0,
        date: None,
        file_duration: None,
    })
}

fn replay(case: &Value, jpeg: &[u8], retry: bool) {
    let label = case["label"].as_str().unwrap();
    let td = tempfile::tempdir().unwrap();
    let (store, out) = (td.path().join("store"), td.path().join("out"));
    std::fs::create_dir(&store).unwrap();
    std::fs::create_dir(&out).unwrap();
    let mut queues = BTreeMap::new();
    if retry {
        for k in ["saved", "ensure", "local_cached", "ensure_local"] {
            if let Some(q) = case[k].as_array() {
                queues.insert(k.to_string(), q.clone());
            }
        }
    }
    let host = Host { case: case.clone(), jpeg: jpeg.to_vec(), store, calls: RefCell::new(vec![]), queues: RefCell::new(queues) };
    let source = video(&case["video"]);
    let local = case["local"].as_str().map(|l| td.path().join(l));
    let r = SheetRequest {
        channel_id: -1001,
        source_video: source.as_ref(),
        generate_fallback: case["fallback"].as_bool().unwrap(),
        local_video_path: local.as_deref(),
        display_name: case["display"].as_str(),
        force_snapshot: case["force"].as_bool().unwrap_or(false),
    };
    let got = if retry { select_manager_thumbnail_with_retry(&host, &r, &out).map(Some) } else { select_manager_thumbnail(&host, &r, &out) };
    let result = match got {
        Ok(Some((data, path))) => json!({"data": hex(&data), "kind": SHEET_KIND, "path": name(&path), "thumb": null}),
        Ok(None) => json!({"data": null, "kind": null, "path": null, "thumb": null}),
        Err((class, text)) => json!({"error": [class, text]}),
    };
    let keys: Vec<&str> = if result.get("error").is_some() { vec!["error"] } else { vec!["data", "kind", "path", "thumb"] };
    for k in keys {
        assert_eq!(result[k], case[k], "{label}: {k}");
    }
    assert_eq!(Value::Array(host.calls.borrow().clone()), case["calls"], "{label}: calls");
    let mut files = serde_json::Map::new();
    let mut entries: Vec<_> = std::fs::read_dir(&out).unwrap().map(|e| e.unwrap().path()).collect();
    entries.sort();
    for p in entries {
        files.insert(name(&p), Value::String(hex(&std::fs::read(&p).unwrap())));
    }
    assert_eq!(Value::Object(files), case["files"], "{label}: files");
}

#[test]
fn contact_sheets_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let jpeg = unhex(all["jpeg"].as_str().unwrap());
    for case in all["sheets"].as_array().unwrap() {
        replay(case, &jpeg, false);
    }
    for case in all["retries"].as_array().unwrap() {
        replay(case, &jpeg, true);
    }
}
