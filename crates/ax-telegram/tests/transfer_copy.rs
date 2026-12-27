//! Replays `transfer_copy_cases.json` (recorded from Python by `tools/parity/gen_transfer_copy_vectors.py`): the transfer job's copy
//! of one message to its destination, as a document, as the same video with its cover, or as a native video uploaded from a prepared or
//! downloaded file, with FloodWaits waited out.

mod winpath;
use std::cell::RefCell;
use std::collections::BTreeMap;
use winpath::*;

use ax_telegram::mover_scan::PyFault;
use ax_telegram::organizer::{OrgFile, OrgMsg};
use ax_telegram::smart_router::RouterMsg;
use ax_telegram::transfer_copy::{copy_media_to_destination, CopyHost, CopyInput};
use ax_telegram::vertical_archiver::{DimsInput, RawAttr};
use serde_json::{json, Value};

const CASES: &str = include_str!("transfer_copy_cases.json");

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
        size: file.and_then(|f| f["size"].as_i64()).unwrap_or(0),
        date: None,
        file_duration: None,
    })
}

fn fault(v: &Value) -> PyFault {
    PyFault { class: v["class"].as_str().unwrap().into(), text: v["text"].as_str().unwrap().into(), seconds: v["seconds"].as_i64().unwrap_or(0) }
}

struct Host {
    case: Value,
    calls: RefCell<Vec<Value>>,
    answers: RefCell<BTreeMap<String, Vec<Value>>>,
    files: RefCell<BTreeMap<String, u64>>,
}

impl Host {
    fn answer(&self, kind: &str) -> Result<Value, PyFault> {
        let a = self.answers.borrow_mut().get_mut(kind).filter(|q| !q.is_empty()).map(|q| q.remove(0)).unwrap_or_else(|| json!({"id": 100}));
        match a.get("error") {
            Some(e) => Err(fault(e)),
            None => Ok(a),
        }
    }
}

impl CopyHost for Host {
    type Sent = i64;
    fn print(&self, line: &str) {
        self.calls.borrow_mut().push(json!(["print", line]));
    }
    fn flood(&self, seconds: i64) {
        self.calls.borrow_mut().push(json!(["flood", seconds]));
    }
    fn sleep(&self, seconds: f64) {
        self.calls.borrow_mut().push(json!(["sleep", seconds as i64]));
    }
    fn send_document(&self, thumb: Option<(&[u8], &str)>, caption: &str) -> Result<Vec<i64>, PyFault> {
        let thumb = thumb.map(|(c, n)| json!([String::from_utf8_lossy(c), n]));
        self.calls.borrow_mut().push(json!(["send_document", thumb, caption, "html", true, true]));
        let a = self.answer("document")?;
        Ok(match a.get("list") {
            Some(ids) => ids.as_array().unwrap().iter().map(|i| i.as_i64().unwrap()).collect(),
            None => vec![a["id"].as_i64().unwrap()],
        })
    }
    fn send_existing_video(&self, cover: &[u8], caption: &str) -> Result<i64, PyFault> {
        self.calls.borrow_mut().push(json!(["send_existing_video", String::from_utf8_lossy(cover), caption]));
        Ok(self.answer("existing")?["id"].as_i64().unwrap())
    }
    fn send_local_video(&self, path: &str, cover: &[u8], caption: &str, prepared: Option<(&Value, &str)>) -> Result<i64, PyFault> {
        let prepared = prepared.map(|(m, n)| json!([m, n]));
        self.calls.borrow_mut().push(json!(["send_local_video", path, String::from_utf8_lossy(cover), caption, prepared, true]));
        Ok(self.answer("local")?["id"].as_i64().unwrap())
    }
    fn file_size(&self, path: &str) -> Option<u64> {
        // As on a real disk: Python's `Path("")` is the working folder, which exists.
        if path.is_empty() {
            return Some(4096);
        }
        self.files.borrow().get(path).copied()
    }
    fn download(&self, path: &str) -> Result<Option<String>, PyFault> {
        self.calls.borrow_mut().push(json!(["download", path]));
        let d = self.case.get("download").cloned().unwrap_or_else(|| json!({"writes": 50}));
        if let Some(e) = d.get("error") {
            return Err(fault(e));
        }
        if let Some(n) = d["writes"].as_u64().filter(|n| *n > 0) {
            self.files.borrow_mut().insert(path.to_string(), n);
        }
        Ok(match d.get("returns") {
            None => Some(path.to_string()),
            Some(Value::String(s)) if s == "same" => Some(path.to_string()),
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => None,
        })
    }
    fn unlink(&self, path: &str) -> Result<(), PyFault> {
        self.files.borrow_mut().remove(path);
        Ok(())
    }
}

#[test]
fn copy_matches_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let video = json!({"id": 7, "video": true, "document": [{"class": "DocumentAttributeVideo", "w": 1080, "h": 1920, "rotation": 0}],
                       "file": {"name": "Clip One.mp4", "mime": "video/mp4", "size": 1000}});
    for case in all["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let mut files = BTreeMap::new();
        for (name, size) in case["files"].as_object().into_iter().flatten() {
            files.insert(format!("TMP/{name}"), size.as_u64().unwrap());
        }
        let answers = case["answers"].as_object().map(|a| a.iter().map(|(k, v)| (k.clone(), v.as_array().unwrap().clone())).collect()).unwrap_or_default();
        let host = Host { case: case.clone(), calls: RefCell::new(vec![]), answers: RefCell::new(answers), files: RefCell::new(files) };
        let message = msg(case.get("message").unwrap_or(&video)).unwrap();
        let cover = match case.get("cover") {
            None => Some("cover-bytes".as_bytes()),
            Some(Value::String(s)) => Some(s.as_bytes()),
            Some(_) => None,
        };
        let input = CopyInput {
            destination_mode: case["mode"].as_str().unwrap_or("VIDEO"),
            tempdir: "TMP/work",
            cover,
            caption: case["caption"].as_str().unwrap_or("<b>c</b>"),
            prepared_local_video: case["prepared"].as_str(),
            prepared_video_meta: case.get("meta"),
            prepared_display_name: case["display"].as_str(),
        };
        let got = match copy_media_to_destination(&host, &message, &input) {
            Ok(id) => json!({"ok": id}),
            Err(e) => json!({"error": [e.class, e.text]}),
        };
        assert_eq!(got, case["result"], "{label}");
        assert_eq!(posix_value(&json!(*host.calls.borrow()), &[]), case["calls"], "{label}: calls");
        let left: Vec<String> = host.files.borrow().keys().map(|k| k.trim_start_matches("TMP/").to_string()).collect();
        assert_eq!(json!(left), case["files_left"], "{label}: files left");
    }
}
