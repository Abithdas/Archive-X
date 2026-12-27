//! Replays `transfer_preparation_cases.json` (recorded from Python by `tools/parity/gen_transfer_preparation_vectors.py`): a
//! transfer job's preparation, from its inventory child to the destination's duplicate index and the optional metadata child.

use std::cell::RefCell;

use ax_telegram::mover_scan::PyFault;
use ax_telegram::transfer_dedupe::DupIndex;
use ax_telegram::transfer_preparation::{prepare_transfer, PreparationHost};
use ax_telegram::transfer_setup::{TransferChannel, TransferSetup};
use serde_json::{json, Value};

const CASES: &str = include_str!("transfer_preparation_cases.json");

fn fault(v: &Value) -> PyFault {
    PyFault { class: v["class"].as_str().unwrap().into(), text: v["text"].as_str().unwrap().into(), seconds: 0 }
}

struct Host {
    case: Value,
    entities: Value,
    calls: RefCell<Vec<Value>>,
    children: RefCell<Vec<Value>>,
}

impl Host {
    fn call(&self, v: Value) {
        self.calls.borrow_mut().push(v);
    }
    fn channel(&self, id: i64) -> Option<TransferChannel> {
        let e = self.entities.get(id.to_string())?;
        Some(TransferChannel { raw_id: id, marked: e["marked"].as_str().unwrap().into(), title: e["title"].as_str().unwrap().into() })
    }
}

impl PreparationHost for Host {
    fn print(&self, line: &str) {
        self.call(json!(["print", line]));
    }
    fn state_save(&self, state: &Value) -> Result<(), PyFault> {
        self.call(json!(["state_save", state]));
        Ok(())
    }
    fn run_child(&self, channel_ids: &[String], stages: &[&str], label: &str, existing: &Value) -> Result<Option<String>, PyFault> {
        self.call(json!(["run_child", channel_ids, stages, label, existing]));
        let got = self.children.borrow_mut().remove(0);
        if got.is_object() {
            return Err(fault(&got));
        }
        Ok(got.as_str().map(str::to_string))
    }
    fn resolve_saved_entity(&self, id: i64) -> Result<TransferChannel, PyFault> {
        self.call(json!(["resolve", id]));
        self.channel(id).ok_or_else(|| PyFault { class: "ValueError".into(), text: format!("no channel {id}"), seconds: 0 })
    }
    fn run_cleanup(&self, sources: &[TransferChannel], trash: &TransferChannel) -> Result<(), PyFault> {
        self.call(json!(["run_cleanup", sources.iter().map(|s| s.raw_id).collect::<Vec<_>>(), trash.raw_id, true, false]));
        match self.case.get("cleanup_error") {
            Some(e) => Err(fault(e)),
            None => Ok(()),
        }
    }
    fn duplicate_scan(&self, source: &TransferChannel) -> Result<Value, PyFault> {
        self.call(json!(["duplicate_scan", source.raw_id]));
        let got = self.case["audits"].get(source.raw_id.to_string()).cloned().unwrap_or(json!({"stats": {"groups": 1}, "actions": [1, 2]}));
        match got.get("error") {
            Some(e) => Err(fault(e)),
            None => Ok(got),
        }
    }
    fn destination_duplicate_index(&self) -> Result<DupIndex, PyFault> {
        self.call(json!(["destination_duplicate_index"]));
        match self.case.get("index_error") {
            Some(e) => Err(fault(e)),
            // The stand-in Python index is keyed by plain text.
            None => Ok(DupIndex::from_entries([(json!("doc:1"), json!([5]))])),
        }
    }
    fn log(&self, text: &str, level: &str, event: &str) {
        self.call(json!(["log", text, level, event]));
    }
}

#[test]
fn preparation_matches_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let host = Host {
            case: case.clone(),
            entities: all["entities"].clone(),
            calls: RefCell::new(vec![]),
            children: RefCell::new(case.get("children").and_then(Value::as_array).cloned().unwrap_or(vec![json!("INV1"), json!("META1")])),
        };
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
        let got = match prepare_transfer(&host, &setup, &mut state) {
            Ok(index) => json!({"ok": index.entries().into_iter().map(|(k, v)| (k.as_str().unwrap().to_string(), v)).collect::<serde_json::Map<_, _>>()}),
            Err(e) => json!({"error": [e.class, e.text]}),
        };
        assert_eq!(Value::Array(host.calls.borrow().clone()), case["calls"], "{label}: calls");
        assert_eq!(got, case["result"], "{label}");
        if !case["final"].is_null() {
            assert_eq!(state, case["final"], "{label}: final state");
        }
    }
}
