//! Replays `snapshot_tools_cases.json` (recorded from Python by `tools/parity/gen_snapshot_tools_vectors.py`): the frame check, the
//! distinct-frame counts over the committed fixture images, and the FFmpeg runner over real `sh` commands.
//!
//! A decoder's own failure text (Pillow's "Truncated File Read", say) is not reproduced: the error's class is compared for those,
//! and the full text for every message Python itself writes.

mod winpath;
use std::cell::Cell;
use std::fs;
use std::path::Path;
use winpath::*;

use ax_telegram::snapshot_tools::{count_distinct_jpegs, run_snapshot_ffmpeg, snapshot_frame_diversity, validate_snapshot_jpeg};
use serde_json::{json, Value};

const CASES: &str = include_str!("snapshot_tools_cases.json");

fn fixtures() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/snapshot_jpegs"))
}

#[test]
fn validate_matches_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["validate"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("frame.jpg");
        if name != "(missing)" {
            fs::copy(fixtures().join(name), &path).unwrap();
        }
        match validate_snapshot_jpeg(&path) {
            Ok(()) => assert_eq!(case["ok"], true, "{name}"),
            Err((class, text)) => {
                assert_eq!(Some(class.as_str()), case["error"].as_str(), "{name}: {text}");
                if matches!(class.as_str(), "RuntimeError" | "UnidentifiedImageError") {
                    assert_eq!(posix(&text, &[(&path.display().to_string(), "<path>")]), case["text"].as_str().unwrap(), "{name}");
                }
            }
        }
    }
}

#[test]
fn distinct_counts_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["folders"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("frames");
        if case["missing"] != true {
            fs::create_dir(&base).unwrap();
            for (i, name) in case["frames"].as_array().unwrap().iter().enumerate() {
                fs::copy(fixtures().join(name.as_str().unwrap()), base.join(format!("frame_{:02}.jpg", i + 1))).unwrap();
            }
            if let Some(others) = case["others"].as_object() {
                for (target, name) in others {
                    fs::copy(fixtures().join(name.as_str().unwrap()), base.join(target)).unwrap();
                }
            }
        }
        assert_eq!(json!(count_distinct_jpegs(&base)), case["distinct"], "{label}: distinct");
        let (frames, distinct) = snapshot_frame_diversity(&base);
        assert_eq!(json!([frames, distinct]), case["diversity"], "{label}: diversity");
    }
}

#[test]
fn runner_matches_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["runs"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let cmd: Vec<String> = case["cmd"].as_array().unwrap().iter().map(|c| c.as_str().unwrap().to_string()).collect();
        let calls = Cell::new(0u64);
        let control = |mode: &Value| {
            calls.set(calls.get() + 1);
            mode == "always" || mode.as_u64().is_some_and(|n| calls.get() >= n)
        };
        let mode = case["control"].clone();
        let watch = || control(&mode);
        let cancelled: Option<&dyn Fn() -> bool> = if case.get("control").is_some() { Some(&watch) } else { None };
        match run_snapshot_ffmpeg(&cmd, case["timeout"].as_u64().unwrap(), cancelled) {
            Ok((code, stdout, stderr)) => {
                let head = |b: &[u8]| b.iter().take(64).map(|&c| c as char).collect::<String>();
                if cfg!(windows) && case["code"].as_i64().is_some_and(|c| c < 0) {
                    // a POSIX signal (Python's negative return code): Windows has none, and `sh` there exits non-zero instead
                    assert_ne!(code, 0, "{label}");
                } else {
                    assert_eq!(json!(code), case["code"], "{label}");
                }
                assert_eq!(
                    json!([stdout.len(), head(&stdout), stderr.len(), head(&stderr)]),
                    json!([case["stdout_len"], case["stdout"], case["stderr_len"], case["stderr"]]),
                    "{label}"
                );
            }
            Err((class, text)) => {
                assert_eq!(Some(class.as_str()), case["error"].as_str(), "{label}: {text}");
                assert_eq!(text, case["text"].as_str().unwrap(), "{label}");
            }
        }
    }
}
