//! Replays `GET /api/status` as the real Python route answered it (`tools/parity/gen_status_vectors.py`): the exact body text, and every
//! call to the database, the job manager and Telegram, in order.

use ax_jobs::job_mode::Jobs;
use ax_jobs::status_routes::{status, StatusHost};
use serde_json::{Map, Value};
use std::collections::{HashMap, VecDeque};

struct World {
    case: Value,
    seams: VecDeque<(String, Value)>,
    calls: Vec<String>,
}

impl World {
    fn new(case: &Value) -> Self {
        let seams = case["seams"].as_array().unwrap().iter().map(|s| (s[0].as_str().unwrap().to_string(), s[1].clone())).collect();
        World { case: case.clone(), seams, calls: Vec::new() }
    }

    /// The next recorded answer, when the next recorded call is this one.
    fn next(&mut self, name: &str) -> Option<Value> {
        if self.seams.front().is_some_and(|(n, _)| n == name) {
            self.calls.push(name.to_string());
            return self.seams.pop_front().map(|(_, v)| v);
        }
        None
    }

    fn must(&mut self, name: &str) -> Value {
        let next = self.seams.front().map(|(n, _)| n.clone());
        self.next(name).unwrap_or_else(|| panic!("{}: called {name}, Python called {next:?} next", self.case["name"]))
    }
}

fn rows(v: &Value) -> Jobs {
    v.as_array().unwrap().iter().map(|r| r.as_object().unwrap().clone()).collect()
}

impl StatusHost for World {
    fn content_mode(&mut self) -> String {
        self.case["mode"].as_str().unwrap().to_string()
    }
    fn channel_ratings(&mut self, ids: &[String]) -> HashMap<String, String> {
        self.case["catalog"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| ids.contains(&c[0].as_str().unwrap().to_string()))
            .map(|c| (c[0].as_str().unwrap().into(), c[2].as_str().unwrap().into()))
            .collect()
    }
    fn job_dashboard_snapshot(&mut self) -> (Jobs, Value) {
        let v = self.must("job_dashboard_snapshot");
        (rows(&v[0]), v[1].clone())
    }
    fn watchdogs(&mut self) -> Option<Value> {
        self.next("watchdogs")
    }
    fn governor_status(&mut self) -> Result<Value, String> {
        self.next("governor_status").ok_or_else(|| "governor stopped".into())
    }
    fn channel_scans(&mut self) -> Vec<Value> {
        self.must("channel_scans").as_array().unwrap().clone()
    }
    fn dashboard_stats(&mut self) -> Value {
        self.must("dashboard_stats")
    }
    fn telegram_performance(&mut self) -> Option<Value> {
        self.next("telegram_performance")
    }
    fn job_dependencies(&mut self, _job_id: &Value) -> Value {
        self.must("job_dependencies")
    }
    fn playback_row(&mut self, _sfw: bool) -> Option<Value> {
        None
    }
    fn recent_structured_events(&mut self) -> Vec<Value> {
        self.must("recent_structured_events").as_array().unwrap().clone()
    }
    fn data_versions(&mut self) -> Value {
        self.must("data_versions")
    }
    fn content_automation(&mut self, active_jobs: &[Map<String, Value>]) -> Value {
        let v = self.must("content_automation");
        let ids: Vec<Value> = active_jobs.iter().map(|j| j["id"].clone()).collect();
        if v.is_object() {
            assert_eq!(v["active_ids"], Value::Array(ids), "{}: the active jobs given to content automation", self.case["name"]);
        }
        v
    }
    fn resource_registry(&mut self) -> Value {
        self.must("resource_registry")
    }
    fn orchestration(&mut self) -> Option<Value> {
        self.next("orchestration")
    }
    fn resource_lease_snapshot(&mut self) -> Value {
        self.must("resource_lease_snapshot")
    }
    fn execution_lane_capacities(&mut self) -> Option<Value> {
        self.next("execution_lanes")
    }
    fn background_priority(&mut self) -> Option<Value> {
        self.next("background_priority")
    }
    fn enricher(&mut self) -> Option<(usize, Value, usize)> {
        let e = &self.case["world_enricher"];
        if e.is_null() {
            return None;
        }
        Some((e["queue"].as_u64().unwrap() as usize, e["snapshot_pending"].clone(), e["metadata_queue"].as_u64().unwrap() as usize))
    }
    fn telethon_available(&mut self) -> bool {
        self.case["telethon_available"].as_bool().unwrap()
    }
    fn telegram_connected(&mut self) -> Value {
        self.case["connected"].clone()
    }
    fn telegram_status_text(&mut self) -> Value {
        self.case["status_text"].clone()
    }
    fn paused(&mut self) -> bool {
        self.case["paused"].as_bool().unwrap()
    }
    fn app_version(&mut self) -> String {
        "30.0.0".into()
    }
}

#[test]
fn status_matches_python() {
    let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/status_cases.json")).unwrap();
    let file: Value = serde_json::from_str(&text).unwrap();
    let cases = file["cases"].as_array().unwrap();
    assert!(cases.len() >= 37);
    for case in cases {
        let mut world = World::new(case);
        let got = status(&mut world);
        match case["status"].as_u64().unwrap() {
            200 => assert_eq!(got.as_deref().ok(), case["text"].as_str(), "{}", case["name"]),
            _ => assert!(got.is_err(), "{}: Python answered {}", case["name"], case["status"]),
        }
        let left: Vec<&String> = world.seams.iter().map(|(n, _)| n).collect();
        assert!(left.is_empty(), "{}: Python also called {left:?}", case["name"]);
    }
}
