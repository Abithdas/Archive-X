//! Replays `router_native_cases.json` (recorded from Python by `tools/parity/gen_router_native_vectors.py`): the move of a natively
//! streamable video, step by step, with the state entry at each save and where each failure stops it.

use std::cell::{Cell, RefCell};
use std::path::Path;

use ax_config::pyfmt::py_repr_str;
use ax_telegram::duplicate_finder::Chan;
use ax_telegram::organizer::{OrgFile, OrgMsg};
use ax_telegram::router_native::{process_native_pair, NativeHost, Sheet};
use ax_telegram::smart_router::RouterMsg;
use ax_telegram::thumbnail_capture::PyError;
use ax_telegram::vertical_archiver::DimsInput;
use serde_json::{json, Map, Value};

const CASES: &str = include_str!("router_native_cases.json");

fn raise(a: &Value) -> Result<Value, PyError> {
    if let Some(rest) = a.as_str().and_then(|s| s.strip_prefix("error:")) {
        let (class, text) = rest.split_once(':').unwrap();
        let text = if class == "KeyError" { py_repr_str(text) } else { text.to_string() };
        return Err((class.into(), text));
    }
    Ok(a.clone())
}

struct Host {
    case: Value,
    calls: RefCell<Vec<Value>>,
    saves: Cell<u64>,
}

impl Host {
    fn call(&self, v: Value) {
        self.calls.borrow_mut().push(v);
    }
    fn answer(&self, k: &str, default: Value) -> Result<Value, PyError> {
        raise(self.case.get(k).unwrap_or(&default))
    }
}

fn message(v: &Value) -> Option<RouterMsg> {
    (!v.is_null()).then(|| RouterMsg {
        msg: OrgMsg { id: v["id"].as_i64().unwrap(), video: true, photo: false, document: None, file: Some(OrgFile { name: v["name"].as_str().map(str::to_string), mime: None }) },
        dims: DimsInput::default(),
        size: 0,
        date: None,
        file_duration: None,
    })
}

fn chan(v: &Value) -> Chan {
    Chan { id: v["id"].as_i64().unwrap(), title: v["title"].as_str().map(str::to_string), username: v["username"].as_str().map(str::to_string) }
}

impl NativeHost for Host {
    fn get_source_video(&self, source: &Chan, message_id: i64) -> Result<Option<RouterMsg>, PyError> {
        self.call(json!(["get", source.id, message_id]));
        Ok(message(&self.answer("get", json!({"id": 5, "name": "Clip.mp4"}))?))
    }
    fn catalogue_caption(&self, source: &Chan, video: &RouterMsg) -> Result<String, PyError> {
        self.call(json!(["caption", source.id, video.msg.id]));
        Ok(self.answer("caption", json!("CAP"))?.as_str().unwrap().into())
    }
    fn contact_sheet(&self, source: &Chan, video: &RouterMsg, tempdir: &Path, explicit: &Value, timeout: i64, label: &str) -> Result<Sheet, PyError> {
        self.call(json!(["watchdog", timeout, label]));
        let prefixed = tempdir.is_dir() && tempdir.file_name().unwrap().to_string_lossy().starts_with("tg_router_");
        self.call(json!(["sheet", source.id, video.msg.id, explicit, true, false, prefixed]));
        let a = self.answer("sheet", json!({"data": "GRID", "kind": "playback-contact-sheet-36", "path": "Clip_contact-sheet.jpg"}))?;
        Ok(Sheet { data: a["data"].as_str().unwrap().as_bytes().to_vec(), kind: a["kind"].as_str().unwrap().into(), path: a["path"].as_str().map(|p| tempdir.join(p)) })
    }
    fn lock_destination(&self, destination: &Chan) {
        self.call(json!(["lock", destination.id]));
    }
    fn unlock_destination(&self, destination: &Chan) {
        self.call(json!(["unlock", destination.id]));
    }
    fn send_video_with_cover(&self, destination: &Chan, video: &RouterMsg, cover: &[u8], caption: &str) -> Result<i64, PyError> {
        self.call(json!(["send", destination.id, video.msg.id, String::from_utf8_lossy(cover), caption]));
        Ok(self.answer("send", json!(50))?.as_i64().unwrap())
    }
    fn delete_destination_messages(&self, destination: &Chan, ids: &[i64]) -> Result<(), PyError> {
        self.call(json!(["delete_dest", destination.id, ids]));
        self.answer("delete_dest", Value::Null).map(drop)
    }
    fn upload_thumbnail(&self, destination: &Chan, cover: &[u8], video_name: &str) -> Result<i64, PyError> {
        self.call(json!(["upload", destination.id, String::from_utf8_lossy(cover), video_name]));
        Ok(self.answer("upload", json!(51))?.as_i64().unwrap_or(0))
    }
    fn verify_pair(&self, destination: &Chan, video_id: &Value, thumb_id: &Value, video_name: &str, source: &RouterMsg, adjacent: bool) -> Result<(bool, String), PyError> {
        self.call(json!(["verify", destination.id, video_id, thumb_id, video_name, "VIDEO", source.msg.id, adjacent]));
        let a = self.answer("verify", json!([true, "video + thumbnail pair verified"]))?;
        Ok((a[0].as_bool().unwrap(), a[1].as_str().unwrap().into()))
    }
    fn resolve_source_thumbnail(&self, source: &Chan, video: &RouterMsg, known: Option<i64>) -> Result<Option<i64>, PyError> {
        self.call(json!(["resolve", source.id, video.msg.id, known]));
        let a = self.answer("resolve", Value::Null)?;
        Ok(a.as_i64().or_else(|| a.as_str().map(|s| s.parse().unwrap())))
    }
    fn store_still(&self, destination: &Chan, video_id: &Value, thumb_id: &Value, source: &Chan, video: &RouterMsg, sheet: Option<&Path>) -> Result<bool, PyError> {
        let sheet = sheet.map(|p| p.file_name().unwrap().to_string_lossy().into_owned());
        self.call(json!(["store", destination.id, video_id, thumb_id, source.id, video.msg.id, sheet]));
        Ok(self.answer("store", json!(true))?.as_bool().unwrap())
    }
    fn cleanup(&self, source: &Chan, video: &RouterMsg) {
        self.call(json!(["cleanup", source.id, video.msg.id]));
    }
    fn delete_source(&self, source: &Chan, ids: &[i64]) -> Result<(), PyError> {
        self.call(json!(["delete_source", source.id, ids]));
        self.answer("delete_source", Value::Null).map(drop)
    }
    fn mark_thumbnail_deleted(&self, source: &Chan, message_id: i64) -> Result<(), PyError> {
        self.call(json!(["mark", source.id, message_id]));
        self.answer("mark", Value::Null).map(drop)
    }
    fn save_state(&self, entry: &Map<String, Value>) -> Result<(), PyError> {
        self.saves.set(self.saves.get() + 1);
        self.call(json!(["save", entry]));
        if self.case["fail_save"].as_u64() == Some(self.saves.get()) {
            return Err(("OSError".into(), "disk full".into()));
        }
        Ok(())
    }
    fn print(&self, line: &str) {
        self.call(json!(["print", line]));
    }
}

#[test]
fn native_moves_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let source = chan(&all["source"]);
    for case in all["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let host = Host { case: case.clone(), calls: RefCell::new(vec![]), saves: Cell::new(0) };
        let destination = chan(case.get("dest").unwrap_or(&all["destination"]));
        let record = case.get("record").cloned().unwrap_or_else(|| json!({"message_id": 5}));
        let mut entry = case.get("entry").and_then(Value::as_object).cloned().unwrap_or_default();
        let got = process_native_pair(&host, &source, &destination, record.as_object().unwrap(), &mut entry);
        assert_eq!(got.err().map(|(c, t)| json!([c, t])).unwrap_or(Value::Null), case["error"], "{label}");
        assert_eq!(Value::Array(host.calls.borrow().clone()), case["calls"], "{label}: calls");
        assert_eq!(Value::Object(entry), case["final"], "{label}: final entry");
    }
}
