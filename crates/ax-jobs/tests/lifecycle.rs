//! The lifecycle monitor and the supervision of child jobs must do what Python's do. Recorded by
//! `tools/parity/gen_lifecycle_vectors.py`: the supervision answers call by call, and for the monitor a starting database, then for
//! each pass (or stop request between passes) the task cancels, the log lines, the control state and the rows.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use ax_db::jobs;
use ax_db::leases::Now;
use ax_db::rusqlite::Connection;
use ax_jobs::controls::{self, ControlState, Effect};
use ax_jobs::lifecycle::{Live, Monitor, Runner};
use ax_jobs::orchestrator::Orchestrator;
use ax_jobs::supervision::Supervision;
use serde_json::{json, Value};

mod common;
use common::{load, rows, state};

fn strings(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().map(|x| x.as_str().unwrap().to_string()).collect()).unwrap_or_default()
}

#[test]
fn supervision_like_python() {
    let cases: Value = serde_json::from_str(include_str!("lifecycle_cases.json")).unwrap();
    let mut sup = Supervision::default();
    let steps = cases["supervision"].as_array().unwrap();
    for (i, step) in steps.iter().enumerate() {
        let a = step["step"].as_array().unwrap();
        let s = |k: usize| a[k].as_str().unwrap();
        let at = format!("supervision step {i}: {a:?}");
        let answer: Result<Value, String> = match s(0) {
            "register" => sup.register(s(1), s(2), s(3), a[4].as_f64().unwrap()).map_err(|e| e.0.to_string()),
            "observe" => Ok(sup.observe(s(1), a[2].as_object().unwrap(), a[3].as_i64(), a[4].as_f64().unwrap())),
            "unregister" => {
                sup.unregister(s(1), s(2));
                Ok(Value::Null)
            }
            _ => Ok(sup.child(s(1)).map(|c| c.to_json()).unwrap_or(Value::Null)),
        };
        match answer {
            Ok(v) => assert_eq!(v, step["ok"], "{at}"),
            Err(e) => assert_eq!(json!(e), step["error"], "{at}"),
        }
    }
    assert!(steps.len() >= 28);
}

struct Tasks {
    live: BTreeSet<String>,
    all: BTreeSet<String>,
    executions: Vec<(String, String)>,
}

impl Live for Tasks {
    fn live(&self, job_id: &str) -> bool {
        self.live.contains(job_id)
    }
    fn has_task(&self, job_id: &str) -> bool {
        self.all.contains(job_id)
    }
    fn executions(&self) -> Vec<(String, String)> {
        self.executions.clone()
    }
}

fn runner_of(v: &Value) -> Runner {
    Runner {
        last_job_id: v["last_job_id"].as_str().map(str::to_string),
        running: v["running"].as_bool().unwrap_or(false),
        error: v["error"].as_str().filter(|e| !e.is_empty()).map(str::to_string),
        finished: !v["completed"].is_null() || v["seq"].as_i64().unwrap_or(0) != 0,
    }
}

#[test]
fn lifecycle_like_python() {
    let cases: Value = serde_json::from_str(include_str!("lifecycle_cases.json")).unwrap();
    let mut steps_seen = 0;
    for (name, case) in cases["lifecycle"].as_object().unwrap() {
        let c = Connection::open_in_memory().unwrap();
        ax_db::schema::create_fresh(&c).unwrap();
        load(&c, &case["start"]);
        let secs = case["secs"].as_i64().unwrap();
        jobs::set_clock_for_tests(Some(secs));
        let mono = Arc::new(Mutex::new(0.0f64));
        let m2 = mono.clone();
        let mut orch = Orchestrator::new(Box::new(move || Now { secs, micros: 0 }), Box::new(move || *m2.lock().unwrap()));
        let mut st = ControlState::default();
        let mut monitor = Monitor::default();
        let live: BTreeSet<String> = strings(&case["live"]).into_iter().collect();
        let all: BTreeSet<String> = live.iter().cloned().chain(strings(&case["finished"])).collect();
        let executions = case["executions"].as_array().unwrap().iter().map(|p| (p[0].as_str().unwrap().to_string(), p[1].as_str().unwrap().to_string())).collect();
        let mut tasks = Tasks { live, all, executions };
        let stubborn: BTreeSet<String> = strings(&case["stubborn"]).into_iter().collect();
        let mut runner = runner_of(&case["runner"]);
        for step in case["steps"].as_array().unwrap() {
            let a = step["step"].as_array().unwrap();
            let at = format!("{name}: {a:?}");
            let journal_before = rows(&c, "SELECT * FROM job_journal").len();
            let effects: Vec<Effect> = match a[0].as_str().unwrap() {
                "cancel" => {
                    let t = a[2].as_f64().unwrap();
                    *mono.lock().unwrap() = t;
                    let jid = a[1].as_str().unwrap();
                    controls::cancel(&c, &mut st, jid, tasks.live.contains(jid), t).unwrap().1
                }
                "cancel_flag" => {
                    st.cancelled.insert(a[1].as_str().unwrap().to_string());
                    Vec::new()
                }
                "runner" => {
                    runner = runner_of(&a[1]);
                    Vec::new()
                }
                _ => {
                    let t = a[1].as_f64().unwrap();
                    *mono.lock().unwrap() = t;
                    monitor.tick(&c, &mut orch, &mut st, &tasks, &runner, false, t)
                }
            };
            let (mut cancels, mut logs) = (Vec::new(), Vec::new());
            for e in &effects {
                match e {
                    Effect::CancelTask { job_id, .. } => {
                        cancels.push(job_id.clone());
                        if !stubborn.contains(job_id) {
                            tasks.live.remove(job_id);
                        }
                    }
                    Effect::Log(l) => logs.push(json!({"message": l.message, "level": l.level, "event": l.event, "job_id": l.job_id, "details": l.details})),
                    _ => {}
                }
            }
            assert_eq!(json!(cancels), step["cancels"], "{at}: task cancels");
            assert_eq!(json!(logs), step["logs"], "{at}: log lines");
            assert_eq!(json!(tasks.live), step["live"], "{at}: live tasks");
            let requested: BTreeMap<&String, &f64> = st.cancel_requested_at.iter().collect();
            let control = json!({
                "cancelled": st.cancelled, "paused_jobs": st.paused_jobs, "skip_current": st.skip_current,
                "cancel_requested_at": requested, "cancel_escalated": st.cancel_escalated,
            });
            assert_eq!(control, step["control"], "{at}: control state");
            let now = state(&c);
            for t in ["jobs", "job_executions", "resource_leases", "execution_lane_slots"] {
                assert_eq!(now[t], step[t], "{at}: table {t}");
            }
            assert_eq!(json!(now["job_journal"].as_array().unwrap()[journal_before..]), step["journal_added"], "{at}: journal");
            steps_seen += 1;
        }
        jobs::set_clock_for_tests(None);
    }
    assert!(steps_seen >= 28, "every recorded step replayed ({steps_seen})");
}
