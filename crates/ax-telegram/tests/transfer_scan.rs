//! Replays `transfer_scan_cases.json` (recorded from Python by `tools/parity/gen_transfer_scan_vectors.py`): the transfer job's candidate
//! scan, through a completed Archive X inventory or window by window through the channel, with its saves, reconnects and FloodWaits.

use std::cell::{Cell, RefCell};

use ax_db::rusqlite::Connection;
use ax_telegram::mover_scan::PyFault;
use ax_telegram::organizer::{OrgFile, OrgMsg};
use ax_telegram::smart_router::RouterMsg;
use ax_telegram::transfer_scan::{transfer_scan_candidates, ScanChoice, Scanned, TransferScanHost};
use ax_telegram::vertical_archiver::{DimsInput, RawAttr};
use serde_json::{json, Value};

const CASES: &str = include_str!("transfer_scan_cases.json");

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
    specs: Vec<Value>,
    calls: RefCell<Vec<Value>>,
    plan: RefCell<Vec<Value>>,
    connected: Cell<bool>,
    clock: Cell<f64>,
    saves: Cell<u64>,
}

impl TransferScanHost for Host {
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
    fn get_messages(&self, ids: &[i64]) -> Result<Vec<Option<RouterMsg>>, PyFault> {
        self.calls.borrow_mut().push(json!(["get", ids]));
        if let Some(e) = self.case.get("get_fails") {
            return Err(fault(e));
        }
        Ok(ids.iter().map(|id| self.specs.iter().find(|s| s["id"].as_i64() == Some(*id)).and_then(msg)).collect())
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
    fn save_state(&self, state: &Value) -> Result<(), PyFault> {
        self.saves.set(self.saves.get() + 1);
        self.calls.borrow_mut().push(json!(["save", state]));
        if self.case["fail_save"].as_u64() == Some(self.saves.get()) {
            return Err(PyFault { class: "OSError".into(), text: "disk full".into(), seconds: 0 });
        }
        Ok(())
    }
    fn db_log(&self, line: &str) {
        self.calls.borrow_mut().push(json!(["db_log", line, "WARN"]));
    }
}

#[test]
fn scan_matches_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let schema: Vec<&str> = all["schema"].as_array().unwrap().iter().map(|s| s.as_str().unwrap()).collect();
    for case in all["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let db = case.get("catalogue").filter(|c| !c.is_null()).map(|rows| {
            let c = Connection::open_in_memory().unwrap();
            for sql in schema.iter().copied().chain(rows.as_array().unwrap().iter().map(|s| s.as_str().unwrap())) {
                c.execute_batch(sql).unwrap();
            }
            for sql in case["drop"].as_array().into_iter().flatten() {
                c.execute_batch(sql.as_str().unwrap()).unwrap();
            }
            c
        });
        let specs = case.get("messages").unwrap_or(&all["messages"]).as_array().unwrap().clone();
        let host = Host {
            case: case.clone(),
            specs,
            calls: RefCell::new(vec![]),
            plan: RefCell::new(case["plan"].as_array().cloned().unwrap_or_default()),
            connected: Cell::new(case["connected"] != false),
            clock: Cell::new(100.0),
            saves: Cell::new(0),
        };
        let choice = ScanChoice {
            source_key: case["source_key"].as_str().unwrap(),
            source_mode: case["mode"].as_str().unwrap_or("VIDEO"),
            orientation: case["orientation"].as_str().unwrap_or("VERTICAL"),
            max_minutes: case["max"].as_f64(),
            resolution_filter: case.get("res").map(|r| r.as_str().unwrap()).or(Some("ANY")),
        };
        let mut state = case.get("state").cloned().unwrap_or_else(|| json!({}));
        let got = match transfer_scan_candidates(&host, db.as_ref(), &choice, &mut state) {
            Ok(Scanned::Messages(m)) => json!({"ok": m.iter().map(|m| m.msg.id).collect::<Vec<_>>()}),
            Ok(Scanned::SavedManifest(m)) if m.is_empty() => json!({"ok": []}),
            Ok(Scanned::SavedManifest(m)) => json!({"manifest": m}),
            Err(e) => json!({"error": [e.class, e.text]}),
        };
        assert_eq!(got, case["result"], "{label}");
        let calls = host.calls.borrow();
        let expected = case["calls"].as_array().unwrap();
        for (i, (g, e)) in calls.iter().zip(expected).enumerate() {
            assert_eq!(g, e, "{label}: call {i}");
        }
        assert_eq!(calls.len(), expected.len(), "{label}: number of calls");
        assert_eq!(state, case["final"], "{label}: final state");
    }
}
