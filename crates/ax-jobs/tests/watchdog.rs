//! Replays `watchdog_cases.json` (`tools/parity/gen_watchdog_vectors.py`): the watchdog registry and the observation helpers
//! give Python's answers.

use ax_jobs::orchestrator::parse_iso;
use ax_jobs::watchdog::{self, Entry, Policy, Registry};
use serde_json::{json, Map, Value};

fn cases() -> Value {
    serde_json::from_str(include_str!("watchdog_cases.json")).unwrap()
}

fn obj(v: &Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

fn opt_map(v: &Value) -> Option<Map<String, Value>> {
    v.as_object().cloned()
}

fn f(v: &Value) -> f64 {
    v.as_f64().unwrap()
}

fn policy(v: &Value) -> Policy {
    Policy {
        heartbeat_warn: f(&v["heartbeat_warn"]),
        heartbeat_timeout: f(&v["heartbeat_timeout"]),
        progress_warn: f(&v["progress_warn"]),
        progress_timeout: f(&v["progress_timeout"]),
        suspect_after: f(&v["suspect_after"]),
        recovery_timeout: f(&v["recovery_timeout"]),
        startup_grace: f(&v["startup_grace"]),
    }
}

fn policy_json(p: &Policy) -> Value {
    json!({
        "heartbeat_warn": p.heartbeat_warn, "heartbeat_timeout": p.heartbeat_timeout, "progress_warn": p.progress_warn,
        "progress_timeout": p.progress_timeout, "suspect_after": p.suspect_after, "recovery_timeout": p.recovery_timeout,
        "startup_grace": p.startup_grace,
    })
}

fn entry_json(e: &Entry) -> Value {
    json!({
        "name": e.name, "kind": e.kind, "started_at": e.started_at, "last_heartbeat": e.last_heartbeat, "last_progress": e.last_progress,
        "last_activity": e.last_activity, "heartbeat_count": e.heartbeat_count, "progress_count": e.progress_count,
        "consecutive_failures": e.consecutive_failures, "state": e.state, "last_reason": e.last_reason, "last_action": e.last_action,
        "last_action_at": e.last_action_at, "recovery_generation": e.recovery_generation, "metadata": e.metadata, "policy": policy_json(&e.policy),
    })
}

#[test]
fn the_registry_keeps_pythons_clocks_and_states() {
    let all = cases();
    let mut steps_seen = 0;
    for (name, steps) in all["registry"].as_object().unwrap() {
        let mut reg = Registry::default();
        for (i, rec) in steps.as_array().unwrap().iter().enumerate() {
            let step = rec["step"].as_array().unwrap();
            let op = step[0].as_str().unwrap();
            let a = &step[1..];
            let s = |k: usize| a[k].as_str().unwrap();
            let now = a.last().and_then(Value::as_f64).unwrap_or(0.0);
            let mut answer = Value::Null;
            match op {
                "register_job" => reg.register_job(s(0), &a[1], a[2].as_bool().unwrap(), now),
                "register" => {
                    let p = (!a[2].is_null()).then(|| policy(&a[2]));
                    reg.register(s(0), s(1), p, obj(&a[3]), now);
                }
                "heartbeat" => reg.heartbeat(s(0), a[1].as_bool().unwrap(), a[2].as_bool().unwrap(), s(3), opt_map(&a[4]).as_ref(), now),
                "progress" => reg.progress(s(0), s(1), opt_map(&a[2]).as_ref(), now),
                "fail" => reg.fail(s(0), s(1), opt_map(&a[2]).as_ref(), now),
                "mark_action" => reg.mark_action(s(0), s(1), now),
                "unregister" => reg.unregister(s(0)),
                "evaluate" => answer = reg.evaluate(s(0), now, a[1].as_f64(), a[2].as_bool().unwrap()),
                "snapshot" => answer = Value::Array(reg.snapshot(now)),
                other => panic!("unknown step {other}"),
            }
            let at = format!("{name} step {i} {step:?}");
            assert_eq!(answer, rec["answer"], "answer, {at}");
            let entries: Vec<Value> = reg.entries().iter().map(entry_json).collect();
            assert_eq!(Value::Array(entries), rec["entries"], "entries, {at}");
            steps_seen += 1;
        }
    }
    assert!(steps_seen >= 90, "every recorded step replayed ({steps_seen})");
}

#[test]
fn the_observations_match_python() {
    let all = cases();
    for c in all["waiting_operation"].as_array().unwrap() {
        assert_eq!(json!(watchdog::waiting_operation(&obj(&c["job"]))), c["answer"], "waiting {}", c["job"]);
    }
    let pipelines = all["pipelines"].as_array().unwrap().clone();
    for c in all["pipeline_job_ids"].as_array().unwrap() {
        let got = watchdog::active_blocking_age(watchdog::pipeline_for(&pipelines, c["job_id"].as_str().unwrap()));
        assert_eq!(json!(got), c["answer"], "pipeline {}", c["job_id"]);
    }
    assert_eq!(json!(watchdog::active_blocking_age(None)), all["pipeline_snapshot_raises"]);
    for c in all["active_blocking_age"].as_array().unwrap() {
        let obs = c["observation"].as_object();
        assert_eq!(json!(watchdog::active_blocking_age(obs)), c["answer"], "blocking {}", c["observation"]);
    }
    for c in all["job_detail"].as_array().unwrap() {
        assert_eq!(Value::Object(watchdog::job_detail(&obj(&c["job"]))), c["answer"], "detail {}", c["job"]);
    }
    for c in all["parent_job_id"].as_array().unwrap() {
        let record = c["supervised"].clone();
        let lookup = |_: &str| if record == json!("raise") { None } else { Some(record.clone()) };
        assert_eq!(json!(watchdog::parent_job_id(&obj(&c["job"]), &lookup)), c["answer"], "parent {}", c["job"]);
    }
    let live = &all["execution_is_live"];
    let now = parse_iso(live["now"].as_str().unwrap()).unwrap();
    for c in live["cases"].as_array().unwrap() {
        let alive = |v: &Value| v == &json!(true);
        let got = watchdog::execution_is_live(&obj(&c["job"]), alive(&c["task"]), alive(&c["process"]), Some(&c["execution"]), now);
        assert_eq!(json!(got), c["answer"], "live {c}");
    }
    for c in all["idle_for_operator"].as_array().unwrap() {
        let process = c["process"].as_bool();
        let runner = (!c["runner"].is_null()).then_some(&c["runner"]);
        let got = watchdog::idle_for_operator(c["job_id"].as_str().unwrap(), &obj(&c["job"]), process, runner);
        assert_eq!(json!(got), c["answer"], "idle {c}");
    }
    for (t, p) in all["policies"].as_object().unwrap() {
        assert_eq!(policy_json(&watchdog::policy_for(t)), *p, "policy {t}");
    }
    for c in all["grace"].as_array().unwrap() {
        assert_eq!(json!(watchdog::unrecovered_grace_seconds(f(&c[0]))), c[1], "grace {c}");
    }
}
