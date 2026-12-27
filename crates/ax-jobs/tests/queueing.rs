//! Work must reach the worker's queue as in Python's manager: the same order, the same joins of identical work, the same waits for
//! a full queue and the same rows. Recorded by `tools/parity/gen_queueing_vectors.py`.

use std::collections::BTreeMap;

use ax_db::jobs;
use ax_db::leases::Now;
use ax_db::rusqlite::Connection;
use ax_jobs::controls::ControlState;
use ax_jobs::manager_policy;
use ax_jobs::orchestrator::{ManagerView, Orchestrator};
use ax_jobs::queueing::{self, Queue};
use serde_json::{json, Map, Value};

mod common;
use common::{load, rows};

struct View;

impl ManagerView for View {
    fn is_running(&self, _: &str) -> bool {
        false
    }
    fn is_cancelled(&self, _: &str) -> bool {
        false
    }
    fn is_job_paused(&self, _: &str) -> bool {
        false
    }
    fn paused(&self) -> bool {
        false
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

#[test]
fn queueing_like_python() {
    let cases: Value = serde_json::from_str(include_str!("queueing_cases.json")).unwrap();
    let base = cases["base"].as_i64().unwrap();
    let now = Now { secs: base, micros: 0 };
    let mut steps_seen = 0;
    for (name, sc) in cases["scenarios"].as_object().unwrap() {
        let c = Connection::open_in_memory().unwrap();
        ax_db::schema::create_fresh(&c).unwrap();
        load(&c, &sc["start"]);
        jobs::set_clock_for_tests(Some(base));
        let orch = Orchestrator::new(Box::new(move || now), Box::new(|| 0.0));
        let mut st = ControlState::default();
        let mut q = Queue::default();
        q.max = sc["max"].as_u64().unwrap() as usize;
        for step in sc["steps"].as_array().unwrap() {
            let a = step["step"].as_array().unwrap();
            let s = |k: usize| a[k].as_str().unwrap();
            let at = format!("{name}: {a:?}");
            let journal_before = rows(&c, "SELECT id FROM job_journal").len();
            let mut answer = Value::Null;
            match s(0) {
                "submit" => queueing::submit(&c, &orch, &View, &mut st, &mut q, s(1), now).unwrap(),
                "enqueue" => queueing::enqueue(&c, &orch, &View, &mut st, &mut q, s(1), a[2].as_bool().unwrap(), now).unwrap(),
                "start" => queueing::start_queue(&c, &orch, &View, &mut st, &mut q, now).unwrap(),
                "take" => {
                    if let Some(j) = q.take_next() {
                        q.taken(&j);
                        answer = json!(j);
                    }
                }
                "requeue_due" => queueing::requeue_due(&c, &orch, &View, &mut st, &mut q, s(1), a[2].as_bool().unwrap(), now).unwrap(),
                "is_active" => answer = json!(queueing::is_active(&c, s(1)).unwrap()),
                "transfer_active" => answer = json!(queueing::transfer_active(&c).unwrap()),
                "metadata_assets_active" => answer = json!(queueing::metadata_assets_active(&c).unwrap()),
                other => panic!("unknown step {other}"),
            }
            assert_eq!(answer, step["answer"], "{at}: answer");
            let queue = st.queue_started.then(|| json!(q.entries().iter().map(|(p, n, j)| json!([p, n, j])).collect::<Vec<_>>()));
            assert_eq!(queue.unwrap_or(Value::Null), step["queue"], "{at}: queue");
            assert_eq!(json!(q.queued_ids), step["queued_ids"], "{at}: queued ids");
            assert_eq!(json!(st.pending_before_start), step["pending"], "{at}: waiting for the queue");
            assert_eq!(json!(rows(&c, "SELECT * FROM jobs ORDER BY rowid")), step["jobs"], "{at}: jobs");
            let journal: Vec<Value> = rows(&c, "SELECT * FROM job_journal ORDER BY rowid")
                .into_iter()
                .skip(journal_before)
                .map(|mut r| {
                    r.as_object_mut().unwrap().shift_remove("id");
                    r
                })
                .collect();
            assert_eq!(json!(journal), step["journal_added"], "{at}: journal");
            steps_seen += 1;
        }
        jobs::set_clock_for_tests(None);
    }
    assert!(steps_seen >= 64, "every recorded step replayed ({steps_seen})");
}
