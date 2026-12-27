//! Replays `smart_auto_cases.json` (recorded from Python by `tools/parity/gen_smart_auto_vectors.py`): Smart Auto's choices, question
//! and phases, and which entry each workflow mode runs.

use std::cell::RefCell;
use std::collections::BTreeSet;

use ax_telegram::duplicate_finder::Chan;
use ax_telegram::smart_auto::{unified_smart_auto_main, workflow_entry, AutoChannels, SmartAutoHost};
use ax_telegram::thumbnail_capture::PyError;
use serde_json::{json, Map, Value};

const CASES: &str = include_str!("smart_auto_cases.json");

struct Host {
    case: Value,
    chans: Value,
    calls: RefCell<Vec<Value>>,
    answers: RefCell<Vec<Value>>,
    choices: RefCell<Vec<i64>>,
}

impl Host {
    fn call(&self, v: Value) {
        self.calls.borrow_mut().push(v);
    }
    fn fault(&self, name: &str) -> Result<(), PyError> {
        match self.case["faults"].get(name) {
            Some(f) => Err((f["class"].as_str().unwrap().into(), f["text"].as_str().unwrap().into())),
            None => Ok(()),
        }
    }
    fn chan(&self, id: i64) -> Chan {
        let c = &self.chans[id.to_string()];
        Chan { id, title: c[0].as_str().map(str::to_string), username: c[1].as_str().map(str::to_string) }
    }
    fn phase(&self, name: &str, channels: &AutoChannels) -> Result<(), PyError> {
        let mut rec = Map::new();
        rec.insert("source".into(), json!(channels.source.id));
        match name {
            "smart_router" => {
                let d: Map<String, Value> = channels.destinations.iter().map(|(r, c)| (r.to_string(), json!(c.id))).collect();
                rec.insert("destinations_override".into(), Value::Object(d));
            }
            "organizer" => {
                rec.insert("repair_override".into(), json!(channels.repair.id));
                rec.insert("trash_override".into(), json!(channels.trash.id));
            }
            _ => {
                rec.insert("trash_override".into(), json!(channels.trash.id));
            }
        }
        self.call(json!([name, rec]));
        self.fault(name)
    }
}

impl SmartAutoHost for Host {
    fn print(&self, line: &str) {
        self.call(json!(["print", line]));
    }
    fn login(&self) -> Result<(), PyError> {
        self.call(json!(["login"]));
        self.fault("login")
    }
    fn get_me(&self) -> Result<(Option<String>, Option<String>), PyError> {
        self.call(json!(["get_me"]));
        let me = self.case.get("me").cloned().unwrap_or(json!({"first_name": "Ann", "username": "ann"}));
        Ok((me["first_name"].as_str().map(str::to_string), me["username"].as_str().map(str::to_string)))
    }
    fn load_catalog(&self) -> Result<(), PyError> {
        self.call(json!(["load_catalog"]));
        Ok(())
    }
    fn choose_channel(&self, label: &str, blocked: &BTreeSet<i64>, source_id: Option<i64>, show_catalog: bool) -> Result<Chan, PyError> {
        self.call(json!(["choose", label, blocked, source_id, show_catalog]));
        self.fault(&format!("choose:{label}"))?;
        Ok(self.chan(self.choices.borrow_mut().remove(0)))
    }
    fn ask_yes_no(&self, prompt: &str, default: bool) -> Result<bool, PyError> {
        self.call(json!(["ask_yes_no", prompt, default]));
        Ok(self.answers.borrow_mut().remove(0) == true)
    }
    fn smart_router(&self, channels: &AutoChannels) -> Result<(), PyError> {
        self.phase("smart_router", channels)
    }
    fn organizer(&self, channels: &AutoChannels) -> Result<(), PyError> {
        self.phase("organizer", channels)
    }
    fn duplicate_finder(&self, channels: &AutoChannels) -> Result<(), PyError> {
        self.phase("duplicate_finder", channels)
    }
    fn disconnect(&self) {
        self.call(json!(["disconnect"]));
    }
}

#[test]
fn smart_auto_matches_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["auto"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let ids = case.get("choices").unwrap_or(&all["choices"]);
        let host = Host {
            case: case.clone(),
            chans: all["chans"].clone(),
            calls: RefCell::new(vec![]),
            answers: RefCell::new(case["answers"].as_array().cloned().unwrap_or(vec![json!(true)])),
            choices: RefCell::new(ids.as_array().unwrap().iter().map(|x| x.as_i64().unwrap()).collect()),
        };
        let got = match unified_smart_auto_main(&host) {
            Ok(()) => json!({"ok": true}),
            Err((class, text)) => json!({"error": [class, text]}),
        };
        let calls = host.calls.borrow();
        let expected = case["calls"].as_array().unwrap();
        for (i, (g, e)) in calls.iter().zip(expected).enumerate() {
            assert_eq!(g, e, "{label}: call {i}");
        }
        assert_eq!(calls.len(), expected.len(), "{label}: number of calls");
        assert_eq!(got, case["result"], "{label}");
    }
}

#[test]
fn workflow_modes_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["modes"].as_array().unwrap() {
        let mode = case["mode"].as_str().unwrap();
        let got = match workflow_entry(mode) {
            Ok((entry, any, printed)) => json!({"ok": format!("{entry:?}"), "any_orientation": any, "printed": printed}),
            Err((class, text)) => json!({"error": [class, text]}),
        };
        assert_eq!(got, case["result"], "mode {mode:?}");
    }
}
