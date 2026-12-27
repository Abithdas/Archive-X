//! Replays `manager_progress_cases.json` (recorded from Python by `tools/parity/gen_manager_progress_vectors.py`): the conversion and
//! download reporters, the terminal printers and `ask_nonempty`, sample by sample on the recorded clock.

use std::cell::RefCell;

use ax_telegram::manager_progress::{ask_nonempty, upload_status_line, ConversionProgress, DownloadProgress, ProgressPrinter, ProgressSink};
use serde_json::{json, Value};

const CASES: &str = include_str!("manager_progress_cases.json");

struct Sink {
    runner: bool,
    calls: RefCell<Vec<Value>>,
}

impl ProgressSink for Sink {
    fn print(&self, line: &str, end: &str) {
        self.calls.borrow_mut().push(json!(["print", line, end]));
    }
    fn runner_line(&self, line: &str) {
        if self.runner {
            self.calls.borrow_mut().push(json!(["runner", line, line]));
        }
    }
    fn telemetry(&self, job_id: &str, telemetry: &Value, min_interval: f64) {
        self.calls.borrow_mut().push(json!(["telemetry", job_id, telemetry, min_interval]));
    }
    fn db_log(&self, text: &str, level: &str, event: &str, job_id: Option<&str>, operation: &str, details: &Value) {
        self.calls.borrow_mut().push(json!(["log", text, level, event, job_id, operation, details]));
    }
}

#[test]
fn reporters_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let sink = Sink { runner: case["runner"] != false, calls: RefCell::new(vec![]) };
        let start = case["start"].as_f64().unwrap_or(1000.0);
        let has_db = case["db"] != false;
        let job = case["job"].as_str().or(case["global_job"].as_str());
        let name = case["name"].as_str();
        let steps = case["steps"].as_array().cloned().unwrap_or_default();
        let now = |s: &Value| s.as_array().unwrap().last().unwrap().as_f64().unwrap();
        match case["kind"].as_str().unwrap() {
            "convert" => {
                let mut p = ConversionProgress::new(name, has_db, job, start);
                for s in &steps {
                    p.update(&sink, s[1].as_f64().unwrap(), now(s));
                }
            }
            "download" => {
                let mut p = DownloadProgress::new(name, has_db, job, start);
                for s in &steps {
                    match s[0].as_str().unwrap() {
                        "d" => p.progress(&sink, s[1].as_i64().unwrap(), s[2].as_i64().unwrap(), now(s)),
                        "s" => p.status(&sink, s[1].as_str().unwrap(), s[2].as_i64().unwrap()),
                        _ => p.complete(&sink, s[1].as_i64(), now(s)),
                    }
                }
            }
            "printer" => {
                let mut p = ProgressPrinter::new(label, case["with_rate"] == true, start);
                for s in &steps {
                    if let Some(line) = p.line(s[1].as_i64().unwrap(), s[2].as_i64().unwrap(), now(s)) {
                        sink.print(&line, "");
                    }
                }
            }
            "status" => {
                for s in &steps {
                    sink.print(&upload_status_line(label, s[1].as_str().unwrap()), "\n");
                }
            }
            _ => {
                let mut answers = case["answers"].as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_string());
                let got = ask_nonempty(
                    |prompt| {
                        sink.calls.borrow_mut().push(json!(["input", prompt]));
                        Ok::<_, ()>(answers.next().unwrap())
                    },
                    case["prompt"].as_str().unwrap(),
                )
                .unwrap();
                sink.calls.borrow_mut().push(json!(["result", got]));
            }
        }
        let calls = sink.calls.borrow();
        let expected = case["calls"].as_array().unwrap();
        for (i, (g, e)) in calls.iter().zip(expected).enumerate() {
            assert_eq!(g, e, "{label}: call {i}");
        }
        assert_eq!(calls.len(), expected.len(), "{label}: number of calls");
    }
}
