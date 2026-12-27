//! Replays `media_manager_console_cases.json`, recorded from Python's `media_manager/runner.py` and the helpers of
//! `media_manager/telegram_media_manager.py` by `tools/parity/gen_media_manager_console_vectors.py`.

use std::cell::{Cell, RefCell};

use ax_telegram::media_manager::*;
use serde_json::{json, Value};

const CASES: &str = include_str!("media_manager_console_cases.json");

fn all() -> Value {
    serde_json::from_str(CASES).unwrap()
}

/// A float the recording keeps as text (infinity, not a number), or a number; `None` and `""` are 0 (`float(value or 0)`).
fn float_of(v: &Value) -> f64 {
    match v {
        Value::Null => 0.0,
        Value::String(s) if s.is_empty() => 0.0,
        Value::String(s) => s.parse().unwrap(),
        other => other.as_f64().unwrap(),
    }
}

/// A result as the recording keeps it: a float JSON cannot hold as its text.
fn shown(f: f64) -> Value {
    if f.is_nan() {
        json!("nan")
    } else if f.is_infinite() {
        json!(if f > 0.0 { "inf" } else { "-inf" })
    } else {
        json!(f)
    }
}

#[test]
fn modes_are_pythons() {
    let c = all();
    for m in c["modes"].as_array().unwrap() {
        let job_type = m["job_type"].as_str().unwrap_or("");
        let got = resolve_job_mode(job_type, &m["detail"]);
        match got {
            Ok(mode) => assert_eq!(json!(mode), m["ok"], "{m}"),
            Err(text) => {
                assert_eq!(m["error"], "RuntimeError", "{m}");
                assert_eq!(text, "Choose a Telegram Media Manager workflow");
            }
        }
    }
    for (mode, name) in c["mode_names"].as_object().unwrap() {
        assert_eq!(mode_name(mode), name.as_str().unwrap());
    }
    assert_eq!(MODES.len(), c["mode_names"].as_object().unwrap().len());
    let mut ours: Vec<&str> = VIDEO_EXTENSIONS.to_vec();
    ours.sort();
    let theirs: Vec<&str> = c["video_extensions"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    assert_eq!(ours, theirs);
}

#[test]
fn helpers_are_pythons() {
    let c = all();
    for h in c["human"].as_array().unwrap() {
        assert_eq!(json!(human_size(float_of(&h["value"]))), h["ok"], "{}", h["value"]);
    }
    for n in c["names"].as_array().unwrap() {
        let name = match n["name"].as_str() {
            Some("raise") | None => None,
            Some(s) => Some(s),
        };
        assert_eq!(json!(safe_video_name(name, n["id"].as_i64().unwrap())), n["ok"], "{}", n["name"]);
    }
    for t in c["thumbs"].as_array().unwrap() {
        let got = source_thumbnail_filename_candidates(t["name"].as_str().unwrap_or(""));
        match (got, t.get("ok")) {
            (Some(set), Some(want)) => assert_eq!(json!(set.into_iter().collect::<Vec<_>>()), *want, "{}", t["name"]),
            (None, None) => {}
            (got, _) => panic!("{}: {got:?} against {t}", t["name"]),
        }
    }
    for t in c["times"].as_array().unwrap() {
        let value = match &t["value"] {
            Value::Null => "None".to_string(),
            v => v.as_str().unwrap().to_string(),
        };
        assert_eq!(shown(ffmpeg_time_seconds(&value)), t["ok"], "{value:?}");
    }
}

struct Host {
    clock: Cell<f64>,
    db: bool,
    kept: RefCell<Vec<String>>,
    logs: RefCell<Vec<Value>>,
}

impl ConsoleHost for Host {
    fn keep_line(&self, line: &str) {
        self.kept.borrow_mut().push(line.into());
    }

    fn log(&self, message: &str, level: &str) -> Option<()> {
        self.db.then(|| self.logs.borrow_mut().push(json!([message, level])))
    }

    fn monotonic(&self) -> f64 {
        self.clock.get()
    }
}

/// `str(a)` of a recorded print argument.
fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[test]
fn the_console_reads_what_python_reads() {
    let c = all();
    for case in c["console"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let host = Host { clock: Cell::new(0.0), db: case.get("db").is_some(), kept: RefCell::new(Vec::new()), logs: RefCell::new(Vec::new()) };
        let mut console = Console::new();
        for (i, (step, want)) in case["steps"].as_array().unwrap().iter().zip(case["after"].as_array().unwrap()).enumerate() {
            let mut asked = Value::Null;
            match step[0].as_str().unwrap() {
                "clock" => host.clock.set(step[1].as_f64().unwrap()),
                "print" => {
                    let args: Vec<String> = step[1].as_array().unwrap().iter().map(text_of).collect();
                    let args: Vec<&str> = args.iter().map(String::as_str).collect();
                    let sep = step.get(2).and_then(Value::as_str).unwrap_or(" ");
                    let end = match step.get(3) {
                        None => Some("\n"),
                        Some(Value::Null) => None,
                        Some(v) => v.as_str(),
                    };
                    console.print(&host, &args, sep, end);
                }
                _ => {
                    let answer = step[2].as_str().unwrap();
                    let text = console.ask(step[1].as_str().unwrap());
                    let (prompt, live) = (console.prompt.clone(), console.live.clone());
                    console.answered(&host, &text, answer);
                    asked = json!({"prompt": prompt, "live": live, "returned": answer});
                }
            }
            let got = json!({"console": console.snapshot(0), "heartbeats": console.heartbeats, "asked": asked, "kept": *host.kept.borrow(),
                             "logs": *host.logs.borrow()});
            assert_eq!(got, *want, "{label:?}, step {i}: {step}");
        }
    }
}
