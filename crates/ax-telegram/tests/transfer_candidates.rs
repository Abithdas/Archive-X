//! Replays `transfer_candidates_cases.json` (recorded from Python by `tools/parity/gen_transfer_candidates_vectors.py`): one source
//! channel's candidates in a transfer job, scanned or restored, filtered, checked against the record book and prefetched.

use std::cell::RefCell;
use std::collections::BTreeMap;

use ax_telegram::mover_scan::PyFault;
use ax_telegram::organizer::{OrgFile, OrgMsg};
use ax_telegram::smart_router::RouterMsg;
use ax_telegram::transfer_candidates::{source_candidates, CandidatesHost, ScanOutcome};
use ax_telegram::transfer_setup::{TransferChannel, TransferSetup};
use ax_telegram::vertical_archiver::{DimsInput, RawAttr};
use serde_json::{json, Value};

const CASES: &str = include_str!("transfer_candidates_cases.json");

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
    PyFault { class: v["class"].as_str().unwrap().into(), text: v["text"].as_str().unwrap().into(), seconds: 0 }
}

struct Host {
    case: Value,
    entities: Value,
    marked: String,
    calls: RefCell<Vec<Value>>,
    answers: RefCell<Vec<Value>>,
}

impl Host {
    fn call(&self, v: Value) {
        self.calls.borrow_mut().push(v);
    }
    fn channel(&self, id: i64) -> Option<TransferChannel> {
        let e = self.entities.get(id.to_string())?;
        Some(TransferChannel { raw_id: id, marked: e["marked"].as_str().unwrap().into(), title: e["title"].as_str().unwrap().into() })
    }
    fn message(&self, id: i64) -> Option<RouterMsg> {
        self.case["messages"].as_array().unwrap().iter().find(|m| m["id"] == id).and_then(msg)
    }
}

impl CandidatesHost for Host {
    fn print(&self, line: &str) {
        self.call(json!(["print", line]));
    }
    fn checkpoint(&self) -> Result<(), PyFault> {
        self.call(json!(["checkpoint"]));
        Ok(())
    }
    fn state_save(&self, state: &Value) -> Result<(), PyFault> {
        self.call(json!(["state_save", state]));
        Ok(())
    }
    fn get_messages(&self, ids: &[i64]) -> Result<Vec<Option<RouterMsg>>, PyFault> {
        self.call(json!(["get_messages", ids]));
        let gone: Vec<i64> = self.case["gone"].as_array().map(|g| g.iter().filter_map(Value::as_i64).collect()).unwrap_or_default();
        let mut got: Vec<Option<RouterMsg>> = ids.iter().filter(|i| !gone.contains(i)).filter_map(|i| self.message(*i)).map(Some).collect();
        if self.case["single_answer"] == true {
            got.truncate(1);
        }
        Ok(got)
    }
    fn scan(&self, state: &mut Value) -> Result<ScanOutcome, PyFault> {
        self.call(json!(["scan"]));
        let spec = self.case.get("scan").cloned().unwrap_or(json!({"messages": [1, 2]}));
        if let Some(e) = spec.get("error") {
            return Err(fault(e));
        }
        if let Some(writes) = spec["writes"].as_object() {
            for (field, value) in writes {
                let table = state.as_object_mut().unwrap().entry(field.clone()).or_insert(json!({}));
                table[&self.marked] = value.clone();
            }
        }
        if let Some(records) = spec["records"].as_array() {
            return Ok(ScanOutcome::Records(records.clone()));
        }
        Ok(ScanOutcome::Messages(spec["messages"].as_array().unwrap().iter().map(|i| self.message(i.as_i64().unwrap()).unwrap()).collect()))
    }
    fn has_db(&self) -> bool {
        self.case["db"] != false
    }
    fn is_recorded(&self, source: &str, message_id: i64) -> Result<bool, PyFault> {
        self.call(json!(["is_recorded", source, message_id]));
        Ok(self.case["recorded"].as_array().is_some_and(|r| r.contains(&json!(message_id))))
    }
    fn prefetch(&self, pending: &[RouterMsg], state: &mut Value) -> Result<(), PyFault> {
        self.call(json!(["prefetch", pending.iter().map(|m| m.msg.id).collect::<Vec<_>>()]));
        for m in pending {
            let table = state.as_object_mut().unwrap().entry("metadata_prefetch").or_insert(json!({}));
            table[format!("{}:{}", self.marked, m.msg.id)] = json!({"status": "READY"});
        }
        Ok(())
    }
    fn saved_oshashes(&self, source: &str) -> Result<BTreeMap<i64, String>, PyFault> {
        self.call(json!(["saved_oshashes", source]));
        let saved = self.case.get("oshashes").cloned().unwrap_or(json!({"1": "aa"}));
        Ok(saved.as_object().unwrap().iter().map(|(k, v)| (k.parse().unwrap(), v.as_str().unwrap().to_string())).collect())
    }
    fn ask_yes_no(&self, prompt: &str, default: bool) -> bool {
        self.call(json!(["ask_yes_no", prompt, default]));
        let mut a = self.answers.borrow_mut();
        if a.is_empty() {
            true
        } else {
            a.remove(0) == true
        }
    }
}

#[test]
fn candidates_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let source_id = case["source"].as_i64().unwrap_or(5001);
        let host = Host {
            case: case.clone(),
            entities: all["entities"].clone(),
            marked: all["entities"][source_id.to_string()]["marked"].as_str().unwrap().into(),
            calls: RefCell::new(vec![]),
            answers: RefCell::new(case["answers"].as_array().cloned().unwrap_or_default()),
        };
        // The terminal's first answer confirmed the whole job, before the channel.
        if case["answers"].as_array().is_some_and(|a| !a.is_empty()) {
            host.answers.borrow_mut().remove(0);
        }
        let s = &case["setup"];
        let channel = |v: &Value| host.channel(v.as_i64().unwrap()).unwrap();
        let text = |k: &str| s[k].as_str().unwrap().to_string();
        let setup = TransferSetup {
            source_mode: text("source_mode"),
            destination_mode: text("destination_mode"),
            orientation: text("orientation"),
            resolution_filter: text("resolution_filter"),
            max_minutes: s["max_minutes"].as_f64(),
            source_count: s["source_count"].as_i64().unwrap(),
            duplicate_policy: text("duplicate_policy"),
            cover_policy: text("cover_policy"),
            sources: s["sources"].as_array().unwrap().iter().map(channel).collect(),
            destination: channel(&s["destination"]),
            identity: s["identity"].as_array().unwrap().iter().map(channel).collect(),
            can_resume: s["can_resume"] == true,
            app_managed: s["app_managed"] == true,
        };
        let mut state: Value = serde_json::from_str(s["state_text"].as_str().unwrap()).unwrap();
        let source = setup.sources[0].clone();
        let got = match source_candidates(&host, &setup, &mut state, 1, &source) {
            Ok(None) => json!({"skipped": true}),
            Ok(Some(c)) => json!({"ok": {
                "candidates": c.messages.iter().map(|m| m.msg.id).collect::<Vec<_>>(),
                "oshashes": c.oshashes.iter().map(|(k, v)| (k.to_string(), json!(v))).collect::<serde_json::Map<_, _>>(),
            }}),
            Err(e) => json!({"error": [e.class, e.text]}),
        };
        let calls = host.calls.borrow();
        let expected = case["calls"].as_array().unwrap();
        for (i, (g, e)) in calls.iter().zip(expected).enumerate() {
            assert_eq!(g, e, "{label}: call {i}");
        }
        assert_eq!(calls.len(), expected.len(), "{label}: number of calls");
        assert_eq!(got, case["result"], "{label}");
        if !case["final"].is_null() {
            assert_eq!(state, case["final"], "{label}: final state");
        }
    }
}
