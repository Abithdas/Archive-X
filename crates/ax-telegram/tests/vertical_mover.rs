//! Replays `vertical_mover_cases.json` (recorded from Python by `tools/parity/gen_vertical_mover_vectors.py`): the vertical mobile
//! mover's entry, from its questions to its plan, its moves and its summary.

use std::cell::RefCell;

use ax_telegram::mover_scan::PyFault;
use ax_telegram::organizer::{OrgFile, OrgMsg};
use ax_telegram::smart_router::RouterMsg;
use ax_telegram::transfer_rules::media_mode_key;
use ax_telegram::transfer_setup::TransferChannel;
use ax_telegram::vertical_archiver::{DimsInput, RawAttr};
use ax_telegram::vertical_mover::{vertical_mobile_mover_main, VerticalMoverHost};
use serde_json::{json, Value};

const CASES: &str = include_str!("vertical_mover_cases.json");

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

struct Host {
    case: Value,
    all: Value,
    calls: RefCell<Vec<Value>>,
    inputs: RefCell<Vec<Value>>,
    answers: RefCell<Vec<Value>>,
    choices: RefCell<Vec<i64>>,
}

impl Host {
    fn call(&self, v: Value) {
        self.calls.borrow_mut().push(v);
    }
    fn fault(&self, name: &str) -> Result<(), PyFault> {
        match self.case["faults"].get(name) {
            Some(f) => Err(PyFault { class: f["class"].as_str().unwrap().into(), text: f["text"].as_str().unwrap().into(), seconds: 0 }),
            None => Ok(()),
        }
    }
    fn channel(&self, id: i64) -> TransferChannel {
        let e = &self.all["entities"][id.to_string()];
        TransferChannel { raw_id: id, marked: e["marked"].as_str().unwrap().into(), title: e["title"].as_str().unwrap().into() }
    }
}

impl VerticalMoverHost for Host {
    fn print(&self, line: &str) {
        self.call(json!(["print", line]));
    }
    fn input(&self, prompt: &str) -> Result<String, PyFault> {
        self.call(json!(["input", prompt]));
        let mut i = self.inputs.borrow_mut();
        Ok(if i.is_empty() { String::new() } else { i.remove(0).as_str().unwrap().to_string() })
    }
    fn load_state(&self) -> Value {
        self.case.get("saved").cloned().unwrap_or(json!({}))
    }
    fn save_state(&self, state: &Value) {
        self.call(json!(["save_state", state]));
    }
    fn state_file(&self) -> String {
        self.all["state_file"].as_str().unwrap().into()
    }
    fn login(&self) -> Result<(), PyFault> {
        self.call(json!(["login"]));
        self.fault("login")
    }
    fn get_me(&self) -> Result<(Option<String>, Option<String>), PyFault> {
        self.call(json!(["get_me"]));
        let me = self.case.get("me").cloned().unwrap_or(json!({"first_name": "Ann", "username": "ann"}));
        Ok((me["first_name"].as_str().map(str::to_string), me["username"].as_str().map(str::to_string)))
    }
    fn load_catalog(&self) -> Result<(), PyFault> {
        self.call(json!(["load_catalog"]));
        Ok(())
    }
    fn choose_channel(&self, label: &str, show_catalog: bool) -> Result<TransferChannel, PyFault> {
        self.call(json!(["choose", label, show_catalog]));
        Ok(self.channel(self.choices.borrow_mut().remove(0)))
    }
    fn ask_yes_no(&self, prompt: &str, default: bool) -> Result<bool, PyFault> {
        self.call(json!(["ask_yes_no", prompt, default]));
        let asked = self.calls.borrow().iter().filter(|c| c[0] == "ask_yes_no").count();
        self.fault(&format!("ask:{asked}"))?;
        let mut a = self.answers.borrow_mut();
        Ok(if a.is_empty() { true } else { a.remove(0) == true })
    }
    fn scan(&self, source: &TransferChannel, source_mode: &str) -> Result<Vec<RouterMsg>, PyFault> {
        self.call(json!(["scan", source.raw_id, source_mode]));
        self.fault("scan")?;
        Ok(self.case["messages"].as_array().unwrap().iter().filter_map(msg).collect())
    }
    fn process_one(&self, source: &TransferChannel, destination: &TransferChannel, message: &RouterMsg, state: &mut Value) -> Result<bool, PyFault> {
        let id = message.msg.id;
        self.call(json!(["process_one", source.raw_id, destination.raw_id, id]));
        self.fault(&format!("process:{id}"))?;
        let ok = self.case["results"].get(id.to_string()) != Some(&json!(false));
        if ok {
            let modes = (state["source_mode"].as_str().unwrap().to_string(), state["destination_mode"].as_str().unwrap().to_string());
            let key = media_mode_key(&source.marked, &destination.marked, &json!(id), &modes.0, &modes.1).unwrap();
            state["items"][key] = json!({"status": "COMPLETE", "source_deleted": true});
        }
        Ok(ok)
    }
    fn disconnect(&self) {
        self.call(json!(["disconnect"]));
    }
}

#[test]
fn mover_matches_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let app = (all["app"][0].as_str().unwrap(), all["app"][1].as_str().unwrap());
    for case in all["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let host = Host {
            case: case.clone(),
            all: all.clone(),
            calls: RefCell::new(vec![]),
            inputs: RefCell::new(case["inputs"].as_array().cloned().unwrap_or(vec![json!("1"), json!("1")])),
            answers: RefCell::new(case["answers"].as_array().cloned().unwrap_or(vec![json!(true), json!(true)])),
            choices: RefCell::new(case["choices"].as_array().map(|c| c.iter().map(|x| x.as_i64().unwrap()).collect()).unwrap_or(vec![5001, 6001])),
        };
        let errors: Vec<String> = case["startup_errors"].as_array().map(|e| e.iter().map(|x| x.as_str().unwrap().to_string()).collect()).unwrap_or_default();
        let got = match vertical_mobile_mover_main(&host, &errors, app) {
            Ok(()) => json!({"ok": true}),
            Err(e) => json!({"error": [e.class, e.text]}),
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
