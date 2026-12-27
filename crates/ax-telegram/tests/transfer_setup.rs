//! Replays `transfer_setup_cases.json` (recorded from Python by `tools/parity/gen_transfer_setup_vectors.py`): a transfer job's setup,
//! configured by the Transfer Manager, resumed or asked for at the terminal, with its channels put under their marked ids.

use std::cell::RefCell;

use ax_telegram::mover_scan::PyFault;
use ax_telegram::transfer_setup::{setup_transfer, SetupHost, SetupRequest, TransferChannel};
use serde_json::{json, Value};

const CASES: &str = include_str!("transfer_setup_cases.json");

fn fault(v: &Value) -> PyFault {
    PyFault { class: v["class"].as_str().unwrap().into(), text: v["text"].as_str().unwrap().into(), seconds: 0 }
}

struct Host {
    case: Value,
    entities: Value,
    calls: RefCell<Vec<Value>>,
    inputs: RefCell<Vec<Value>>,
    answers: RefCell<Vec<Value>>,
    choices: RefCell<Vec<Value>>,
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

impl SetupHost for Host {
    fn print(&self, line: &str) {
        self.call(json!(["print", line]));
    }
    fn input(&self, prompt: &str) -> String {
        self.call(json!(["input", prompt]));
        self.inputs.borrow_mut().remove(0).as_str().unwrap().to_string()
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
    fn state_load(&self, resume: bool) -> Result<Value, PyFault> {
        self.call(json!(["state_load", resume]));
        let key = if resume { "saved" } else { "fresh" };
        // The text keeps the state's own key order (the case file sorts its keys).
        Ok(self.case[format!("{key}_text")].as_str().map(|t| serde_json::from_str(t).unwrap()).unwrap_or(json!({"items": {}})))
    }
    fn state_save(&self, state: &Value) -> Result<(), PyFault> {
        self.call(json!(["state_save", state]));
        Ok(())
    }
    fn load_config(&self) -> Value {
        self.case.get("config_file").cloned().unwrap_or(json!({"api_id": 1}))
    }
    fn login(&self, config: &Value) -> Result<(), PyFault> {
        self.call(json!(["login", config]));
        match self.case["fail"].get("login") {
            Some(e) => Err(fault(e)),
            None => Ok(()),
        }
    }
    fn resolve_saved_entity(&self, id: i64) -> Result<TransferChannel, PyFault> {
        self.call(json!(["resolve", id]));
        self.channel(id).ok_or_else(|| PyFault { class: "ValueError".into(), text: format!("no channel {id}"), seconds: 0 })
    }
    fn load_channel_catalog(&self) -> Result<(), PyFault> {
        self.call(json!(["load_channel_catalog"]));
        Ok(())
    }
    fn choose_channel(&self, label: &str, blocked: &[i64], show_catalog: bool) -> Result<TransferChannel, PyFault> {
        self.call(json!(["choose", label, blocked, show_catalog]));
        let id = self.choices.borrow_mut().remove(0).as_i64().unwrap();
        Ok(self.channel(id).unwrap())
    }
    fn has_db(&self) -> bool {
        self.case["db"] != false
    }
    fn rekey(&self, raw: &str, marked: &str) -> Result<Vec<(String, Value)>, PyFault> {
        self.call(json!(["rekey", raw, marked]));
        let got = self.case["rekey"].get(raw).cloned().unwrap_or(json!({}));
        if let Some(e) = got.get("error") {
            return Err(fault(e));
        }
        Ok(got.as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.clone())).collect())
    }
    fn log(&self, text: &str, level: &str) {
        self.call(json!(["log", text, level]));
    }
    fn get_job(&self, id: &str) -> Result<Option<Value>, PyFault> {
        self.call(json!(["get_job", id]));
        if let Some(e) = self.case["fail"].get(format!("get_job:{id}")) {
            return Err(fault(e));
        }
        Ok(self.case["jobs"].get(id).cloned())
    }
}

#[test]
fn setup_matches_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let list = |k: &str| RefCell::new(case[k].as_array().cloned().unwrap_or_default());
        let host =
            Host { case: case.clone(), entities: all["entities"].clone(), calls: RefCell::new(vec![]), inputs: list("inputs"), answers: list("answers"), choices: list("choices") };
        let errors: Vec<String> = case["startup_errors"].as_array().map(|a| a.iter().map(|e| e.as_str().unwrap().to_string()).collect()).unwrap_or_default();
        let job_id = case.get("job_id").cloned().unwrap_or(json!("J1"));
        let resume = case.get("resume").cloned().unwrap_or(Value::Null);
        let detail = case.get("detail").cloned().unwrap_or(Value::Null);
        let request = SetupRequest { job_id: &job_id, resume_job_id: &resume, job_detail: &detail, startup_errors: &errors };
        let got = match setup_transfer(&host, &request) {
            Ok(None) => json!({"stopped": true}),
            Ok(Some((s, state))) => {
                let marked: Vec<&str> = s.identity.iter().map(|c| c.marked.as_str()).collect();
                json!({"ready": {
                    "source_mode": s.source_mode, "destination_mode": s.destination_mode, "orientation": s.orientation,
                    "resolution_filter": s.resolution_filter, "max_minutes": s.max_minutes, "source_count": s.source_count,
                    "duplicate_policy": s.duplicate_policy, "cover_policy": s.cover_policy,
                    "sources": s.sources.iter().map(|c| c.raw_id).collect::<Vec<_>>(), "destination": s.destination.raw_id,
                    "identity": marked, "can_resume": s.can_resume, "app_managed": s.app_managed, "inventory_channels": marked, "state": state,
                    "orders": state.as_object().unwrap().iter().filter_map(|(k, v)| v.as_object().map(|o| (k.clone(), json!(o.keys().collect::<Vec<_>>())))).collect::<serde_json::Map<_, _>>(),
                }})
            }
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
