//! Replays `diag_routes_cases.json` (recorded from Python's real routes by `tools/parity/gen_diag_routes_vectors.py`) on
//! `ax_jobs::diag_routes`: the same status, the same body (as the same text, where Python's key order is fixed) and the same changes
//! (events recorded, the browser telemetry merged, the metrics reset), in order.

use ax_jobs::diag_routes::{self, DiagnosticsHost, SummaryCache};
use ax_jobs::job_mode::Jobs;
use ax_jobs::status_routes::StatusHost;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

const NOW_MONOTONIC: f64 = 1000.0;

struct World {
    case: Value,
    world: Value,
    log_path: String,
    now: String,
    calls: Vec<Value>,
    last_log: f64,
    throttle_moved: bool,
}

impl World {
    fn w(&self, key: &str) -> Value {
        self.world[key].clone()
    }
    fn new(case: &Value, log_path: &str, now: &str) -> Self {
        let text = |k: &str| serde_json::from_str::<Value>(case[k].as_str().unwrap()).unwrap();
        let mut case = case.clone();
        for k in ["active_jobs", "saved_jobs"] {
            case[k] = text(k);
        }
        let world = text("world");
        let since = world["since_last"].as_f64();
        World { case, world, log_path: log_path.into(), now: now.into(), calls: Vec::new(), last_log: since.map(|s| NOW_MONOTONIC - s).unwrap_or(0.0), throttle_moved: false }
    }
    fn rows(v: Value) -> Jobs {
        v.as_array().map(|a| a.iter().filter_map(|r| r.as_object().cloned()).collect()).unwrap_or_default()
    }
}

impl StatusHost for World {
    fn content_mode(&mut self) -> String {
        self.w("mode").as_str().unwrap().to_string()
    }
    fn channel_ratings(&mut self, ids: &[String]) -> HashMap<String, String> {
        let catalog = self.case["catalog"].as_array().unwrap().clone();
        catalog
            .iter()
            .filter(|c| ids.iter().any(|i| i == c[0].as_str().unwrap()))
            .map(|c| (c[0].as_str().unwrap().to_string(), c[2].as_str().unwrap().to_string()))
            .collect()
    }
    fn job_dashboard_snapshot(&mut self) -> (Jobs, Value) {
        unreachable!("not read by the diagnostics routes")
    }
    fn watchdogs(&mut self) -> Option<Value> {
        Some(self.w("watchdogs")).filter(|w| !w.is_null())
    }
    fn governor_status(&mut self) -> Result<Value, String> {
        match self.w("governor") {
            Value::String(s) if s == "broken" => Err("governor stopped".into()),
            g => Ok(g),
        }
    }
    fn channel_scans(&mut self) -> Vec<Value> {
        unreachable!()
    }
    fn dashboard_stats(&mut self) -> Value {
        unreachable!()
    }
    fn telegram_performance(&mut self) -> Option<Value> {
        Some(self.w("performance")).filter(|p| !p.is_null())
    }
    fn job_dependencies(&mut self, job_id: &Value) -> Value {
        self.w("deps").get(job_id.as_str().unwrap_or_default()).cloned().unwrap_or(json!([]))
    }
    fn playback_row(&mut self, _sfw: bool) -> Option<Value> {
        None // the recorder's engine is not running: no Active Jobs row
    }
    fn recent_structured_events(&mut self) -> Vec<Value> {
        unreachable!()
    }
    fn data_versions(&mut self) -> Value {
        unreachable!()
    }
    fn content_automation(&mut self, _active_jobs: &[Map<String, Value>]) -> Value {
        unreachable!()
    }
    fn resource_registry(&mut self) -> Value {
        unreachable!()
    }
    fn orchestration(&mut self) -> Option<Value> {
        unreachable!()
    }
    fn resource_lease_snapshot(&mut self) -> Value {
        unreachable!()
    }
    fn execution_lane_capacities(&mut self) -> Option<Value> {
        unreachable!()
    }
    fn background_priority(&mut self) -> Option<Value> {
        unreachable!()
    }
    fn enricher(&mut self) -> Option<(usize, Value, usize)> {
        unreachable!()
    }
    fn telethon_available(&mut self) -> bool {
        unreachable!()
    }
    fn telegram_connected(&mut self) -> Value {
        unreachable!()
    }
    fn telegram_status_text(&mut self) -> Value {
        unreachable!()
    }
    fn paused(&mut self) -> bool {
        unreachable!()
    }
    fn app_version(&mut self) -> String {
        unreachable!()
    }
}

impl DiagnosticsHost for World {
    fn active_jobs(&mut self) -> Jobs {
        Self::rows(self.case["active_jobs"].clone())
    }
    fn get_job(&mut self, job_id: &str) -> Option<Map<String, Value>> {
        let saved = &self.case["saved_jobs"];
        assert!(saved.get(job_id).is_some(), "Python did not look up {job_id}");
        saved[job_id].as_object().cloned()
    }
    fn ignored_errors(&mut self, limit: usize) -> Vec<Value> {
        let mut rows = self.w("ignored").as_array().unwrap().clone();
        rows.push(json!({"where": "asked", "count": limit, "message": "m"}));
        rows
    }
    fn observability_snapshot(&mut self, recent_limit: i64, errors_limit: i64) -> Value {
        let mut obs = self.w("obs");
        obs["asked"] = json!([recent_limit, errors_limit]);
        if obs["diagnostic_health"].as_object().is_some_and(|h| !h.is_empty()) {
            obs["diagnostic_health"]["asked"] = json!([recent_limit, errors_limit]);
        }
        obs
    }
    fn diagnostic_health(&mut self) -> Value {
        self.w("health")
    }
    fn metadata_assets(&mut self, limit: i64) -> Value {
        area(self.w("areas")["metadata_assets"].clone(), limit)
    }
    fn telegram_transfer(&mut self, limit: i64) -> Value {
        area(self.w("areas")["telegram_transfer"].clone(), limit)
    }
    fn content_automation_area(&mut self, limit: i64) -> Value {
        area(self.w("areas")["content_automation"].clone(), limit)
    }
    fn structured_events(&mut self, limit: i64) -> Vec<Value> {
        let mut events = self.w("events").as_array().unwrap().clone();
        events.push(json!({"event": "playback.asked", "level": "ASKED", "limit": limit}));
        events
    }
    fn playback_status(&mut self) -> Option<Value> {
        Some(self.w("engine")).filter(|e| !e.is_null())
    }
    fn browser_snapshot(&mut self) -> Value {
        self.w("browser")
    }
    fn playback_log_path(&mut self) -> String {
        self.log_path.clone()
    }
    fn playback_log_tail(&mut self, limit: i64) -> Vec<String> {
        let mut lines: Vec<String> = self.w("tail").as_array().unwrap().iter().map(|l| l.as_str().unwrap().to_string()).collect();
        lines.push(format!("{} limit={limit}", self.log_path));
        lines
    }
    fn now_iso(&mut self) -> String {
        self.now.clone()
    }
    fn record_event(&mut self, event: &str, level: &str, message: &str, details: Value) {
        self.calls.push(json!(["record_event", event, level, message, details]));
    }
    fn http_metrics(&mut self) -> Value {
        self.w("metrics")
    }
    fn reset_http_metrics(&mut self) -> Value {
        self.calls.push(json!(["reset_http_metrics"]));
        self.w("reset")
    }
    fn utc_stamp(&mut self) -> String {
        "STAMP".into()
    }
    fn ingest_browser(&mut self, session_id: &str, snapshot: &Map<String, Value>, resources: &[Value], events: &[Value]) -> Result<(), String> {
        self.calls.push(json!(["ingest_browser", session_id, snapshot, resources, events]));
        if self.w("ingest_raises") == json!(true) {
            Err("telemetry is full".into())
        } else {
            Ok(())
        }
    }
    fn monotonic(&mut self) -> f64 {
        NOW_MONOTONIC
    }
    fn last_browser_log(&mut self) -> f64 {
        self.last_log
    }
    fn set_last_browser_log(&mut self, at: f64) {
        self.throttle_moved = at != self.last_log;
        self.last_log = at;
    }
}

fn sorted(v: &Value) -> Value {
    match v {
        Value::Object(o) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort();
            Value::Object(keys.into_iter().map(|k| (k.clone(), sorted(&o[k]))).collect())
        }
        Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
        x => x.clone(),
    }
}

fn area(mut found: Value, limit: i64) -> Value {
    if let Value::Object(o) = &mut found {
        o.insert("asked_limit".into(), json!(limit));
    }
    found
}

/// The request body as the route reads it: `None` when it was not JSON (an empty body is not JSON either).
fn sent(case: &Value) -> Option<Value> {
    case["sent"].as_str().and_then(|text| serde_json::from_str(text).ok())
}

/// `?limit=..&level=..` as FastAPI reads them (the cases send only integers and percent-encoded text).
fn query(path: &str) -> (Option<i64>, String) {
    let (mut limit, mut level) = (None, String::new());
    if let Some((_, q)) = path.split_once('?') {
        for pair in q.split('&') {
            let (k, v) = pair.split_once('=').unwrap();
            let mut bytes = Vec::new();
            let raw = v.as_bytes();
            let mut i = 0;
            while i < raw.len() {
                if raw[i] == b'%' {
                    bytes.push(u8::from_str_radix(std::str::from_utf8(&raw[i + 1..i + 3]).unwrap(), 16).unwrap());
                    i += 3;
                } else {
                    bytes.push(raw[i]);
                    i += 1;
                }
            }
            let v = String::from_utf8(bytes).unwrap();
            match k {
                "limit" => limit = Some(v.parse().unwrap()),
                "level" => level = v,
                _ => panic!("unknown query {k}"),
            }
        }
    }
    (limit, level)
}

#[test]
fn every_route_answers_as_python_does() {
    let file: Value = serde_json::from_str(include_str!("diag_routes_cases.json")).unwrap();
    let cases = file["cases"].as_array().unwrap();
    assert!(cases.len() >= 60);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let mut host = World::new(case, file["log_path"].as_str().unwrap(), file["now"].as_str().unwrap());
        let path = case["path"].as_str().unwrap();
        let body = sent(case);
        let route = path.split('?').next().unwrap();
        if route == "/api/diagnostics/metrics/export" {
            let d = diag_routes::metrics_export(&mut host);
            assert_eq!(case["status"], json!(200), "{name}");
            assert_eq!(d.body, case["text"].as_str().unwrap(), "{name}: body");
            let h = &case["headers"];
            assert_eq!(h["content-type"], json!(d.content_type), "{name}");
            assert_eq!(json!(d.headers[0]), json!(["Content-Disposition", h["content-disposition"]]), "{name}");
            assert_eq!(json!(d.headers[1]), json!(["Cache-Control", h["cache-control"]]), "{name}");
            continue;
        }
        let reply = match route {
            "/api/watchdogs" => diag_routes::watchdogs(&mut host),
            "/api/diagnostics/ignored-errors" => diag_routes::ignored_errors(&mut host),
            "/api/diagnostics/summary" => diag_routes::summary(&mut host, &mut SummaryCache::default()),
            "/api/diagnostics/playback" => diag_routes::playback(&mut host),
            "/api/diagnostics/playback-incident" => diag_routes::playback_incident(&mut host, body.as_ref()),
            "/api/diagnostics/metrics" => diag_routes::metrics(&mut host),
            "/api/diagnostics/metrics/reset" => diag_routes::metrics_reset(&mut host),
            "/api/diagnostics/logs" => {
                let (limit, level) = query(path);
                diag_routes::logs(&mut host, limit, &level)
            }
            "/api/diagnostics/client" => diag_routes::client(&mut host, body.as_ref()),
            other => panic!("no route {other}"),
        };
        assert_eq!(json!(reply.status), case["status"], "{name}: status");
        assert_eq!(reply.body, case["response"], "{name}: body");
        if let Some(text) = case.get("text").and_then(Value::as_str) {
            if reply.status != 500 {
                assert_eq!(ax_core::pyjson::dumps_with(&reply.body, false, (",", ":")), text, "{name}: text");
            }
        }
        // the incident's calls were kept with their keys sorted (Python builds part of them from a set)
        let incident = route.ends_with("/playback-incident");
        let calls: Vec<String> = host.calls.iter().map(|c| ax_core::pyjson::dumps(&if incident { sorted(c) } else { c.clone() }, true)).collect();
        assert_eq!(json!(calls), case["calls"], "{name}: calls");
        assert_eq!(host.throttle_moved, case["throttle_moved"].as_bool().unwrap(), "{name}: throttle");
    }
}

/// A host whose summary inputs never change, counting how often the summary is built.
fn summary_world(mode: &str) -> World {
    let file: Value = serde_json::from_str(include_str!("diag_routes_cases.json")).unwrap();
    let case = file["cases"].as_array().unwrap().iter().find(|c| c["name"] == "summary in NSFW").unwrap();
    let mut world = World::new(case, "", "");
    world.world["mode"] = json!(mode);
    world
}

struct Clocked {
    world: World,
    now: f64,
    builds: usize,
}

macro_rules! forward_status {
    ($($f:ident($($a:ident: $t:ty),*) -> $r:ty;)*) => {
        impl StatusHost for Clocked {
            $(fn $f(&mut self $(, $a: $t)*) -> $r { self.world.$f($($a),*) })*
        }
    };
}

forward_status! {
    content_mode() -> String;
    channel_ratings(ids: &[String]) -> HashMap<String, String>;
    job_dashboard_snapshot() -> (Jobs, Value);
    watchdogs() -> Option<Value>;
    governor_status() -> Result<Value, String>;
    channel_scans() -> Vec<Value>;
    dashboard_stats() -> Value;
    telegram_performance() -> Option<Value>;
    job_dependencies(job_id: &Value) -> Value;
    playback_row(sfw: bool) -> Option<Value>;
    recent_structured_events() -> Vec<Value>;
    data_versions() -> Value;
    content_automation(active_jobs: &[Map<String, Value>]) -> Value;
    resource_registry() -> Value;
    orchestration() -> Option<Value>;
    resource_lease_snapshot() -> Value;
    execution_lane_capacities() -> Option<Value>;
    background_priority() -> Option<Value>;
    enricher() -> Option<(usize, Value, usize)>;
    telethon_available() -> bool;
    telegram_connected() -> Value;
    telegram_status_text() -> Value;
    paused() -> bool;
    app_version() -> String;
}

impl DiagnosticsHost for Clocked {
    fn active_jobs(&mut self) -> Jobs {
        self.world.active_jobs()
    }
    fn get_job(&mut self, job_id: &str) -> Option<Map<String, Value>> {
        self.world.case["saved_jobs"].get(job_id).and_then(Value::as_object).cloned()
    }
    fn ignored_errors(&mut self, limit: usize) -> Vec<Value> {
        self.world.ignored_errors(limit)
    }
    fn observability_snapshot(&mut self, recent_limit: i64, errors_limit: i64) -> Value {
        self.builds += 1;
        self.world.observability_snapshot(recent_limit, errors_limit)
    }
    fn diagnostic_health(&mut self) -> Value {
        self.world.diagnostic_health()
    }
    fn metadata_assets(&mut self, limit: i64) -> Value {
        self.world.metadata_assets(limit)
    }
    fn telegram_transfer(&mut self, limit: i64) -> Value {
        self.world.telegram_transfer(limit)
    }
    fn content_automation_area(&mut self, limit: i64) -> Value {
        self.world.content_automation_area(limit)
    }
    fn structured_events(&mut self, limit: i64) -> Vec<Value> {
        self.world.structured_events(limit)
    }
    fn playback_status(&mut self) -> Option<Value> {
        self.world.playback_status()
    }
    fn browser_snapshot(&mut self) -> Value {
        self.world.browser_snapshot()
    }
    fn playback_log_path(&mut self) -> String {
        self.world.playback_log_path()
    }
    fn playback_log_tail(&mut self, limit: i64) -> Vec<String> {
        self.world.playback_log_tail(limit)
    }
    fn now_iso(&mut self) -> String {
        self.world.now_iso()
    }
    fn record_event(&mut self, event: &str, level: &str, message: &str, details: Value) {
        self.world.record_event(event, level, message, details)
    }
    fn http_metrics(&mut self) -> Value {
        self.world.http_metrics()
    }
    fn reset_http_metrics(&mut self) -> Value {
        self.world.reset_http_metrics()
    }
    fn utc_stamp(&mut self) -> String {
        self.world.utc_stamp()
    }
    fn ingest_browser(&mut self, session_id: &str, snapshot: &Map<String, Value>, resources: &[Value], events: &[Value]) -> Result<(), String> {
        self.world.ingest_browser(session_id, snapshot, resources, events)
    }
    fn monotonic(&mut self) -> f64 {
        self.now
    }
    fn last_browser_log(&mut self) -> f64 {
        self.world.last_browser_log()
    }
    fn set_last_browser_log(&mut self, at: f64) {
        self.world.set_last_browser_log(at)
    }
}

#[test]
fn the_summary_is_kept_three_seconds_for_each_mode() {
    let mut cache = SummaryCache::default();
    let mut host = Clocked { world: summary_world("nsfw"), now: 100.0, builds: 0 };
    let first = diag_routes::summary(&mut host, &mut cache);
    assert_eq!((first.status, host.builds), (200, 1));
    host.now = 102.9;
    assert_eq!(diag_routes::summary(&mut host, &mut cache), first);
    assert_eq!(host.builds, 1, "kept for under 3 s");
    // the other mode has its own answer
    let mut sfw = Clocked { world: summary_world("sfw"), now: 102.9, builds: 0 };
    let other = diag_routes::summary(&mut sfw, &mut cache);
    assert_eq!(sfw.builds, 1);
    assert_ne!(other, first);
    host.now = 103.0;
    diag_routes::summary(&mut host, &mut cache);
    assert_eq!(host.builds, 2, "built again at 3 s");
}

#[test]
fn a_summary_that_fails_is_not_kept() {
    let mut cache = SummaryCache::default();
    let mut host = Clocked { world: summary_world("sfw"), now: 100.0, builds: 0 };
    host.world.world["areas"]["metadata_assets"] = json!({"issues": 5});
    assert_eq!(diag_routes::summary(&mut host, &mut cache).status, 500);
    host.world.world["areas"]["metadata_assets"] = json!({});
    assert_eq!(diag_routes::summary(&mut host, &mut cache).status, 200);
    assert_eq!(host.builds, 2);
}
