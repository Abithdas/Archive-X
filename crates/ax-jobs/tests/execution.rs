//! A job's run must change the rows, write the log lines and ask the manager for the same things as Python's manager. Recorded by
//! `tools/parity/gen_execution_vectors.py`: a starting database, then runs through the worker or straight into `_run_job`, with stub
//! engines and pauses that end on the scenario's actions. This test drives the steps of `ax_jobs::execution` the way the Rust manager
//! will, between the same waits.

use std::collections::BTreeMap;

use ax_db::jobs;
use ax_db::leases::Now;
use ax_db::rusqlite::Connection;
use ax_jobs::controls::{ControlState, Effect};
use ax_jobs::execution::{self, Admitted, Begin, Gate, Outcome, PauseWait};
use ax_jobs::manager_policy;
use ax_jobs::orchestrator::{FailureInfo, ManagerView, Orchestrator};
use serde_json::{json, Map, Value};

mod common;
use common::{load, rows};

const TABLES: [&str; 5] = ["jobs", "job_executions", "execution_lane_slots", "job_journal", "idempotency_records"];

struct View {
    cancelled: Vec<String>,
    paused_jobs: Vec<String>,
    paused: bool,
}

impl ManagerView for View {
    fn is_running(&self, _: &str) -> bool {
        false
    }
    fn is_cancelled(&self, id: &str) -> bool {
        self.cancelled.iter().any(|j| j == id)
    }
    fn is_job_paused(&self, id: &str) -> bool {
        self.paused_jobs.iter().any(|j| j == id)
    }
    fn paused(&self) -> bool {
        self.paused
    }
    fn lane_drain(&self) -> bool {
        false
    }
    fn lane_keys(&self, job: &Map<String, Value>) -> Vec<String> {
        manager_policy::execution_lane_keys(job).unwrap()
    }
    fn lane_capacities(&self, lanes: &[String]) -> BTreeMap<String, i64> {
        lanes.iter().map(|l| (l.clone(), manager_policy::execution_lane_capacity(l, false, None))).collect()
    }
    fn resource_category(&self, job: &Map<String, Value>) -> String {
        manager_policy::job_resource_category(job).unwrap().to_string()
    }
    fn worker_id(&self) -> String {
        "worker-new".into()
    }
}

/// The random execution and lease ids as the recorder writes them.
fn tagged(c: &Connection) -> BTreeMap<String, Vec<Value>> {
    let mut names: Vec<(String, String)> = Vec::new();
    for e in rows(c, "SELECT * FROM job_executions ORDER BY rowid") {
        let id = e["execution_id"].as_str().unwrap();
        if !id.starts_with("exec-") {
            let (job, attempt) = (e["job_id"].as_str().unwrap(), &e["attempt"]);
            names.push((id.to_string(), format!("<exec:{job}:{attempt}>")));
            names.push((e["lease_id"].as_str().unwrap().to_string(), format!("<lease:{job}:{attempt}>")));
        }
    }
    let clean = |v: Value| match v {
        Value::String(mut s) => {
            for (raw, tag) in &names {
                s = s.replace(raw.as_str(), tag);
            }
            Value::String(s)
        }
        other => other,
    };
    TABLES
        .iter()
        .map(|t| {
            let list = rows(c, &format!("SELECT * FROM {t} ORDER BY rowid"))
                .into_iter()
                .map(|r| {
                    let mut out = Map::new();
                    for (k, v) in r.as_object().unwrap().clone() {
                        if *t == "job_journal" && k == "id" {
                            continue;
                        }
                        out.insert(k.clone(), if k == "slot_id" { json!("<slot>") } else { clean(v) });
                    }
                    Value::Object(out)
                })
                .collect();
            (t.to_string(), list)
        })
        .collect()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().map(|x| x.as_str().unwrap().to_string()).collect()).unwrap_or_default()
}

struct Run<'a> {
    c: &'a Connection,
    orch: Orchestrator,
    st: ControlState,
    launch: String,
    jitter: u32,
    now: Now,
    paused: bool,
    stopping: bool,
    effects: Vec<Effect>,
}

impl Run<'_> {
    fn view(&self) -> View {
        View { cancelled: self.st.cancelled.iter().cloned().collect(), paused_jobs: self.st.paused_jobs.iter().cloned().collect(), paused: self.paused }
    }

    fn pause_action(&mut self, jid: &str, action: &str) {
        match action {
            "unpause" => self.paused = false,
            "resume_job" => {
                self.st.paused_jobs.remove(jid);
            }
            "cancel" => {
                self.st.cancelled.insert(jid.into());
            }
            "stop" => self.stopping = true,
            "request_stop" => {
                let mut f = Map::new();
                f.insert("status".into(), json!("CANCEL_REQUESTED"));
                jobs::update_job(self.c, jid, &f).unwrap();
                self.paused = false;
            }
            "pausing" => {
                self.c.execute("UPDATE jobs SET status='PAUSING' WHERE id=?", [jid]).unwrap();
            }
            "wait" => {}
            other => panic!("unknown pause action {other}"),
        }
    }

    fn run_job(&mut self, jid: &str, engine: &Value, drained: bool, pause: &mut Vec<String>) {
        let view = self.view();
        let (begin, effects) = execution::begin(self.c, &mut self.orch, &mut self.st, &view, jid, self.stopping, self.now).unwrap();
        self.effects.extend(effects);
        let Begin::Run { execution, job, .. } = begin else { return };
        let mut gate = execution::gate(self.c, &mut self.st, jid, self.paused).unwrap();
        if gate == Gate::Pause {
            let mut wait = PauseWait::default();
            while wait.step(self.c, &self.st, jid, self.paused, self.stopping).unwrap() {
                let action = if pause.is_empty() { "unpause".to_string() } else { pause.remove(0) };
                self.pause_action(jid, &action);
            }
            wait.finish(self.c, &self.st, jid, self.stopping).unwrap();
            gate = execution::after_pause(self.c, &mut self.st, jid, self.stopping).unwrap();
        }
        if gate == Gate::Go {
            self.engine(jid, &job, engine, drained);
        }
        execution::end(self.c, &mut self.orch, jid, &execution);
    }

    fn engine(&mut self, jid: &str, job: &Map<String, Value>, engine: &Value, drained: bool) {
        self.effects.extend(execution::start(self.c, &self.launch, jid, job).unwrap());
        let stop = engine["stop"].as_bool().unwrap_or(false);
        let isolated = execution::ISOLATED_JOB_TYPES.contains(&job["job_type"].as_str().unwrap());
        let result_row = engine["result"].as_object().cloned();
        let (cls, msg) = (engine["cls"].as_str().unwrap_or(""), engine["msg"].as_str().unwrap_or(""));
        let key;
        let outcome = if isolated {
            execution::isolated_started(self.c, jid).unwrap();
            if stop {
                self.st.cancelled.insert(jid.into());
            }
            Outcome::Isolated { result: result_row.as_ref(), exitcode: engine["exitcode"].as_i64(), pid: engine["pid"].as_i64() }
        } else {
            let (k, _stage) = execution::in_process_begin(self.c, &self.launch, jid, job).unwrap();
            key = k;
            if stop {
                self.st.cancelled.insert(jid.into());
            }
            match engine["do"].as_str().unwrap() {
                "return" => Outcome::Returned { idempotency_key: &key },
                "skip" => Outcome::Skipped,
                "cancel" => Outcome::Cancelled,
                "shutdown" => Outcome::Shutdown,
                "raise" => Outcome::Raised {
                    failure: FailureInfo {
                        type_name: cls,
                        message: msg,
                        is_timeout: cls == "TimeoutError",
                        is_os_error: cls == "OSError" || cls == "TimeoutError",
                        is_input_error: cls == "ValueError",
                    },
                },
                other => panic!("unknown engine {other}"),
            }
        };
        self.effects
            .extend(execution::settle(self.c, &self.orch, &self.st, &self.launch, jid, job, outcome, &json!({"pipeline_of": jid}), self.stopping, self.jitter).unwrap());
        self.effects.extend(execution::after_run(self.c, &mut self.st, jid, job, drained).unwrap());
    }
}

#[test]
fn runs_like_python() {
    let cases: Value = serde_json::from_str(include_str!("execution_cases.json")).unwrap();
    let base = cases["base"].as_i64().unwrap();
    let mut runs_seen = 0;
    for (name, sc) in cases["scenarios"].as_object().unwrap() {
        let c = Connection::open_in_memory().unwrap();
        ax_db::schema::create_fresh(&c).unwrap();
        execution::ensure_tables(&c).unwrap();
        load(&c, &sc["start"]);
        jobs::set_clock_for_tests(Some(base));
        let now = Now { secs: base, micros: 0 };
        let mut r = Run {
            c: &c,
            orch: Orchestrator::new(Box::new(move || now), Box::new(|| 0.0)),
            st: ControlState::default(),
            launch: cases["launch_id"].as_str().unwrap().into(),
            jitter: cases["jitter"].as_u64().unwrap() as u32,
            now,
            paused: false,
            stopping: false,
            effects: Vec::new(),
        };
        for step in sc["runs"].as_array().unwrap() {
            let run = &step["run"];
            let jid = run["job"].as_str().unwrap();
            let at = format!("{name}: run of {jid} ({})", run["via"]);
            let journal_before = rows(&c, "SELECT id FROM job_journal").len();
            r.paused = run["paused"].as_bool().unwrap_or(false);
            r.stopping = run["stopping"].as_bool().unwrap_or(false);
            r.st.paused_jobs.extend(strings(&run["paused_jobs"]));
            r.st.cancelled.extend(strings(&run["cancelled"]));
            if let Some(at) = run["requested_at"].as_object() {
                r.st.cancel_requested_at.extend(at.iter().map(|(k, v)| (k.clone(), v.as_f64().unwrap())));
            }
            let mut pause = strings(&run["pause"]);
            let drained = run["drained"].as_bool().unwrap_or(true);
            let mut started = false;
            if run["via"] == "worker" {
                let view = r.view();
                match execution::admit(&c, &r.orch, &view, None, None, jid, r.stopping, now).unwrap() {
                    Admitted::Dropped => {}
                    Admitted::Requeue(delay) => r.effects.push(Effect::RequeueAfter { job_id: jid.into(), delay }),
                    Admitted::Start => {
                        started = true;
                        r.run_job(jid, &run["engine"], drained, &mut pause);
                    }
                }
            } else {
                started = true;
                r.run_job(jid, &run["engine"], drained, &mut pause);
            }
            let (mut logs, mut requeued, mut enqueued) = (Vec::new(), Vec::new(), Vec::new());
            for e in r.effects.drain(..) {
                match e {
                    Effect::Log(l) => logs.push(json!({"message": l.message, "level": l.level, "event": l.event, "job_id": l.job_id,
                                                        "operation": l.operation, "details": l.details, "error": l.error})),
                    Effect::RequeueAfter { job_id, delay } => requeued.push(json!([job_id, delay])),
                    Effect::EnqueueKeepingAdmission(j) => enqueued.push(json!([j, false])),
                    other => panic!("{at}: unexpected effect {other:?}"),
                }
            }
            assert_eq!(json!(started), step["started"], "{at}: started");
            assert_eq!(json!(logs), step["logs"], "{at}: log lines");
            assert_eq!(json!(requeued), step["requeued"], "{at}: put back");
            assert_eq!(json!(enqueued), step["enqueued"], "{at}: queued again");
            assert_eq!(json!(pause), step["pause_left"], "{at}: pause actions used");
            let control = json!({
                "cancelled": r.st.cancelled, "paused_jobs": r.st.paused_jobs, "skip_current": r.st.skip_current,
                "cancel_requested_at": r.st.cancel_requested_at, "cancel_escalated": r.st.cancel_escalated,
            });
            assert_eq!(control, step["control"], "{at}: control state");
            let now_tables = tagged(&c);
            let of_job = |t: &str| json!(now_tables[t].iter().filter(|x| x["job_id"] == json!(jid)).cloned().collect::<Vec<_>>());
            let row = now_tables["jobs"].iter().find(|x| x["id"] == json!(jid)).cloned().unwrap_or(Value::Null);
            assert_eq!(row, step["job"], "{at}: the job's row");
            assert_eq!(json!(now_tables["job_journal"][journal_before..]), step["journal_added"], "{at}: journal");
            for t in ["job_executions", "execution_lane_slots", "idempotency_records"] {
                assert_eq!(of_job(t), step[t], "{at}: {t}");
            }
            r.st.paused_jobs.clear();
            r.st.cancelled.clear();
            r.st.skip_current.clear();
            r.st.cancel_requested_at.clear();
            r.st.cancel_escalated.clear();
            runs_seen += 1;
        }
        let end = tagged(&c);
        for t in TABLES {
            assert_eq!(json!(end[t]), sc["end"][t], "{name}: table {t} at the end");
        }
        jobs::set_clock_for_tests(None);
    }
    assert!(runs_seen >= 60, "every recorded run replayed ({runs_seen})");
}
