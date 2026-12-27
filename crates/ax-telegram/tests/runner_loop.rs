//! Replays `runner_loop_cases.json` (recorded from Python by `tools/parity/gen_runner_loop_vectors.py`): the runner's thread body
//! (what it printed and logged, the error it kept) and its job loop (every report, heartbeat, checkpoint, sleep and stop, the thread
//! started, the result), over the same stand-ins.

use std::cell::RefCell;
use std::collections::VecDeque;

use ax_telegram::mover_scan::PyFault;
use ax_telegram::runner_loop::{run_job, thread_main, RunJobHost, RunnerStatus, ThreadHost, JOB_CANCELLED};
use serde_json::{json, Value};

fn cases() -> Value {
    serde_json::from_str(include_str!("runner_loop_cases.json")).unwrap()
}

fn fault(v: &Value) -> PyFault {
    PyFault { class: v[0].as_str().unwrap().into(), text: v[1].as_str().unwrap().into(), seconds: 0 }
}

struct Thread<'a> {
    case: &'a Value,
    events: RefCell<Vec<Value>>,
    error: RefCell<Option<String>>,
    finished: RefCell<bool>,
}

impl ThreadHost for Thread<'_> {
    fn load_module(&self) -> Result<Value, PyFault> {
        match self.case.get("load_error") {
            Some(e) => Err(fault(e)),
            None => Ok(self.case["preflight"].clone()),
        }
    }
    fn print(&self, line: &str) {
        self.events.borrow_mut().push(json!(["print", line]));
    }
    fn db_log(&self, text: &str, level: &str) -> bool {
        if self.case["db"] == false {
            return false;
        }
        self.events.borrow_mut().push(json!(["log", text, level]));
        true
    }
    fn startup_errors(&self) -> Vec<String> {
        self.case["startup_errors"].as_array().into_iter().flatten().map(|e| e.as_str().unwrap().to_string()).collect()
    }
    fn run_mode(&self, mode: &str) -> Result<(), PyFault> {
        self.events.borrow_mut().push(json!(["run", mode]));
        match self.case.get("end") {
            Some(e) if !e.is_null() => Err(fault(e)),
            _ => Ok(()),
        }
    }
    fn set_error(&self, error: &str) {
        *self.error.borrow_mut() = Some(error.into());
    }
    fn finish(&self) {
        *self.finished.borrow_mut() = true;
    }
}

#[test]
fn the_thread_body_matches_python() {
    for case in cases()["thread"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let host = Thread { case, events: RefCell::new(vec![]), error: RefCell::new(None), finished: RefCell::new(false) };
        thread_main(&host, "TRANSFER");
        assert_eq!(json!(*host.events.borrow()), case["events"], "{name}: events");
        assert_eq!(json!(*host.error.borrow()), case["error"], "{name}: error");
        assert!(*host.finished.borrow(), "{name}: finished");
    }
}

struct Job<'a> {
    case: &'a Value,
    events: RefCell<Vec<Value>>,
    ticks: RefCell<VecDeque<Value>>,
    status: RefCell<RunnerStatus>,
    error: RefCell<Option<String>>,
    checks: RefCell<u64>,
}

impl RunJobHost for Job<'_> {
    fn running(&self) -> bool {
        self.case["running"] == true
    }
    fn telegram_connected(&self) -> bool {
        self.case["connected"] != false
    }
    fn reset(&self) {}
    fn start(&self, mode: &str, resume_after_restart: bool, detail: &Value) {
        let job = self.case.get("job").filter(|j| !j.is_null()).cloned().unwrap_or(json!({"id": "job-1"}));
        self.events.borrow_mut().push(json!(["start", mode, resume_after_restart, detail, job["id"]]));
    }
    fn report(&self, fields: Value) {
        self.events.borrow_mut().push(json!(["report", fields]));
    }
    fn sleep(&self, seconds: f64) {
        self.events.borrow_mut().push(json!(["sleep", seconds]));
        if let Some(t) = self.ticks.borrow_mut().pop_front() {
            let s = |k: &str| t[k].as_str().unwrap_or("").to_string();
            *self.status.borrow_mut() =
                RunnerStatus { completed: t["completed"].clone(), total: t["total"].clone(), prompt: s("prompt"), live: s("live"), operation: s("operation") };
            *self.error.borrow_mut() = t["error"].as_str().map(str::to_string);
        }
    }
    fn heartbeat(&self) {
        self.events.borrow_mut().push(json!(["heartbeat"]));
    }
    fn checkpoint(&self) -> Result<(), PyFault> {
        let n = *self.checks.borrow();
        *self.checks.borrow_mut() += 1;
        self.events.borrow_mut().push(json!(["checkpoint"]));
        if self.case["cancel_at"].as_u64() == Some(n) {
            return Err(PyFault { class: JOB_CANCELLED.into(), text: String::new(), seconds: 0 });
        }
        if self.case["checkpoint_error"].as_u64() == Some(n) {
            return Err(PyFault { class: "ValueError".into(), text: "ledger closed".into(), seconds: 0 });
        }
        Ok(())
    }
    fn alive(&self) -> bool {
        !self.ticks.borrow().is_empty()
    }
    fn status(&self) -> RunnerStatus {
        self.status.borrow().clone()
    }
    fn cancel_requested(&self) -> bool {
        self.case["cancel_after"] == true
    }
    fn stop(&self) {
        self.events.borrow_mut().push(json!(["stop"]));
    }
    fn error(&self) -> Option<String> {
        self.error.borrow().clone()
    }
}

#[test]
fn the_job_loop_matches_python() {
    for case in cases()["job"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let job = case
            .get("job")
            .filter(|j| !j.is_null())
            .cloned()
            .unwrap_or(json!({"id": "job-1", "job_type": "MEDIA_MANAGER", "detail": "{\"mode\": \"DUPLICATE\"}"}));
        let host = Job {
            case,
            events: RefCell::new(vec![]),
            ticks: RefCell::new(case["ticks"].as_array().cloned().unwrap_or_default().into()),
            status: RefCell::new(RunnerStatus::default()),
            error: RefCell::new(None),
            checks: RefCell::new(0),
        };
        let result = match run_job(&host, &job) {
            Ok(()) => json!({"ok": null}),
            Err(e) => json!({"error": [e.class, e.text]}),
        };
        assert_eq!(result, case["result"], "{name}");
        assert_eq!(json!(*host.events.borrow()), case["events"], "{name}: events");
    }
}
