//! Replays `bundle_route_cases.json` (recorded from Python by `tools/parity/gen_bundle_route_vectors.py`) on `ax_diag::log_bundle`:
//! `system_text` from the facts Python read, `collect_extras` from the reads it made (the parts compared in order as JSON text), and
//! the `logs.zip` route with the bundle made, failed or timed out.

use ax_core::pyjson::dumps;
use ax_diag::log_bundle::{self, BundleAnswer, BundleRoutes, ExtrasHost, Raised, SystemFacts};
use ax_diag::report;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn cases() -> Vec<Value> {
    let all: Value = serde_json::from_str(include_str!("bundle_route_cases.json")).unwrap();
    all["cases"].as_array().unwrap().clone()
}

fn text(v: &Value) -> String {
    v.as_str().unwrap().to_string()
}

#[test]
fn the_system_facts_are_written_as_python_writes_them() {
    let mut checked = 0;
    for c in cases().iter().filter(|c| c["kind"] == "system") {
        let f = &c["facts"];
        let pair = |v: &Value, a: usize, b: usize| v.as_array().map(|x| (x[a].as_f64().unwrap(), x[b].as_f64().unwrap()));
        let out = text(&f["ffmpeg_out"]);
        let facts = SystemFacts {
            app_version: f["app_version"].as_str().unwrap_or("?").into(),
            app_commit: text(&f["app_commit"]),
            time: text(&c["time"]),
            platform: text(&f["platform"]),
            machine: text(&f["machine"]),
            runtime: text(&c["runtime"]),
            cpu_cores: f["cpu"].as_u64(),
            data_folder: f["data"].as_str().unwrap_or("?").into(),
            log_folder: f["log"].as_str().unwrap_or("?").into(),
            // shutil.disk_usage gives (total, used, free)
            disk: pair(&f["disk"], 0, 2),
            memory: pair(&f["memory"], 0, 1),
            ffmpeg: f["ffmpeg"].as_str().map(str::to_string),
            ffmpeg_version: match out.strip_prefix("raises:") {
                Some(kind) => Err(kind.to_string()),
                None => Ok(out),
            },
        };
        assert_eq!(log_bundle::system_text(&facts), text(&c["text"]), "{}", c["name"]);
        checked += 1;
    }
    assert_eq!(checked, 17);
}

struct Reads {
    w: Value,
    now: String,
    asked: Vec<Value>,
}

impl Reads {
    fn read(&self, name: &str, key: &str) -> Result<Value, Raised> {
        if self.raises(name) {
            return Err(("RuntimeError".into(), format!("{name} broke")));
        }
        Ok(self.w[key].clone())
    }
    fn raises(&self, name: &str) -> bool {
        self.w["raises"].as_array().unwrap().iter().any(|r| r == name)
    }
}

impl ExtrasHost for Reads {
    fn system_facts(&mut self) -> Result<SystemFacts, Raised> {
        // the generator patches `system_text` to this text; the facts are checked above
        self.read("system", "raises").map(|_| SystemFacts {
            app_version: "?".into(),
            app_commit: String::new(),
            time: String::new(),
            platform: String::new(),
            machine: String::new(),
            runtime: String::new(),
            cpu_cores: None,
            data_folder: String::new(),
            log_folder: String::new(),
            disk: None,
            memory: None,
            ffmpeg: None,
            ffmpeg_version: Ok(String::new()),
        })
    }
    fn environ(&mut self) -> Vec<(String, String)> {
        self.w["environ"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), text(v))).collect()
    }
    fn ignored_errors(&mut self) -> Result<Value, Raised> {
        self.asked.push(json!(["ignored", 200]));
        self.read("ignored", "ignored")
    }
    fn now_iso(&mut self) -> String {
        self.now.clone()
    }
    fn browser_snapshot(&mut self) -> Result<Value, Raised> {
        self.read("browser", "browser")
    }
    fn recent_structured_events(&mut self, limit: i64) -> Result<Value, Raised> {
        self.asked.push(json!(["recent", limit]));
        self.read("recent", "recent")
    }
    fn route_usage(&mut self) -> Result<Value, Raised> {
        self.read("route_usage", "route_usage")
    }
    fn database_health(&mut self) -> Result<Value, Raised> {
        self.read("database", "database")
    }
    fn report(&mut self) -> Option<Result<String, Raised>> {
        if self.w["no_report"] == json!(true) {
            return None;
        }
        if self.raises("report_timeout") {
            return Some(log_bundle::bundle_report_text(None));
        }
        Some(self.read("report", "report").map(|v| text(&v)))
    }
    fn latest_events(&mut self, limit: i64) -> Result<Vec<(Value, Value, Value)>, Raised> {
        assert_eq!(limit, 5000);
        let rows = self.read("events", "rows")?;
        Ok(rows.as_array().unwrap().iter().map(|r| (r["level"].clone(), r["message"].clone(), r["created_at"].clone())).collect())
    }
}

/// The system facts' text as the generator patched it.
fn with_patched_system(mut extras: Vec<(String, Value)>) -> Vec<(String, Value)> {
    for (name, value) in &mut extras {
        if name == "system/system.txt" {
            *value = json!("system facts\n");
        }
    }
    extras
}

#[test]
fn the_extras_are_collected_as_python_collects_them() {
    let mut checked = 0;
    for c in cases().iter().filter(|c| c["kind"] == "extras") {
        let name = c["name"].as_str().unwrap();
        let mut host = Reads { w: serde_json::from_str(c["world"].as_str().unwrap()).unwrap(), now: text(&c["now"]), asked: Vec::new() };
        let got = with_patched_system(log_bundle::collect_extras(&mut host));
        let got = Value::Array(got.into_iter().map(|(k, v)| json!([k, v])).collect());
        assert_eq!(dumps(&got, true), c["extras"].as_str().unwrap(), "{name}");
        assert_eq!(Value::Array(host.asked), c["asked"], "{name}");
        checked += 1;
    }
    assert_eq!(checked, 10);
}

struct Route {
    sfw: bool,
    outcome: String,
    downloads: PathBuf,
    temp: PathBuf,
    calls: Vec<Value>,
    removed: Vec<PathBuf>,
}

const BUNDLE: &str = "archive-x-logs-2027-01-15_08-12-45.zip";

impl BundleRoutes for Route {
    fn is_sfw(&mut self) -> bool {
        self.sfw
    }
    fn downloads_dir(&mut self) -> std::io::Result<PathBuf> {
        self.calls.push(json!(["downloads_dir"]));
        Ok(self.downloads.clone())
    }
    fn temp_dir(&mut self) -> std::io::Result<PathBuf> {
        self.calls.push(json!(["mkdtemp", "archive-x-logs-"]));
        Ok(self.temp.clone())
    }
    fn build(&mut self, folder: &Path) -> Result<(PathBuf, Value), Raised> {
        let place = if folder == self.temp { "TEMP" } else { "DOWNLOADS" };
        self.calls.push(json!(["wait_for", log_bundle::BUNDLE_WAIT_SECONDS]));
        self.calls.push(json!(["collect_extras", "FFMPEG"]));
        self.calls.push(json!(["build_to_file", place, ["system/system.txt"]]));
        match self.outcome.as_str() {
            "raise" => Err(("OSError".into(), "[Errno 28] No space left on device".into())),
            "timeout" => Err(("TimeoutError".into(), String::new())),
            _ => Ok((folder.join(BUNDLE), json!({"files": [{"name": "a"}, {"name": "b"}, {"name": "c"}], "skipped": [{"name": "d"}]}))),
        }
    }
    fn remove_dir(&mut self, folder: &Path) {
        self.removed.push(folder.to_path_buf());
    }
    fn file_size(&mut self, path: &Path) -> std::io::Result<u64> {
        assert_eq!(path.file_name().unwrap(), BUNDLE);
        Ok(100)
    }
}

#[test]
fn the_bundle_route_answers_as_python_answers() {
    let mut checked = 0;
    for c in cases().iter().filter(|c| c["kind"] == "route") {
        let name = c["name"].as_str().unwrap();
        let downloads = std::env::temp_dir().join("ax-bundle-route").join("Downloads");
        let temp = std::env::temp_dir().join("ax-bundle-route").join("archive-x-logs-1");
        let mut host = Route { sfw: c["mode"] == "sfw", outcome: text(&c["outcome"]), downloads: downloads.clone(), temp: temp.clone(), calls: Vec::new(), removed: Vec::new() };
        let save = c["save"].as_str().map_or(0, |s| s.parse().unwrap());
        let answer = log_bundle::logs_zip(&mut host, save, c["client"].as_str().unwrap());
        let status = c["status"].as_u64().unwrap() as u16;
        let mut temp_left = false;
        match answer {
            BundleAnswer::Json(code, body) => {
                assert_eq!(code, status, "{name}");
                // the saved bundle's path, with the Downloads folder named as the generator names it (any separator)
                let mut body = body;
                if let Some(path) = body.get("path").and_then(Value::as_str) {
                    let inside = Path::new(path).strip_prefix(&downloads).expect("saved into Downloads");
                    let shown = format!("DOWNLOADS/{}", inside.to_string_lossy().replace('\\', "/"));
                    body["path"] = json!(shown);
                }
                let body = ax_core::pyjson::dumps_with(&body, false, (",", ":"));
                assert_eq!(body, c["body"].as_str().unwrap(), "{name}");
                assert_eq!(c["headers"]["content-type"], "application/json", "{name}");
                temp_left = host.calls.first() == Some(&json!(["mkdtemp", "archive-x-logs-"])) && !host.removed.contains(&temp);
            }
            BundleAnswer::File { path, filename, folder } => {
                assert_eq!(status, 200, "{name}");
                assert_eq!(path, temp.join(BUNDLE), "{name}");
                // the folder goes once the file is sent
                assert_eq!(folder, temp, "{name}");
                let want: Vec<(String, String)> = c["headers"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), text(v))).collect();
                let mut mine = log_bundle::file_headers(&filename);
                mine.sort();
                assert_eq!(mine, want, "{name}");
            }
            BundleAnswer::ServerError => panic!("{name}: Python made no 500 of its own here"),
        }
        assert_eq!(temp_left, c["temp_left"].as_bool().unwrap(), "{name}");
        let calls: Value = serde_json::from_str(c["calls"].as_str().unwrap()).unwrap();
        assert_eq!(Value::Array(host.calls.clone()), calls, "{name}");
        // the stream is flushed inside the build (once each time it runs)
        assert_eq!(c["flushed"].as_u64().unwrap(), u64::from(!calls.as_array().unwrap().is_empty()), "{name}");
        let seen: Value = serde_json::from_str(c["report"].as_str().unwrap()).unwrap();
        if let Some(seen) = seen.as_array().filter(|s| !s.is_empty()) {
            let items: Vec<&str> = report::REPORT_ITEMS.to_vec();
            assert_eq!(seen[0], json!(["asked", {"launch_id": null, "requested_items": items, "max_chars": report::REPORT_MAX_CHARS}]), "{name}");
            assert_eq!(seen[1], json!(["waited", log_bundle::REPORT_WAIT_SECONDS]), "{name}");
            let got = match c["outcome"].as_str().unwrap() {
                "report" => log_bundle::bundle_report_text(Some(&json!({"text": "the report"}))),
                _ => log_bundle::bundle_report_text(None),
            };
            let got = match got {
                Ok(t) => json!(["text", t]),
                Err((t, m)) => json!(["raised", t, m]),
            };
            assert_eq!(seen[2], got, "{name}");
        }
        checked += 1;
    }
    assert_eq!(checked, 14);
}

#[test]
fn the_report_text_is_blank_for_nothing() {
    assert_eq!(log_bundle::bundle_report_text(Some(&json!({"text": null}))), Ok(String::new()));
    assert_eq!(log_bundle::bundle_report_text(Some(&json!({}))), Ok(String::new()));
    assert_eq!(log_bundle::bundle_report_text(Some(&json!({"text": 5}))), Ok("5".into()));
}

#[test]
fn a_name_that_needs_quoting_is_written_as_starlette_writes_it() {
    let h = log_bundle::file_headers("logs é 1.zip");
    assert_eq!(h[1].1, "attachment; filename*=utf-8''logs%20%C3%A9%201.zip");
    // `urllib.parse.quote` leaves letters, digits, `_.-~` and `/`
    assert_eq!(log_bundle::file_headers("a~b/c_d-e.zip")[1].1, "attachment; filename=\"a~b/c_d-e.zip\"");
}
