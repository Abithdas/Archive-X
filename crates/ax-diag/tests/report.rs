//! Replays `report_cases.json` (recorded from Python by `tools/parity/gen_report_vectors.py`) on `ax_diag::report`: each read of
//! `collect_diagnostics` answers what Python's patched read did, and the report is compared as the text `json.dumps` writes; each
//! page is compared with `render_diagnostics_html`'s; each route's status, body, headers, warnings and flushes with the real route's.

use ax_core::pyjson::dumps;
use ax_diag::py::Unsure;
use ax_diag::report::{self, Collected, Download, Failed, ReportHost, ReportRoutes, Request};
use serde_json::{json, Value};

fn cases() -> Vec<Value> {
    let text = include_str!("report_cases.json");
    let all: Value = serde_json::from_str(text).unwrap();
    all["cases"].as_array().unwrap().clone()
}

fn parse(text: &Value) -> Value {
    serde_json::from_str(text.as_str().unwrap()).unwrap()
}

/// The world of a `collect` case, answered as the generator patched Python to answer.
struct World {
    w: Value,
    runtime: Value,
    listed: Vec<String>,
    playback_path: String,
}

impl World {
    fn tail(&self, name: &str, limit: i64) -> Vec<String> {
        let mut lines: Vec<String> = self.w["tails"].get(name).and_then(Value::as_array).map(|a| a.iter().map(|x| x.as_str().unwrap().to_string()).collect()).unwrap_or_default();
        lines.push(format!("limit={limit}"));
        lines
    }
    fn area(&self, kind: &str, limit: i64) -> Value {
        let mut a = self.w["areas"][kind].clone();
        a.as_object_mut().unwrap().insert("asked_limit".into(), json!(limit));
        a
    }
}

impl ReportHost for World {
    fn launch_id_env(&mut self) -> Option<String> {
        self.w["env_launch"].as_str().map(str::to_string)
    }
    fn observability_snapshot(&mut self, recent_limit: i64, errors_limit: i64) -> Value {
        let mut o = self.w["obs"].clone();
        o.as_object_mut().unwrap().insert("asked".into(), json!([recent_limit, errors_limit]));
        o
    }
    fn playback_log_path(&mut self) -> String {
        self.playback_path.clone()
    }
    fn playback_log_tail(&mut self, limit: i64) -> Vec<String> {
        self.tail("playback.log", limit)
    }
    fn application_logs(&mut self, limit: i64) -> Vec<(String, Vec<String>)> {
        self.listed.clone().into_iter().map(|n| (n.clone(), self.tail(&n, limit))).collect()
    }
    fn cli_log_tail(&mut self, limit: i64) -> Vec<String> {
        self.tail("launcher-cli.log", limit)
    }
    fn event_tail(&mut self, limit: i64) -> Result<Vec<Value>, Unsure> {
        let mut e = self.w["events"].as_array().unwrap().clone();
        e.push(json!({"ts": "9999", "event": "asked", "limit": limit}));
        Ok(e)
    }
    fn diagnostic_health(&mut self) -> Value {
        self.w["health"].clone()
    }
    fn incident_window(&mut self) -> f64 {
        self.w["window"].as_f64().unwrap()
    }
    fn recent_events(&mut self, limit: i64) -> Result<Vec<Value>, String> {
        if self.w["db_raises"] == json!(true) {
            return Err("RuntimeError: events table is locked".into());
        }
        let mut e = self.w["db_events"].as_array().unwrap().clone();
        e.push(json!({"id": 99, "message": format!("limit={limit}"), "launch_id": "launch-42"}));
        Ok(e)
    }
    fn runtime_snapshot(&mut self) -> Value {
        self.runtime.clone()
    }
    fn environment(&mut self) -> Value {
        self.w["environment"].clone()
    }
    fn browser_snapshot(&mut self) -> Value {
        self.w["browser"].clone()
    }
    fn metadata_assets(&mut self, limit: i64) -> Value {
        self.area("metadata_assets", limit)
    }
    fn telegram_transfer(&mut self, limit: i64) -> Value {
        self.area("telegram_transfer", limit)
    }
    fn content_automation(&mut self, limit: i64) -> Value {
        self.area("content_automation", limit)
    }
}

#[test]
fn the_report_is_collected_as_python_collects_it() {
    let mut checked = 0;
    for c in cases().iter().filter(|c| c["kind"] == "collect") {
        let name = c["name"].as_str().unwrap();
        let mut world = World {
            w: parse(&c["world"]),
            runtime: parse(&c["runtime_raw"]),
            listed: c["listed"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect(),
            playback_path: c["playback_path"].as_str().unwrap().to_string(),
        };
        let items = c["items"].as_array().map(|a| a.iter().map(|x| x.as_str().unwrap().to_string()).collect()).unwrap_or_default();
        let status = parse(&c["playback_status"]);
        let req = Request { items, max_chars: c["max_chars"].as_i64().unwrap(), launch_id: c["launch_id"].as_str(), playback_status: Some(status).filter(|s| !s.is_null()) };
        match (report::collect_diagnostics(&mut world, &req), c["raised"].as_str()) {
            (Ok(got), None) => assert_eq!(dumps(&got, true), c["answer"].as_str().unwrap(), "{name}"),
            (Err(Failed::Raised(t, _)), Some(want)) => assert_eq!(t, want, "{name}"),
            (got, want) => panic!("{name}: got {got:?}, Python {want:?}"),
        }
        checked += 1;
    }
    assert_eq!(checked, 36);
}

#[test]
fn the_page_is_rendered_as_python_renders_it() {
    let mut checked = 0;
    for c in cases().iter().filter(|c| c["kind"] == "render") {
        let name = c["name"].as_str().unwrap();
        match (report::render_html(c["text"].as_str().unwrap()), c["raised"].as_str()) {
            (Ok(page), None) => assert_eq!(page, c["page"].as_str().unwrap(), "{name}"),
            (Err(Failed::Raised(t, _)), Some(want)) => assert_eq!(t, want, "{name}"),
            (got, want) => panic!("{name}: got {got:?}, Python {want:?}"),
        }
        checked += 1;
    }
    assert_eq!(checked, 13);
}

struct Routes {
    sfw: bool,
    launch: Option<String>,
    flushed: usize,
    logged: Vec<Value>,
}

impl ReportRoutes for Routes {
    fn is_sfw(&mut self) -> bool {
        self.sfw
    }
    fn flush(&mut self) {
        self.flushed += 1;
    }
    fn launch_id_env(&mut self) -> Option<String> {
        self.launch.clone()
    }
    fn log_warning(&mut self, message: &str, event: &str) {
        self.logged.push(json!([message, "WARN", event]));
    }
    fn utc_stamp(&mut self) -> String {
        "STAMP".into()
    }
}

#[test]
fn the_routes_answer_as_python_answers() {
    let mut checked = 0;
    for c in cases().iter().filter(|c| c["kind"] == "route") {
        let name = c["name"].as_str().unwrap();
        let mut host = Routes { sfw: c["mode"] == "sfw", launch: c["env_launch"].as_str().map(str::to_string), flushed: 0, logged: Vec::new() };
        let scope = c["scope"].as_str().unwrap_or("");
        let html = c["route"] == "report/html";
        let mut asked = Vec::new();
        let got: Download = match report::report_launch(&mut host, scope) {
            None => report::report_refused(),
            Some(launch) => {
                let (items, max): (Vec<&str>, Value) =
                    if html { (report::HTML_ITEMS.to_vec(), json!(report::REPORT_MAX_CHARS)) } else { (report::REPORT_ITEMS.to_vec(), json!(report::REPORT_MAX_CHARS)) };
                asked.push(json!({"launch_id": launch, "requested_items": items, "max_chars": max}));
                let collected = match c["outcome"].as_str().unwrap() {
                    "done" => Collected::Done(json!({"text": c["report_text"]})),
                    "timeout" => Collected::TimedOut,
                    _ => Collected::Raised("RuntimeError".into(), format!("the report broke é {}", "x".repeat(1100))),
                };
                if html {
                    report::report_html(&mut host, collected)
                } else {
                    report::report_download(&mut host, scope, collected)
                }
            }
        };
        assert_eq!(got.status as u64, c["status"].as_u64().unwrap(), "{name}");
        assert_eq!(got.body, c["body"].as_str().unwrap(), "{name}");
        let headers = c["headers"].as_object().unwrap();
        let content_type = headers["content-type"].as_str().unwrap();
        assert_eq!(got.content_type, content_type, "{name}");
        let mut want: Vec<(String, String)> = headers.iter().filter(|(k, _)| *k != "content-type").map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string())).collect();
        if got.status == 403 {
            // the framework's own length header on a JSON error
            want.retain(|(k, _)| k != "content-length");
        }
        let mut mine: Vec<(String, String)> = got.headers.iter().map(|(k, v)| (k.to_lowercase(), v.clone())).collect();
        if html {
            // the framework counts the page's length for an HTML answer
            want.retain(|(k, _)| k != "content-length");
        }
        want.sort();
        mine.sort();
        assert_eq!(mine, want, "{name}");
        assert_eq!(Value::Array(host.logged), c["logged"], "{name}");
        assert_eq!(host.flushed as u64, c["flushed"].as_u64().unwrap(), "{name}");
        assert_eq!(Value::Array(asked), c["asked"], "{name}");
        checked += 1;
    }
    assert_eq!(checked, 13);
}
