//! Replays `transfer_destination_cases.json` (recorded from Python by `tools/parity/gen_transfer_destination_vectors.py`): the
//! transfer job's duplicate signature of a message, and its destination duplicate check, from the saved index or through Telegram.

use std::cell::{Cell, RefCell};

use ax_db::rusqlite::Connection;
use ax_telegram::duplicate_scan::{ScanAttr, ScanDoc, ScanMsg, ScanVideo};
use ax_telegram::mover_scan::{is_video_message, PyFault};
use ax_telegram::organizer::{OrgFile, OrgMsg};
use ax_telegram::smart_router::RouterMsg;
use ax_telegram::transfer_destination::{build_destination_duplicate_index, transfer_duplicate_signature, DestinationIndexHost, DestinationMsg};
use ax_telegram::transfer_rules::{transfer_document_id, transfer_duplicate_keys};
use ax_telegram::vertical_archiver::{DimsInput, RawAttr};
use serde_json::{json, Value};

const CASES: &str = include_str!("transfer_destination_cases.json");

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

fn destination(v: &Value) -> Option<DestinationMsg> {
    let route = msg(v)?;
    let file = v.get("file").filter(|f| !f.is_null());
    let doc = v.get("document").filter(|d| !d.is_null());
    let mime = file.and_then(|f| f["mime"].as_str()).unwrap_or("").to_string();
    let scan = ScanMsg {
        id: route.msg.id,
        is_video: is_video_message(&route),
        photo: (v["photo"] == true).then_some((0, 0)),
        document: doc.map(|d| ScanDoc {
            mime,
            attributes: d.as_array().unwrap().iter().map(|a| ScanAttr { w: a["w"].as_i64(), h: a["h"].as_i64(), duration: a["duration"].as_f64() }).collect(),
        }),
        video: (v["video"] == true).then(ScanVideo::default),
        file_name: file.and_then(|f| f["name"].as_str()).unwrap_or("").to_string(),
        size: route.size,
    };
    let document_id = match doc {
        Some(_) => transfer_document_id(Some(&json!({"id": v.get("doc_id").cloned().unwrap_or(Value::Null)})), None),
        None => String::new(),
    };
    Some(DestinationMsg { route, scan, document_id })
}

#[test]
fn signatures_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for s in all["signatures"].as_array().unwrap() {
        let m = destination(&s["message"]).unwrap();
        let sig = transfer_duplicate_signature(&m.scan);
        assert_eq!(sig, s["signature"], "{}", s["message"]);
        let keys: Vec<Value> = transfer_duplicate_keys(sig, &m.document_id, &Value::Null).into_iter().map(|(k, v)| json!([k, v])).collect();
        assert_eq!(json!(keys), s["keys"], "{}", s["message"]);
    }
}

struct Host {
    case: Value,
    specs: Vec<Value>,
    calls: RefCell<Vec<Value>>,
    logs: RefCell<Vec<Value>>,
    clock: Cell<f64>,
}

impl DestinationIndexHost for Host {
    fn print(&self, line: &str, end: &str) {
        self.calls.borrow_mut().push(json!(["print", line, end]));
    }
    fn monotonic(&self) -> f64 {
        self.clock.set(self.clock.get() + self.case["step"].as_f64().unwrap_or(0.3));
        self.clock.get()
    }
    fn checkpoint(&self) {
        self.calls.borrow_mut().push(json!(["checkpoint"]));
    }
    fn iter_messages(&self) -> (Vec<Option<DestinationMsg>>, Option<PyFault>) {
        self.calls.borrow_mut().push(json!(["iter"]));
        let given: Vec<Option<DestinationMsg>> = self.specs.iter().map(destination).collect();
        match self.case["fail_after"].as_u64() {
            Some(n) => (given.into_iter().take(n as usize).collect(), Some(fault(&self.case["error"]))),
            None => (given, None),
        }
    }
    // Python's fake database keeps its log apart, so the recording lists it after the calls.
    fn db_log(&self, line: &str, level: &str) {
        self.logs.borrow_mut().push(json!(["db_log", line, level]));
    }
}

fn index_json(index: &ax_telegram::transfer_dedupe::DupIndex) -> Value {
    json!(index.entries().into_iter().map(|(k, ids)| json!([k, ids])).collect::<Vec<_>>())
}

#[test]
fn destination_index_matches_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let schema: Vec<&str> = all["schema"].as_array().unwrap().iter().map(|s| s.as_str().unwrap()).collect();
    for case in all["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let db = case.get("rows").filter(|r| !r.is_null()).map(|rows| {
            let c = Connection::open_in_memory().unwrap();
            let tables: &[&str] = if case["tables"] == false { &[] } else { &schema };
            for sql in tables.iter().copied().chain(rows.as_array().unwrap().iter().map(|s| s.as_str().unwrap())) {
                c.execute_batch(sql).unwrap();
            }
            c
        });
        let host = Host {
            case: case.clone(),
            specs: case.get("messages").unwrap_or(&all["messages"]).as_array().unwrap().clone(),
            calls: RefCell::new(vec![]),
            logs: RefCell::new(vec![]),
            clock: Cell::new(10.0),
        };
        let got = match build_destination_duplicate_index(&host, db.as_ref(), case["display"].as_str().unwrap(), case["channel_id"].as_str().unwrap()) {
            Ok(index) => json!({"index": index_json(&index)}),
            Err(e) => json!({"error": [e.class, e.text]}),
        };
        assert_eq!(got, case["result"], "{label}");
        let mut calls = host.calls.borrow().clone();
        calls.extend(host.logs.borrow().iter().cloned());
        let expected = case["calls"].as_array().unwrap();
        for (i, (g, e)) in calls.iter().zip(expected).enumerate() {
            assert_eq!(g, e, "{label}: call {i}");
        }
        assert_eq!(calls.len(), expected.len(), "{label}: number of calls");
    }
}
