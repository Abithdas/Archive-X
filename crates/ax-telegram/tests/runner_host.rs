//! Replays `runner_host_cases.json` (recorded from Python by `tools/parity/gen_runner_host_vectors.py`): the dependency summary, what
//! the runner gives the Media Manager from the preflight (the thumbnails reason, the startup errors, `PATH`), and the source
//! diagnostics with what they printed and logged.

use ax_telegram::mover_scan::PyFault;
use ax_telegram::runner_host::{diagnose_source, path_with_tools, posix_dirname, startup_errors, summary_lines, thumbnails_unavailable_reason, DbLog, DiagMessage};
use serde_json::{json, Value};

fn cases() -> Value {
    serde_json::from_str(include_str!("runner_host_cases.json")).unwrap()
}

#[test]
fn the_preflight_reads_as_python() {
    for case in cases()["load"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let p = &case["preflight"];
        assert_eq!(json!(summary_lines(p)), case["summary"], "{name}: summary");
        assert_eq!(json!(thumbnails_unavailable_reason(p)), case["reason"], "{name}: reason");
        assert_eq!(json!(startup_errors(p)), case["startup_errors"], "{name}: startup errors");
        let path = path_with_tools(p, case["path_before"].as_str().unwrap(), ":", posix_dirname);
        assert_eq!(path, case["path"].as_str().unwrap(), "{name}: PATH");
    }
}

#[test]
fn posix_dirname_is_pythons() {
    for (path, dir) in [("/a/b", "/a"), ("/a//b", "/a"), ("a", ""), ("/a", "/"), ("//a", "//"), ("a/b/", "a/b"), ("", "")] {
        assert_eq!(posix_dirname(path), dir, "{path}");
    }
}

#[test]
fn source_diagnostics_read_as_python() {
    for case in cases()["diagnose"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let mut messages: Vec<Result<DiagMessage, PyFault>> = vec![];
        for run in case["messages"].as_array().unwrap() {
            let m = &run[1];
            let kind = m["kind"].as_str().unwrap();
            let d = DiagMessage {
                video: kind == "video",
                is_video: kind == "video" || kind == "file",
                is_image: kind == "image",
                media: kind != "text",
                width: m["w"].as_i64().unwrap(),
                height: m["h"].as_i64().unwrap(),
            };
            messages.extend(std::iter::repeat_n(Ok(d), run[0].as_u64().unwrap() as usize));
        }
        if let Some(at) = case.get("error_at").and_then(Value::as_u64) {
            messages.insert(at as usize, Err(PyFault { class: "ConnectionError".into(), text: "Connection to Telegram failed".into(), seconds: 0 }));
        }
        let title = [&case["title"], &case["username"]].into_iter().find_map(|v| v.as_str().filter(|s| !s.is_empty()).map(str::to_string)).unwrap_or_default();
        let title = if case.get("title").is_some() { title } else { "Source".into() };
        let id = (case["id"] != "none").then_some("5001");
        let events = std::cell::RefCell::new(vec![]);
        let mut print = |line: &str| events.borrow_mut().push(json!(["print", line]));
        let mut log = |text: &str, level: &str| events.borrow_mut().push(json!(["log", text, level]));
        let db: Option<DbLog<'_>> = if case["db"] == false { None } else { Some(&mut log) };
        let mode = case["mode"].as_str().unwrap_or("VIDEO");
        diagnose_source(&mut print, db, &title, id, messages, mode, case["any"] == true);
        assert_eq!(json!(*events.borrow()), case["events"], "{name}");
    }
}
