//! Replays `transfer_prepare_cases.json` (recorded from Python by `tools/parity/gen_transfer_prepare_vectors.py`): a transfer's
//! preparation child job, made new or resumed, handed to the job manager and waited for.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

use ax_telegram::mover_scan::PyFault;
use ax_telegram::transfer_prepare::{run_metadata_child_job, ChildJobHost, ChildJobRequest};
use serde_json::{json, Value};

const CASES: &str = include_str!("transfer_prepare_cases.json");

fn fault(v: &Value) -> PyFault {
    PyFault { class: v["class"].as_str().unwrap().into(), text: v["text"].as_str().unwrap().into(), seconds: 0 }
}

struct Host {
    case: Value,
    calls: RefCell<Vec<Value>>,
    jobs: RefCell<BTreeMap<String, Value>>,
    polls: RefCell<BTreeMap<String, Vec<Value>>>,
    created: Cell<u32>,
    checkpoints: Cell<u64>,
}

impl Host {
    fn call(&self, v: Value) {
        self.calls.borrow_mut().push(v);
    }
    fn fail(&self, key: &str) -> Result<(), PyFault> {
        match self.case["fail"].get(key) {
            Some(e) => Err(fault(e)),
            None => Ok(()),
        }
    }
}

impl ChildJobHost for Host {
    fn get_job(&self, id: &str) -> Result<Option<Value>, PyFault> {
        self.call(json!(["get_job", id]));
        self.fail(&format!("get_job:{id}"))?;
        if let Some(row) = self.polls.borrow_mut().get_mut(id).filter(|q| !q.is_empty()).map(|q| q.remove(0)) {
            self.jobs.borrow_mut().insert(id.into(), row.clone());
            return Ok(Some(row).filter(|r| !r.is_null()));
        }
        Ok(self.jobs.borrow().get(id).cloned().filter(|r| !r.is_null()))
    }
    fn create_job(&self, kind: &str, target: &str, detail: &str) -> Result<String, PyFault> {
        self.created.set(self.created.get() + 1);
        self.call(json!(["create_job", kind, target, "", false, detail]));
        self.fail("create_job")?;
        let id = format!("C{}", self.created.get());
        self.jobs.borrow_mut().insert(id.clone(), json!({"status": "QUEUED", "detail": detail}));
        Ok(id)
    }
    fn set_job_detail(&self, id: &str, detail: &str) -> Result<(), PyFault> {
        self.call(json!(["update_job", id, {"detail": detail}]));
        self.fail("update_job:detail")
    }
    fn set_job_operation(&self, id: &str, text: &str) -> Result<(), PyFault> {
        self.call(json!(["update_job", id, {"current_operation": text}]));
        self.fail("update_job:current_operation")
    }
    fn log(&self, text: &str, level: &str, event: &str) {
        self.call(json!(["log", text, level, event, self.case.get("parent").cloned().unwrap_or(json!("P1"))]));
    }
    fn has_manager(&self) -> bool {
        self.case["no_manager"] != true && self.case["no_loop"] != true
    }
    fn submit(&self, id: &str) {
        self.call(json!(["submit", id]));
    }
    fn checkpoint(&self) -> Result<(), PyFault> {
        self.checkpoints.set(self.checkpoints.get() + 1);
        self.call(json!(["checkpoint"]));
        if self.case["stop_at"].as_u64() == Some(self.checkpoints.get()) {
            return Err(PyFault { class: "RuntimeError".into(), text: "Telegram Transfer stopped by the operator".into(), seconds: 0 });
        }
        Ok(())
    }
    fn sleep(&self, seconds: f64) {
        self.call(json!(["sleep", seconds]));
    }
}

#[test]
fn child_job_matches_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let jobs = case.get("jobs").cloned().unwrap_or(json!({"P1": {"status": "RUNNING", "detail": "{}"}}));
        let polls = case["polls"].as_object().map(|p| p.iter().map(|(k, v)| (k.clone(), v.as_array().unwrap().clone())).collect()).unwrap_or_default();
        let host = Host {
            case: case.clone(),
            calls: RefCell::new(vec![]),
            jobs: RefCell::new(jobs.as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
            polls: RefCell::new(polls),
            created: Cell::new(0),
            checkpoints: Cell::new(0),
        };
        let parent = case.get("parent").cloned().unwrap_or(json!("P1"));
        let channels = case.get("channels").cloned().unwrap_or(json!(["-1002", -1003]));
        let stages: Vec<String> = case.get("stages").cloned().unwrap_or(json!(["inventory"])).as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
        let existing = case.get("existing").cloned().unwrap_or(Value::Null);
        let request = ChildJobRequest {
            parent_job_id: &parent,
            channel_ids: channels.as_array().unwrap(),
            stages: &stages,
            label: case["prep_label"].as_str().unwrap_or("Inventory"),
            existing_job_id: &existing,
        };
        let got = match run_metadata_child_job(&host, &request) {
            Ok(id) => json!({"ok": id}),
            Err(e) => json!({"error": [e.class, e.text]}),
        };
        assert_eq!(Value::Array(host.calls.borrow().clone()), case["calls"], "{label}: calls");
        assert_eq!(got, case["result"], "{label}");
    }
}
