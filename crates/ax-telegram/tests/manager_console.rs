//! Replays `manager_console_cases.json` (recorded from Python by `tools/parity/gen_manager_console_vectors.py`): the state files read
//! and written in a temporary folder, the questions, the channel list and choice, the menu, and the small helpers.

mod winpath;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};
use winpath::*;

use ax_telegram::manager_console::{
    ask_yes_no, candidate_session_paths, choose_channel, choose_channel_from_catalog, is_photo_message, load_channel_catalog, load_json, main_menu, print_channel_catalog,
    save_json, source_thumbnail_name, CatalogEntry, Chosen, ConsoleHost, DialogChannel, MenuJob, OpenedChannel,
};
use ax_telegram::thumbnail_capture::PyError;
use serde_json::{json, Map, Value};

const CASES: &str = include_str!("manager_console_cases.json");

static DIRS: AtomicUsize = AtomicUsize::new(0);

fn temp_root() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ax-console-{}-{}", std::process::id(), DIRS.fetch_add(1, Ordering::SeqCst)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    unverbatim(dir.canonicalize().unwrap())
}

struct Host {
    root: String,
    db: bool,
    calls: RefCell<Vec<Value>>,
    answers: RefCell<Vec<String>>,
}

impl Host {
    fn new(root: &Path, case: &Value) -> Self {
        let answers = case["answers"].as_array().map(|a| a.iter().map(|x| x.as_str().unwrap().to_string()).collect()).unwrap_or_default();
        Host { root: root.to_string_lossy().into(), db: case["db"] != false, calls: RefCell::new(vec![]), answers: RefCell::new(answers) }
    }
    fn hide(&self, text: &str) -> String {
        if self.root.is_empty() {
            text.to_string()
        } else {
            posix(text, &[(&self.root, "<root>")])
        }
    }
    fn call(&self, v: Value) {
        self.calls.borrow_mut().push(v);
    }
}

impl ConsoleHost for Host {
    fn print(&self, line: &str) {
        self.call(json!(["print", self.hide(line)]));
    }
    fn input(&self, prompt: &str) -> Result<String, PyError> {
        self.call(json!(["input", prompt]));
        let mut a = self.answers.borrow_mut();
        if a.is_empty() {
            return Err(("KeyboardInterrupt".into(), String::new()));
        }
        Ok(a.remove(0))
    }
    fn sleep(&self, seconds: f64) {
        self.call(json!(["sleep", seconds]));
    }
    fn db_log(&self, text: &str, level: &str) {
        if self.db {
            let mut text = self.hide(text);
            if let Some(i) = text.find("JSONDecodeError") {
                text.truncate(i + "JSONDecodeError".len());
            }
            self.call(json!(["db_log", text, level]));
        }
    }
    fn read_config(&self, path: &Path, _default: &Value) -> Value {
        self.call(json!(["read_config", self.hide(&path.to_string_lossy())]));
        json!({"from": "vault"})
    }
    fn write_config(&self, path: &Path, data: &Value) -> Result<(), PyError> {
        self.call(json!(["write_config", self.hide(&path.to_string_lossy()), data]));
        Ok(())
    }
}

fn snapshot(root: &Path) -> Map<String, Value> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Value)>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            if p.is_dir() {
                out.push((rel, Value::Null));
                walk(root, &p, out);
            } else {
                out.push((rel, json!(String::from_utf8_lossy(&std::fs::read(&p).unwrap()))));
            }
        }
    }
    let mut files = vec![];
    walk(root, root, &mut files);
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files.into_iter().collect()
}

fn outcome<T: Into<Value>>(r: Result<T, PyError>, host: &Host) -> Value {
    match r {
        Ok(v) => json!({"ok": v.into()}),
        Err((class, text)) => json!({"error": [class, host.hide(&text)]}),
    }
}

fn compare_calls(label: &str, host: &Host, expected: &Value) {
    let calls = host.calls.borrow();
    let expected = expected.as_array().unwrap();
    for (i, (g, e)) in calls.iter().zip(expected).enumerate() {
        assert_eq!(g, e, "{label}: call {i}");
    }
    assert_eq!(calls.len(), expected.len(), "{label}: number of calls");
}

#[test]
fn state_files_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["state"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let root = temp_root();
        for (name, spec) in case["files"].as_object().cloned().unwrap_or_default() {
            let p = root.join(&name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            if spec["dir"] == true {
                std::fs::create_dir(&p).unwrap();
            } else {
                let bytes = match spec["hex"].as_str() {
                    Some(h) => h.split_whitespace().map(|b| u8::from_str_radix(b, 16).unwrap()).collect(),
                    None => spec["text"].as_str().unwrap().as_bytes().to_vec(),
                };
                std::fs::write(&p, bytes).unwrap();
            }
            if let Some(m) = spec["mtime"].as_u64() {
                let f = std::fs::File::options().write(true).open(&p).unwrap();
                f.set_modified(UNIX_EPOCH + Duration::from_secs(m)).unwrap();
            }
        }
        let host = Host::new(&root, case);
        let path = root.join(case["path"].as_str().unwrap());
        let config = case["path"] == "config.json";
        let result = if case["op"] == "load" {
            json!({"ok": load_json(&host, &path, case.get("default").cloned().unwrap_or(json!({})), config)})
        } else {
            let data: Value = serde_json::from_str(case["data_text"].as_str().unwrap()).unwrap();
            outcome(save_json(&host, &path, &data, config).map(|_| Value::Null), &host)
        };
        assert_eq!(result, case["result"], "{label}");
        let mut calls = case["calls"].clone();
        if cfg!(windows) && case["files"][case["path"].as_str().unwrap_or("")]["dir"] == true {
            // replacing a folder is a PermissionError on Windows (an IsADirectoryError on POSIX), which Python waits out 0.25 s a try
            for c in calls.as_array_mut().unwrap() {
                if c[0] == "sleep" {
                    c[1] = json!(0.25 * (c[1].as_f64().unwrap() / 0.15).round());
                }
            }
        }
        compare_calls(label, &host, &calls);
        assert_eq!(Value::Object(snapshot(&root)), case["after"], "{label}: files");
        std::fs::remove_dir_all(&root).unwrap();
    }
}

fn dialogs(spec: &Value) -> Vec<Option<DialogChannel>> {
    spec.as_array()
        .unwrap()
        .iter()
        .map(|d| {
            (!d.is_null()).then(|| DialogChannel {
                id: d["id"].as_i64().unwrap(),
                broadcast: d["broadcast"] != false,
                title: d["title"].as_str().map(str::to_string),
                username: d["username"].as_str().map(str::to_string),
                dialog_name: d["name"].as_str().map(str::to_string),
            })
        })
        .collect()
}

fn entry_json(e: &CatalogEntry) -> Value {
    json!({"id": e.id, "number": e.number, "title": e.title, "username": e.username})
}

#[test]
fn console_matches_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["console"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let host = Host::new(Path::new(""), case);
        let spec = case.get("dialogs").unwrap_or(&all["dialogs"]).clone();
        let fetch = || {
            host.call(json!(["get_dialogs"]));
            Ok(dialogs(&spec))
        };
        let get_entity = |text: &str| -> Result<OpenedChannel, PyError> {
            host.call(json!(["get_entity", text]));
            match case["entities"].get(text) {
                None => Err(("ValueError".into(), format!("Cannot find any entity corresponding to \"{text}\""))),
                Some(e) if e.get("class").is_some() => Err((e["class"].as_str().unwrap().into(), e["text"].as_str().unwrap().into())),
                Some(e) => {
                    Ok(OpenedChannel { id: e["id"].as_i64().unwrap(), title: e["title"].as_str().map(str::to_string), username: e["username"].as_str().map(str::to_string) })
                }
            }
        };
        let blocked: BTreeSet<i64> = case["blocked"].as_array().map(|b| b.iter().map(|x| x.as_i64().unwrap()).collect()).unwrap_or_default();
        let source = case["source"].as_i64();
        let picked = |catalog: &[CatalogEntry], chosen: Chosen| match chosen {
            Chosen::Listed(i) => {
                let d = spec.as_array().unwrap().iter().find(|d| d["id"].as_i64() == Some(catalog[i].id)).unwrap();
                json!({"id": d["id"], "title": d.get("title").cloned().unwrap_or(Value::Null), "username": d.get("username").cloned().unwrap_or(Value::Null)})
            }
            Chosen::Opened(o) => json!({"id": o.id, "title": o.title, "username": o.username}),
        };
        let result = match case["op"].as_str().unwrap() {
            "ask" => outcome(ask_yes_no(&host, case["prompt"].as_str().unwrap(), case["default"] == true), &host),
            "catalog" => outcome(
                load_channel_catalog(&host, fetch).map(|cat| {
                    print_channel_catalog(&host, &cat, &blocked, source);
                    Value::Array(cat.iter().map(entry_json).collect())
                }),
                &host,
            ),
            "choose" => outcome(
                load_channel_catalog(&host, fetch).and_then(|cat| {
                    let show = case["show"] != false;
                    choose_channel_from_catalog(&host, get_entity, &cat, case["role"].as_str().unwrap(), &blocked, source, show).map(|c| picked(&cat, c))
                }),
                &host,
            ),
            "choose_channel" => {
                let ids: Vec<i64> = case["exclude_ids"].as_array().map(|b| b.iter().map(|x| x.as_i64().unwrap()).collect()).unwrap_or_default();
                outcome(
                    choose_channel(&host, get_entity, fetch, case["role"].as_str().unwrap(), case["exclude_id"].as_i64(), &ids).map(|(cat, c)| picked(&cat, c)),
                    &host,
                )
            }
            _ => outcome(
                main_menu(&host, "9.9").map(|job| match job {
                    None => Value::Null,
                    Some(MenuJob::Transfer) => json!("Transfer"),
                    Some(MenuJob::Duplicate) => json!("Duplicate"),
                    Some(MenuJob::Cleanup) => json!("Cleanup"),
                }),
                &host,
            ),
        };
        assert_eq!(result, case["result"], "{label}");
        compare_calls(label, &host, &case["calls"]);
    }
}

#[test]
fn helpers_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let misc = &all["misc"];
    let photo: Vec<bool> = [false, true, false, false].into_iter().map(is_photo_message).collect();
    assert_eq!(json!(photo), misc["photo"]);
    assert_eq!(json!([source_thumbnail_name(Some("a.jpg")), source_thumbnail_name(None), source_thumbnail_name(None)]), misc["thumb"]);
    let root = temp_root();
    let r = root.to_string_lossy().to_string();
    let got: Vec<Vec<String>> = [("s", "legacy"), ("s", "s"), ("S", "s"), ("x/../s", "s")]
        .iter()
        .map(|(a, b)| candidate_session_paths(&[root.join(a), root.join(b)]).iter().map(|p| posix(&p.to_string_lossy(), &[(&r, "<root>")])).collect())
        .collect();
    assert_eq!(json!(got), misc["sessions"]);
    std::fs::remove_dir_all(&root).unwrap();
}
