//! Replays `watchdog_supervisor_cases.json` (`tools/parity/gen_watchdog_supervisor_vectors.py`): the supervisor's passes over
//! the same world as Python's give the same calls, answers and state.

use ax_jobs::orchestrator::parse_iso;
use ax_jobs::recovery::LogLine;
use ax_jobs::watchdog::Entry;
use ax_jobs::watchdog_supervisor::{Manager, Settings, Supervisor, Telegram};
use serde_json::{json, Map, Value};

type Row = Map<String, Value>;

struct World {
    w: Value,
    calls: Vec<Value>,
}

impl World {
    fn get(&self, key: &str, id: &str) -> Option<&Value> {
        self.w[key].as_object().and_then(|o| o.get(id))
    }
}

impl Manager for World {
    fn active_jobs(&mut self) -> Vec<Row> {
        self.w["active"].as_array().unwrap().iter().map(|j| j.as_object().unwrap().clone()).collect()
    }
    fn get_job(&mut self, job_id: &str) -> Option<Row> {
        if let Some(v) = self.get("jobs", job_id) {
            return v.as_object().cloned();
        }
        self.w["active"].as_array().unwrap().iter().find(|j| j["id"] == json!(job_id)).and_then(|j| j.as_object().cloned())
    }
    fn latest_activity_id(&mut self, job_id: &str) -> Option<Value> {
        match self.get("activity", job_id) {
            Some(v) if v == &json!("raise") => None,
            Some(v) => Some(v.clone()),
            None => Some(Value::Null),
        }
    }
    fn pipelines(&self) -> Vec<Value> {
        self.w["pipelines"].as_array().unwrap().clone()
    }
    fn task_alive(&self, job_id: &str) -> bool {
        self.get("tasks", job_id) == Some(&json!(true))
    }
    fn process_alive(&self, job_id: &str) -> Option<bool> {
        self.get("processes", job_id).map(|v| v == &json!(true))
    }
    fn execution(&self, job_id: &str) -> Option<Value> {
        self.get("executions", job_id).cloned()
    }
    fn supervised_child(&self, job_id: &str) -> Option<Value> {
        match self.get("supervised", job_id) {
            Some(v) if v == &json!("raise") => None,
            Some(v) => Some(v.clone()),
            None => Some(Value::Null),
        }
    }
    fn runner(&self) -> Option<Value> {
        Some(self.w["runner"].clone()).filter(|r| !r.is_null())
    }
    fn telegram(&self) -> Option<Telegram> {
        let tg = &self.w["telegram"];
        if tg.is_null() {
            return None;
        }
        let client = tg["client"].as_str().unwrap();
        Some(Telegram { connected: tg["connected"] == json!(true), client_connected: client == "connected" || client == "plain", status_text: tg["status_text"].clone() })
    }
    fn now_us(&self) -> i128 {
        parse_iso(self.w["now_utc"].as_str().unwrap()).unwrap()
    }
    fn loop_stalled_since(&self, t: f64) -> bool {
        self.w["stalled"] == json!(true) || self.w["stall_end"].as_f64().is_some_and(|end| end >= t)
    }
    fn stop_unrecovered(&mut self, job_id: &str, reason: &str) -> Result<bool, String> {
        self.calls.push(json!({"stop": job_id, "reason": reason}));
        match self.get("stop", job_id).cloned() {
            Some(v) if v == json!("raise") => Err("RuntimeError: stop failed".into()),
            Some(v) => Ok(v == json!(true)),
            None => Ok(true),
        }
    }
    fn cancel(&mut self, job_id: &str) -> Result<(), String> {
        self.calls.push(json!({"cancel": job_id}));
        if self.get("cancel", job_id) == Some(&json!("raise")) {
            return Err("RuntimeError: cancel failed".into());
        }
        Ok(())
    }
    fn update_job(&mut self, job_id: &str, fields: Row) {
        self.calls.push(json!({"update_job": job_id, "fields": fields}));
    }
    fn log(&mut self, l: LogLine) {
        self.calls.push(json!({"log": {"message": l.message, "level": l.level, "event": l.event, "job_id": l.job_id, "details": l.details}}));
    }
}

fn entry_json(e: &Entry) -> Value {
    let p = &e.policy;
    json!({
        "name": e.name, "kind": e.kind, "started_at": e.started_at, "last_heartbeat": e.last_heartbeat, "last_progress": e.last_progress,
        "last_activity": e.last_activity, "heartbeat_count": e.heartbeat_count, "progress_count": e.progress_count,
        "consecutive_failures": e.consecutive_failures, "state": e.state, "last_reason": e.last_reason, "last_action": e.last_action,
        "last_action_at": e.last_action_at, "recovery_generation": e.recovery_generation, "metadata": e.metadata,
        "policy": {
            "heartbeat_warn": p.heartbeat_warn, "heartbeat_timeout": p.heartbeat_timeout, "progress_warn": p.progress_warn,
            "progress_timeout": p.progress_timeout, "suspect_after": p.suspect_after, "recovery_timeout": p.recovery_timeout,
            "startup_grace": p.startup_grace,
        },
    })
}

fn state(s: &Supervisor) -> Value {
    json!({
        "entries": s.registry.entries().iter().map(entry_json).collect::<Vec<_>>(),
        "last_recovery": s.last_recovery, "last_alert": s.last_alert, "unhealthy_since": s.unhealthy_since,
        "independent_unhealthy_since": s.independent_unhealthy_since,
        "independent_stop_requested": s.independent_stop_requested,
        "active_jobs_cache": s.active_jobs_cache.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
        "parent_child_observations": s.parent_child_observations,
        "restart_pending": s.restart_pending, "last_task_recovery_mono": s.last_task_recovery_mono,
        "last_loop_heartbeat_mono": s.last_loop_heartbeat_mono, "last_loop_heartbeat_wall": s.last_loop_heartbeat_wall,
        "last_supervisor_heartbeat_mono": s.last_supervisor_heartbeat_mono, "last_supervisor_heartbeat_wall": s.last_supervisor_heartbeat_wall,
        "last_supervisor_success_mono": s.last_supervisor_success_mono, "last_supervisor_success_wall": s.last_supervisor_success_wall,
        "supervisor_error_count": s.supervisor_error_count, "last_supervisor_error": s.last_supervisor_error,
    })
}

#[test]
fn the_supervisor_does_what_python_did() {
    let all: Value = serde_json::from_str(include_str!("watchdog_supervisor_cases.json")).unwrap();
    let mut steps_seen = 0;
    for (name, sc) in all.as_object().unwrap() {
        let (mut mono, mut wall) = (sc["start"][0].as_f64().unwrap(), sc["start"][1].as_f64().unwrap());
        let mut world = World { w: sc["world"].clone(), calls: Vec::new() };
        let mut sup = Supervisor::new(Settings::default(), mono, wall);
        for (i, rec) in sc["steps"].as_array().unwrap().iter().enumerate() {
            let step = rec["step"].as_array().unwrap();
            let a = &step[1..];
            world.calls.clear();
            let mut answer = Value::Null;
            match step[0].as_str().unwrap() {
                "world" => {
                    for (k, v) in a[0].as_object().unwrap() {
                        world.w[k] = v.clone();
                    }
                }
                "clock" => (mono, wall) = (a[0].as_f64().unwrap(), a[1].as_f64().unwrap()),
                "stopping" => sup.stopping = a[0].as_bool().unwrap(),
                "run_once" => sup.run_once(&mut world, mono, wall),
                "monitor_once" => {
                    let pass = sup.monitor_once(&mut world, mono);
                    answer = json!({"stops": pass.stops.iter().map(|(j, r)| json!([j, r])).collect::<Vec<_>>(), "recover_task": pass.recover_task});
                    for (jid, reason) in &pass.stops {
                        sup.independent_stop(&mut world, jid, reason);
                    }
                    if pass.recover_task {
                        sup.recover_task(&mut world, mono, wall);
                    }
                }
                "beat_loop" => sup.beat_loop(mono, wall),
                "heartbeat" => {
                    let (p, act) = (a[1].as_bool().unwrap(), a[2].as_bool().unwrap());
                    sup.registry.heartbeat(a[0].as_str().unwrap(), p, act, a[3].as_str().unwrap(), None, mono)
                }
                "register_job" => sup.registry.register_job(a[0].as_str().unwrap(), &a[1], a[2].as_bool().unwrap(), mono),
                "snapshot" => {
                    let event_loop = world.w["event_loop"].clone();
                    answer = sup.snapshot(&world, mono, wall, event_loop);
                }
                other => panic!("unknown step {other}"),
            }
            let at = format!("{name} step {i} {step:?}");
            assert_eq!(answer, rec["answer"], "answer, {at}");
            assert_eq!(Value::Array(world.calls.clone()), rec["calls"], "calls, {at}");
            assert_eq!(state(&sup), rec["state"], "state, {at}");
            steps_seen += 1;
        }
    }
    assert!(steps_seen >= 138, "every recorded step replayed ({steps_seen})");
}
