//! Replays `transfer_job_cases.json` (recorded from Python by `tools/parity/gen_transfer_job_vectors.py`): one transfer item moved on
//! its own (or only posted), under its video's lock, with the identity the record book gives it.

use std::cell::RefCell;

use ax_db::rusqlite::{params_from_iter, Connection};
use ax_telegram::mover_scan::PyFault;
use ax_telegram::organizer::{OrgFile, OrgMsg};
use ax_telegram::smart_router::RouterMsg;
use ax_telegram::transfer_job::{media_post_one, media_process_one, ProcessOneHost};
use ax_telegram::transfer_setup::TransferChannel;
use ax_telegram::vertical_archiver::{DimsInput, RawAttr};
use serde_json::{json, Value};

const CASES: &str = include_str!("transfer_job_cases.json");
const SCHEMA: &str = "CREATE TABLE media(source_channel TEXT, source_message_id INTEGER, identity_key TEXT, oshash TEXT)";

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
        file_duration: file.and_then(|f| f.get("duration").cloned()),
    })
}

fn fault(v: &Value) -> PyFault {
    PyFault { class: v[0].as_str().unwrap().into(), text: v[1].as_str().unwrap().into(), seconds: 0 }
}

fn sql(v: &Value) -> ax_db::rusqlite::types::Value {
    use ax_db::rusqlite::types::Value as Cell;
    match v {
        Value::Null => Cell::Null,
        Value::Number(n) => Cell::Integer(n.as_i64().unwrap()),
        other => Cell::Text(other.as_str().unwrap().to_string()),
    }
}

struct Host {
    case: Value,
    calls: RefCell<Vec<Value>>,
}

impl ProcessOneHost for Host {
    type Pending = &'static str;
    fn with_video_lock<T>(&self, identity_key: &str, source_channel: &str, source_message_id: i64, file_path: &str, work: impl FnOnce() -> T) -> T {
        self.calls.borrow_mut().push(json!(["lock", identity_key, source_channel, source_message_id, file_path]));
        work()
    }
    fn post_pair(&self, message: &RouterMsg, _state: &mut Value) -> Result<&'static str, PyFault> {
        self.calls.borrow_mut().push(json!(["post_pair", message.msg.id]));
        match self.case.get("post_error") {
            Some(e) => Err(fault(e)),
            None => Ok("P"),
        }
    }
    fn finish_moves(&self, group: Vec<&'static str>, _state: &mut Value) -> Result<Vec<Option<PyFault>>, PyFault> {
        self.calls.borrow_mut().push(json!(["finish_moves", group.len()]));
        if let Some(e) = self.case.get("finish_error") {
            return Err(fault(e));
        }
        let results = self.case.get("results").cloned().unwrap_or(json!([null]));
        Ok(results.as_array().unwrap().iter().map(|r| if r.is_null() { None } else { Some(fault(r)) }).collect())
    }
}

#[test]
fn process_one_matches_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let conn = Connection::open_in_memory().unwrap();
        if case["table"] != false {
            conn.execute_batch(case["schema"].as_str().unwrap_or(SCHEMA)).unwrap();
            for row in case["rows"].as_array().cloned().unwrap_or_default() {
                conn.execute("INSERT INTO media VALUES(?,?,?,?)", params_from_iter(row.as_array().unwrap().iter().map(sql))).unwrap();
            }
        }
        let db = (case["db"] != false).then_some(&conn);
        let id = case["source"].as_i64().unwrap_or(5001);
        let e = &all["entities"][id.to_string()];
        let source = TransferChannel { raw_id: id, marked: e["marked"].as_str().unwrap().into(), title: e["title"].as_str().unwrap().into() };
        let message = msg(case
            .get("message")
            .unwrap_or(&json!({"id": 7, "video": true, "document": [{"class": "DocumentAttributeVideo", "w": 1080, "h": 1920, "rotation": 0}],
            "file": {"name": "v7.mp4", "mime": "video/mp4", "size": 1000}})))
        .unwrap();
        let host = Host { case: case.clone(), calls: RefCell::new(vec![]) };
        let mut state = json!({"items": {}});
        let got = if case["op"] == "post" {
            media_post_one(&host, db, &source, &message, &mut state).map(|p| json!({"ok": p}))
        } else {
            media_process_one(&host, db, &source, &message, &mut state).map(|ok| json!({"ok": ok}))
        };
        let got = got.unwrap_or_else(|e| json!({"error": [e.class, e.text]}));
        // The stand-in lock records its release only after the work went through, as Python's context manager does.
        let mut calls = host.calls.borrow().clone();
        if got.get("ok").is_some() {
            calls.push(json!(["unlock"]));
        }
        assert_eq!(Value::Array(calls), case["calls"], "{label}: calls");
        assert_eq!(got, case["result"], "{label}");
    }
}
