//! Replays `router_verify_cases.json` (recorded from Python by `tools/parity/gen_router_verify_vectors.py`): media signatures, pair
//! checks, the destination read, the delete confirmation and the thumbnail copy with its FloodWaits.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use ax_telegram::duplicate_finder::Chan;
use ax_telegram::organizer::{OrgFile, OrgMsg};
use ax_telegram::router_verify::{
    copy_thumbnail_as_document, delete_source_after_verify, verify_destination_pair, verify_pair_messages, video_signature, VerifyHost, VerifyOptions,
};
use ax_telegram::smart_router::RouterMsg;
use ax_telegram::thumbnail_capture::PyError;
use ax_telegram::vertical_archiver::{DimsInput, RawAttr, SendError};
use serde_json::{json, Value};

const CASES: &str = include_str!("router_verify_cases.json");

fn attrs(v: &Value) -> Vec<RawAttr> {
    v.as_array()
        .map(|a| {
            a.iter()
                .map(|x| RawAttr {
                    class: x["class"].as_str().unwrap().into(),
                    w: x.get("w").cloned(),
                    h: x.get("h").cloned(),
                    rotation: x.get("rotation").cloned(),
                    supports_streaming: x.get("supports_streaming").cloned(),
                    duration: x.get("duration").cloned(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn msg(v: &Value) -> Option<RouterMsg> {
    if v.is_null() {
        return None;
    }
    let file = v.get("file").filter(|f| !f.is_null());
    let doc = v.get("document").filter(|d| !d.is_null());
    Some(RouterMsg {
        msg: OrgMsg {
            id: v["id"].as_i64().unwrap(),
            video: v["video"] == true,
            photo: v["photo"] == true,
            document: doc.map(|d| d.as_array().unwrap().iter().map(|a| a["class"].as_str().unwrap().to_string()).collect()),
            file: file.map(|f| OrgFile { name: f["name"].as_str().map(str::to_string), mime: f["mime"].as_str().map(str::to_string) }),
        },
        dims: DimsInput {
            document: doc.map(attrs),
            file_width: file.and_then(|f| f.get("width").cloned()),
            file_height: file.and_then(|f| f.get("height").cloned()),
            media_document: attrs(&v["media"]),
        },
        size: 0,
        date: None,
        file_duration: file.and_then(|f| f.get("duration").cloned()),
    })
}

fn options(o: &Value) -> VerifyOptions {
    VerifyOptions {
        expected_video_name: o["expected_video_name"].as_str().map(str::to_string),
        require_native_video: o["require_native_video"].as_bool().unwrap_or(true),
        destination_mode: o["destination_mode"].as_str().map(str::to_string),
        expected_source: msg(&o["expected_source"]),
        expected_meta: o["expected_meta"].as_object().cloned(),
        require_adjacent: o["require_adjacent"].as_bool().unwrap_or(false),
    }
}

fn outcome(got: Result<(bool, String), PyError>) -> Value {
    match got {
        Ok((ok, reason)) => json!({"ok": ok, "reason": reason}),
        Err((class, text)) => json!({"error": [class, text]}),
    }
}

fn expected(case: &Value) -> Value {
    match case.get("error").filter(|e| !e.is_null()) {
        Some(e) => json!({"error": e}),
        None => json!({"ok": case["ok"], "reason": case["reason"]}),
    }
}

#[test]
fn signatures_and_pairs_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for s in all["signatures"].as_array().unwrap() {
        let (w, h, d) = video_signature(&msg(&s["message"]).unwrap());
        assert_eq!(json!({"width": w, "height": h, "duration": d}), s["signature"], "signature {}", s["message"]["id"]);
    }
    for case in all["pairs"].as_array().unwrap() {
        let got = verify_pair_messages(msg(&case["video"]).as_ref(), msg(&case["thumb"]).as_ref(), &options(&case["o"]));
        assert_eq!(outcome(got), expected(case), "{}", case["label"]);
    }
}

fn raise(a: &Value) -> Result<(), SendError> {
    let Some(s) = a.as_str() else { return Ok(()) };
    if let Some(n) = s.strip_prefix("flood:") {
        let seconds: i64 = n.parse().unwrap();
        return Err(SendError { class: "Flood".into(), text: format!("A wait of {seconds} seconds is required"), seconds });
    }
    if let Some(rest) = s.strip_prefix("error:") {
        let (class, text) = rest.split_once(':').unwrap();
        return Err(SendError { class: class.into(), text: text.into(), seconds: 0 });
    }
    Ok(())
}

struct Host {
    case: Value,
    calls: RefCell<Vec<Value>>,
    downloads: RefCell<Vec<Value>>,
    sends: RefCell<Vec<Value>>,
}

impl Host {
    fn new(case: &Value) -> Self {
        let list = |k: &str| RefCell::new(case[k].as_array().cloned().unwrap_or_default());
        Host { case: case.clone(), calls: RefCell::new(vec![]), downloads: list("download"), sends: list("send") }
    }
    fn answer_list(&self, a: &Value, single: Value) -> Result<Vec<Option<RouterMsg>>, PyError> {
        if a == "single" {
            return Ok(vec![msg(&single)]);
        }
        raise(a).map_err(PyError::from)?;
        Ok(a.as_array().unwrap().iter().map(msg).collect())
    }
}

impl VerifyHost for Host {
    fn get_messages(&self, chan: &Chan, ids: &[i64]) -> Result<Vec<Option<RouterMsg>>, PyError> {
        if self.case.get("left").is_some() {
            self.calls.borrow_mut().push(json!(["get", chan.id, ids]));
            let single = json!({"id": 1, "video": true, "document": [{"class": "DocumentAttributeVideo", "w": 1920, "h": 1080, "duration": 60.0}], "file": {"name": "A.mp4", "mime": "video/mp4"}});
            return self.answer_list(&self.case["left"], single);
        }
        self.calls.borrow_mut().push(json!([chan.id, ids]));
        let single = json!({"id": 10, "video": true, "document": [{"class": "DocumentAttributeVideo", "w": 1920, "h": 1080, "duration": 60.0}], "file": {"name": "A.mp4", "mime": "video/mp4"}});
        self.answer_list(&self.case["answer"], single)
    }
    fn delete_messages(&self, source: &Chan, ids: &[i64]) -> Result<(), PyError> {
        self.calls.borrow_mut().push(json!(["delete", source.id, ids]));
        raise(&self.case["delete"]).map_err(PyError::from)
    }
    fn download(&self, thumbnail: &RouterMsg, path: &Path) -> Result<Option<PathBuf>, SendError> {
        let a = self.downloads.borrow_mut().remove(0);
        self.calls.borrow_mut().push(json!(["download", thumbnail.msg.id, path.file_name().unwrap().to_string_lossy(), true]));
        raise(&a)?;
        match a.as_str() {
            Some("none") => Ok(None),
            Some("missing") => Ok(Some(path.with_file_name("elsewhere.jpg"))),
            _ => {
                std::fs::write(path, b"IMG").unwrap();
                Ok(Some(path.to_path_buf()))
            }
        }
    }
    fn send_document(&self, destination: &Chan, path: &Path, name: &str) -> Result<i64, SendError> {
        let a = self.sends.borrow_mut().remove(0);
        self.calls
            .borrow_mut()
            .push(json!(["send", destination.id, path.file_name().unwrap().to_string_lossy(), path.exists(), true, [["filename", name]], true]));
        raise(&a)?;
        Ok(a.as_i64().unwrap())
    }
    fn print(&self, line: &str) {
        self.calls.borrow_mut().push(json!(["print", line]));
    }
    fn sleep(&self, seconds: i64) {
        self.calls.borrow_mut().push(json!(["sleep", seconds]));
    }
}

fn chan(id: i64) -> Chan {
    Chan { id, title: None, username: None }
}

#[test]
fn reads_deletes_and_copies_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["destinations"].as_array().unwrap() {
        let host = Host::new(case);
        let mut o = options(&case["o"]);
        // Python's `verify_destination_pair` defaults `require_adjacent` to True.
        o.require_adjacent = case["o"]["require_adjacent"].as_bool().unwrap_or(true);
        let got = verify_destination_pair(&host, &chan(-5), &case["ids"][0], &case["ids"][1], &o);
        assert_eq!(outcome(got), expected(case), "{}", case["label"]);
        assert_eq!(Value::Array(host.calls.borrow().clone()), case["calls"], "{}: calls", case["label"]);
    }
    for case in all["deletes"].as_array().unwrap() {
        let host = Host::new(case);
        let ids: Vec<i64> = case["ids"].as_array().unwrap().iter().map(|v| v.as_i64().unwrap()).collect();
        let got = delete_source_after_verify(&host, &chan(-7), &ids);
        assert_eq!(got.err().map(|(c, t)| json!([c, t])).unwrap_or(Value::Null), case["error"], "{}", case["label"]);
        assert_eq!(Value::Array(host.calls.borrow().clone()), case["calls"], "{}: calls", case["label"]);
    }
    for case in all["copies"].as_array().unwrap() {
        let host = Host::new(case);
        let td = tempfile::tempdir().unwrap();
        let got = copy_thumbnail_as_document(&host, &chan(-9), &msg(&case["thumb"]).unwrap(), case["video_name"].as_str().unwrap(), td.path());
        match got {
            Ok(id) => {
                assert_eq!(json!(id), case["ok"], "{}", case["label"]);
                let left: Vec<String> = std::fs::read_dir(td.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
                assert_eq!(json!(left), case["left"], "{}: left", case["label"]);
            }
            Err((class, text)) => assert_eq!(json!([class, text]), case["error"], "{}", case["label"]),
        }
        assert_eq!(Value::Array(host.calls.borrow().clone()), case["events"], "{}: events", case["label"]);
    }
}
