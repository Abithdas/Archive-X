//! Replays `mover_scan_cases.json` (recorded from Python by `tools/parity/gen_mover_scan_vectors.py`): the vertical mover's video and
//! candidate checks, which errors count as a dropped connection, and the windowed source scan with its reconnects and FloodWaits.

use std::cell::{Cell, RefCell};

use ax_telegram::mover_scan::{
    is_document_video_message, is_transient_connection_error, is_video_message, vertical_mobile_is_candidate, vertical_mobile_scan, MoverScanHost, PyFault,
};
use ax_telegram::organizer::{OrgFile, OrgMsg};
use ax_telegram::smart_router::RouterMsg;
use ax_telegram::vertical_archiver::{DimsInput, RawAttr};
use serde_json::{json, Value};

const CASES: &str = include_str!("mover_scan_cases.json");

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

fn opt(v: &Value) -> Option<&str> {
    v.as_str()
}

#[test]
fn checks_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for p in all["predicates"].as_array().unwrap() {
        let m = msg(&p["message"]).unwrap();
        let id = m.msg.id;
        assert_eq!(is_video_message(&m), p["video"], "video {id}");
        assert_eq!(is_document_video_message(&m), p["document_video"], "document video {id}");
        for c in p["candidate"].as_array().unwrap() {
            assert_eq!(vertical_mobile_is_candidate(&m, opt(&c[0]), opt(&c[1])), c[2], "candidate {id} {c}");
        }
    }
    for c in all["transient"].as_array().unwrap() {
        assert_eq!(is_transient_connection_error(c[0].as_str().unwrap(), c[1].as_str().unwrap()), c[2], "{c}");
    }
}

fn fault(v: &Value) -> PyFault {
    PyFault { class: v["class"].as_str().unwrap().into(), text: v["text"].as_str().unwrap().into(), seconds: v["seconds"].as_i64().unwrap_or(0) }
}

struct Host {
    case: Value,
    specs: Vec<Value>,
    calls: RefCell<Vec<Value>>,
    plan: RefCell<Vec<Value>>,
    connected: Cell<bool>,
    clock: Cell<f64>,
}

impl MoverScanHost for Host {
    fn print(&self, line: &str, end: &str) {
        self.calls.borrow_mut().push(json!(["print", line, end]));
    }
    fn monotonic(&self) -> f64 {
        self.clock.set(self.clock.get() + self.case["step"].as_f64().unwrap_or(0.3));
        self.clock.get()
    }
    fn is_connected(&self) -> bool {
        self.calls.borrow_mut().push(json!(["is_connected", self.connected.get()]));
        self.connected.get()
    }
    fn connect_with_retry(&self, label: &str) -> Result<(), PyFault> {
        self.calls.borrow_mut().push(json!(["connect", label]));
        self.connected.set(true);
        match self.case["connect_fails"].get(label) {
            Some(e) => Err(fault(e)),
            None => Ok(()),
        }
    }
    fn iter_messages(&self, min_id: i64, limit: i64) -> (Vec<Option<RouterMsg>>, Option<PyFault>) {
        self.calls.borrow_mut().push(json!(["iter", min_id, limit]));
        let p = {
            let mut plan = self.plan.borrow_mut();
            if plan.is_empty() {
                Value::Null
            } else {
                plan.remove(0)
            }
        };
        // The messages above min_id; an empty message keeps its place by its index, as the fake does.
        let mut start = 0;
        for (i, s) in self.specs.iter().enumerate() {
            if s["id"].as_i64().is_some_and(|id| id <= min_id) {
                start = i + 1;
            }
        }
        let window: Vec<Option<RouterMsg>> = self.specs.iter().skip(start).take(limit as usize).map(msg).collect();
        match p.get("error").filter(|e| !e.is_null()) {
            Some(e) => {
                let after = p["after"].as_u64().unwrap_or(0) as usize;
                if after <= window.len() {
                    (window.into_iter().take(after).collect(), Some(fault(e)))
                } else {
                    (window, None)
                }
            }
            None => (window, None),
        }
    }
    fn disconnect(&self) -> Result<(), PyFault> {
        self.calls.borrow_mut().push(json!(["disconnect"]));
        self.connected.set(false);
        Ok(())
    }
    fn sleep(&self, seconds: f64) {
        self.calls.borrow_mut().push(json!(["sleep", seconds as i64]));
    }
    fn flood(&self, seconds: i64) {
        self.calls.borrow_mut().push(json!(["flood", seconds]));
    }
    fn on_empty_scan(&self) -> Option<Result<(), PyFault>> {
        if self.case["on_empty"] == false {
            return None;
        }
        self.calls.borrow_mut().push(json!(["on_empty", self.case["any"] == true]));
        Some(match self.case.get("on_empty_error") {
            Some(e) => Err(fault(e)),
            None => Ok(()),
        })
    }
}

#[test]
fn scans_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let default_messages = all["predicates"].as_array().unwrap().iter().map(|p| p["message"].clone()).collect::<Vec<_>>();
    for case in all["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        // The default list is the predicates' messages with the empty one (id 7) in its place.
        let specs: Vec<Value> = match case.get("messages") {
            Some(m) => m.as_array().unwrap().clone(),
            None => {
                let mut v = default_messages.clone();
                let at = v.iter().position(|m| m["id"] == 8).unwrap();
                v.insert(at, Value::Null);
                v
            }
        };
        let host = Host {
            case: case.clone(),
            specs,
            calls: RefCell::new(vec![]),
            plan: RefCell::new(case.get("plan").and_then(Value::as_array).cloned().unwrap_or_default()),
            connected: Cell::new(case["connected"].as_bool().unwrap_or(true)),
            clock: Cell::new(100.0),
        };
        let got = vertical_mobile_scan(&host, case["mode"].as_str().unwrap_or("VIDEO"), case["any"] == true);
        let result = match got {
            Ok(found) => json!({"ok": found.iter().map(|m| m.msg.id).collect::<Vec<_>>()}),
            Err(e) => json!({"error": [e.class, e.text]}),
        };
        let calls = host.calls.borrow();
        let expected = case["calls"].as_array().unwrap();
        for (i, (g, e)) in calls.iter().zip(expected).enumerate() {
            assert_eq!(g, e, "{label}: call {i}");
        }
        assert_eq!(calls.len(), expected.len(), "{label}: number of calls");
        assert_eq!(result, case["result"], "{label}");
    }
}
