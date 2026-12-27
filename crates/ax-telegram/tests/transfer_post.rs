//! Replays `transfer_post_cases.json` (recorded from Python by `tools/parity/gen_transfer_post_vectors.py`): the first half of moving
//! one item in a transfer, from the source refresh and the FILE -> VIDEO preparation to the copied video and its contact sheet, with
//! the job state saved along the way.

mod winpath;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use winpath::*;

use ax_telegram::mover_scan::PyFault;
use ax_telegram::organizer::{OrgFile, OrgMsg};
use ax_telegram::smart_router::RouterMsg;
use ax_telegram::transfer_copy::CopyInput;
use ax_telegram::transfer_post::{media_post_pair, PostPairHost, PostPairInput, Thumbnail};
use ax_telegram::vertical_archiver::{DimsInput, RawAttr};
use serde_json::{json, Value};

const CASES: &str = include_str!("transfer_post_cases.json");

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
    PyFault { class: v["class"].as_str().unwrap().into(), text: v["text"].as_str().unwrap().into(), seconds: 0 }
}

struct Host {
    case: Value,
    default_message: Value,
    calls: RefCell<Vec<Value>>,
    answers: RefCell<BTreeMap<String, Vec<Value>>>,
    files: RefCell<BTreeMap<String, u64>>,
    workdirs: Cell<u32>,
    saves: Cell<u64>,
}

impl Host {
    fn call(&self, v: Value) {
        self.calls.borrow_mut().push(v);
    }
    /// The next answer of this kind, else the default; an `error` answer fails.
    fn next(&self, kind: &str, default: Value) -> Result<Value, PyFault> {
        let a = self.answers.borrow_mut().get_mut(kind).filter(|q| !q.is_empty()).map(|q| q.remove(0));
        let a = match a {
            Some(Value::Null) | None => default,
            Some(a) => a,
        };
        match a.get("error") {
            Some(e) => Err(fault(e)),
            None => Ok(a),
        }
    }
}

impl PostPairHost for Host {
    type Upload = Value;
    fn print(&self, line: &str) {
        self.call(json!(["print", line]));
    }
    fn save_state(&self, state: &Value) -> Result<(), PyFault> {
        self.saves.set(self.saves.get() + 1);
        self.call(json!(["save_state", state]));
        if self.case["fail_save"].as_u64() == Some(self.saves.get()) {
            return Err(PyFault { class: "OSError".into(), text: "disk full".into(), seconds: 0 });
        }
        Ok(())
    }
    fn clock_mark(&self, step: &str) {
        self.call(json!(["clock_mark", step]));
    }
    fn clock_pause(&self) {
        self.call(json!(["clock_pause"]));
    }
    fn refresh(&self, message_id: i64) -> Result<Option<RouterMsg>, PyFault> {
        self.call(json!(["refresh", message_id]));
        let default = self.case.get("fresh").or(self.case.get("message")).unwrap_or(&self.default_message).clone();
        let got = self.next("refresh", default)?;
        Ok(if got.as_object().is_some_and(|o| o.is_empty()) { None } else { msg(&got) })
    }
    fn make_workdir(&self) -> String {
        self.workdirs.set(self.workdirs.get() + 1);
        let path = format!("TMP/wd{}", self.workdirs.get());
        self.call(json!(["make_workdir", path]));
        path
    }
    fn cleanup_workdir(&self, path: &str) {
        self.call(json!(["cleanup_workdir", path]));
        // a file under it is joined with the system's separator (`\` on Windows)
        let (prefix, native) = (format!("{path}/"), format!("{path}{}", std::path::MAIN_SEPARATOR));
        self.files.borrow_mut().retain(|k, _| !k.starts_with(&prefix) && !k.starts_with(&native));
    }
    fn download_source(&self, message: &RouterMsg, path: &str, with_progress: bool) -> Result<String, PyFault> {
        self.call(json!(["download_source", message.msg.id, path, with_progress]));
        let d = self.next("download", json!({}))?;
        self.files.borrow_mut().insert(path.to_string(), d["writes"].as_u64().unwrap_or(10));
        Ok(match d["returns"].as_str() {
            Some(other) => {
                self.files.borrow_mut().insert(other.to_string(), 1);
                other.to_string()
            }
            None => path.to_string(),
        })
    }
    fn convert(&self, input: &str, output: &str, _name: &str) -> Result<Value, PyFault> {
        self.call(json!(["convert", input, output, null]));
        let default = json!({"writes": 3000, "meta": {"width": 1080, "height": 1920, "duration": 9.5, "video_codec": "h264", "audio_codec": "aac"}});
        let c = self.next("convert", default)?;
        let writes = c["writes"].as_u64().unwrap_or(0);
        if writes > 0 || c["empty"] == true {
            self.files.borrow_mut().insert(output.to_string(), writes);
        }
        Ok(c.get("meta").cloned().unwrap_or(Value::Null))
    }
    fn file_size(&self, path: &str) -> Option<u64> {
        self.files.borrow().get(path).copied()
    }
    fn unlink(&self, path: &str) -> Result<(), PyFault> {
        self.files.borrow_mut().remove(path);
        Ok(())
    }
    fn replace(&self, from: &str, to: &str) -> Result<(), PyFault> {
        let size = self.files.borrow_mut().remove(from).unwrap();
        self.files.borrow_mut().insert(to.to_string(), size);
        Ok(())
    }
    fn prepare_delivery_assets(&self, path: &str, meta: &Value) -> Result<(), PyFault> {
        self.call(json!(["prepare_delivery_assets", path, meta]));
        self.next("assets", json!({})).map(|_| ())
    }
    fn catalogue_caption(&self, message: &RouterMsg) -> Result<String, PyFault> {
        self.call(json!(["catalogue_caption", message.msg.id]));
        Ok(self.next("caption", json!({"text": "Catalogue caption"}))?["text"].as_str().unwrap().to_string())
    }
    fn select_thumbnail(&self, message: &RouterMsg, workdir: &str, generate_fallback: bool, local_video: Option<&str>, display_name: Option<&str>) -> Result<Thumbnail, PyFault> {
        self.call(json!(["select_thumbnail", message.msg.id, workdir, generate_fallback, local_video, display_name]));
        let s = self.next("thumbnail", json!({"cover": "COVER", "kind": "playback-contact-sheet-36", "generated": "TMP/snap.jpg"}))?;
        Ok(Thumbnail {
            cover: s["cover"].as_str().unwrap_or("").as_bytes().to_vec(),
            kind: s.get("kind").cloned().unwrap_or(Value::Null),
            generated: s["generated"].as_str().map(str::to_string),
        })
    }
    fn destination_caption(&self, message_id: i64) -> Result<Option<Value>, PyFault> {
        self.call(json!(["destination_caption", message_id]));
        let got = self.next("destination", self.case.get("destination").cloned().unwrap_or(Value::Null))?;
        Ok(if got.is_null() { None } else { Some(got.get("message").cloned().unwrap_or(Value::Null)) })
    }
    fn delete_messages(&self, ids: &[i64]) -> Result<(), PyFault> {
        self.call(json!(["delete_messages", ids]));
        self.next("delete", json!({})).map(|_| ())
    }
    fn preupload_cover(&self, cover: &[u8], name: &str) -> Result<Value, PyFault> {
        self.call(json!(["preupload_cover", String::from_utf8_lossy(cover), name]));
        Ok(self.next("preupload", json!({"upload": "U1"}))?["upload"].clone())
    }
    fn lock_destination(&self) {
        self.call(json!(["lock_destination"]));
    }
    fn unlock_destination(&self) {
        self.call(json!(["unlock_destination"]));
    }
    fn copy_to_destination(&self, message: &RouterMsg, input: &CopyInput<'_>, cover_upload: Option<&Value>) -> Result<Value, PyFault> {
        self.call(json!([
            "copy_to_destination",
            message.msg.id,
            input.destination_mode,
            input.tempdir,
            String::from_utf8_lossy(input.cover.unwrap()),
            input.caption,
            input.prepared_local_video,
            input.prepared_video_meta,
            input.prepared_display_name,
            cover_upload
        ]));
        self.next("copy", json!({"id": 50}))
    }
    fn post_picture(&self, cover: &[u8], name: &str, uploaded: Option<&Value>) -> Result<Value, PyFault> {
        self.call(json!(["post_picture", String::from_utf8_lossy(cover), name, uploaded]));
        self.next("picture", json!({"id": 51}))
    }
}

#[test]
fn post_pair_matches_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let answers = case["answers"].as_object().map(|a| a.iter().map(|(k, v)| (k.clone(), v.as_array().unwrap().clone())).collect()).unwrap_or_default();
        let host = Host {
            case: case.clone(),
            default_message: all["default_message"].clone(),
            calls: RefCell::new(vec![]),
            answers: RefCell::new(answers),
            files: RefCell::new(BTreeMap::new()),
            workdirs: Cell::new(0),
            saves: Cell::new(0),
        };
        let message = msg(case.get("message").unwrap_or(&all["default_message"])).unwrap();
        let mut state = case.get("state").cloned().unwrap_or_else(|| json!({"items": {}}));
        let policy = case.get("policy").cloned().unwrap_or(json!("AUTOMATIC"));
        let input = PostPairInput {
            source_key: "-1002",
            destination_key: "-1003",
            source_mode: case["source_mode"].as_str().unwrap_or("VIDEO"),
            destination_mode: case["destination_mode"].as_str().unwrap_or("VIDEO"),
            orientation: case["orientation"].as_str().unwrap_or("VERTICAL"),
            cover_policy: &policy,
        };
        let got = match media_post_pair(&host, &message, &mut state, &input) {
            Ok(p) => json!({"ok": {
                "key": p.key, "entry": p.entry, "message": p.message.msg.id, "caption": p.caption, "dest_video_id": p.dest_video_id,
                "dest_thumb_id": p.dest_thumb_id, "created_media": p.created_media, "destination_video_message": p.destination_video_message,
                "prepared_local_video": p.prepared_local_video, "prepared_video_meta": p.prepared_video_meta,
                "prepared_display_name": p.prepared_display_name, "generated": p.generated, "workdir": p.workdir,
            }}),
            Err(e) => json!({"error": [e.class, e.text]}),
        };
        let calls = host.calls.borrow();
        let expected = case["calls"].as_array().unwrap();
        for (i, (g, e)) in calls.iter().zip(expected).enumerate() {
            assert_eq!(&posix_value(g, &[]), e, "{label}: call {i}");
        }
        assert_eq!(calls.len(), expected.len(), "{label}: number of calls");
        assert_eq!(posix_value(&got, &[]), case["result"], "{label}");
        assert_eq!(state, case["final"], "{label}: final state");
        let left: Vec<String> = host.files.borrow().keys().map(|k| slashes(k.trim_start_matches("TMP/"))).collect();
        assert_eq!(json!(left), case["files_left"], "{label}: files left");
    }
}
