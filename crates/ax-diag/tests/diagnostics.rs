//! Replays `diagnostics_cases.json`, recorded from `core/diagnostics.py` by `tools/parity/gen_diagnostics_vectors.py`.

use ax_core::pyjson::dumps;
use ax_diag::diagnostics::{correlation_summary, redact_text, safe, structured_event_tail, tail_file, BrowserDiagnostics};
use serde_json::{json, Value};
use std::path::Path;

fn cases() -> Value {
    serde_json::from_str(include_str!("diagnostics_cases.json")).expect("cases")
}

fn parse(text: &Value) -> Value {
    serde_json::from_str(text.as_str().unwrap()).expect("json")
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap()).collect()
}

/// Writes a case's event files (the current one and its rotated copies) into a new folder and gives the current file's path.
fn write_files(dir: &Path, files: &Value) -> std::path::PathBuf {
    let path = dir.join("system_events.jsonl");
    for (suffix, data) in files.as_object().unwrap() {
        let p = dir.join(format!("system_events.jsonl{suffix}"));
        match data.as_str() {
            Some(hex) => std::fs::write(&p, unhex(hex)).unwrap(),
            None => std::fs::create_dir(&p).unwrap(),
        }
    }
    path
}

#[test]
fn lines_and_values_are_redacted_like_python() {
    let all = cases();
    for pair in all["redact"].as_array().unwrap() {
        assert_eq!(redact_text(pair[0].as_str().unwrap()), pair[1].as_str().unwrap(), "{}", pair[0]);
    }
    for pair in all["safe"].as_array().unwrap() {
        assert_eq!(dumps(&safe(&parse(&pair[0])), true), pair[1].as_str().unwrap(), "{}", pair[0]);
    }
}

#[test]
fn file_tails_are_pythons() {
    let all = cases();
    let dir = tempfile::tempdir().unwrap();
    for case in all["file_tails"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let path = dir.path().join(name.replace(' ', "_"));
        if let Some(hex) = case["data"].as_str() {
            std::fs::write(&path, unhex(hex)).unwrap();
        }
        let got = tail_file(&path, case["limit"].as_i64().unwrap()).unwrap_or_else(|_| panic!("{name}: unsure"));
        let want: Vec<String> = serde_json::from_value(case["lines"].clone()).unwrap();
        assert_eq!(got, want, "{name}");
    }
}

#[test]
fn event_tails_are_pythons() {
    let all = cases();
    for case in all["tails"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = write_files(dir.path(), &case["files"]);
        let got = structured_event_tail(&path, case["backups"].as_i64().unwrap(), case["limit"].as_i64().unwrap()).unwrap_or_else(|_| panic!("{name}: unsure"));
        assert_eq!(dumps(&Value::Array(got.events), true), case["events"].as_str().unwrap(), "{name}");
        assert_eq!(got.unreadable as u64, case["noted"].as_u64().unwrap(), "{name}: lines noted");
    }
}

#[test]
fn lines_only_python_reads_are_left_to_it() {
    let all = cases();
    for case in all["unsure_tails"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = write_files(dir.path(), &case["files"]);
        assert!(structured_event_tail(&path, case["backups"].as_i64().unwrap(), case["limit"].as_i64().unwrap()).is_err(), "{name}: Rust read it");
    }
}

#[test]
fn correlation_summaries_are_pythons() {
    let all = cases();
    let health = parse(&all["health"]);
    let window = all["incident_window"].as_f64().unwrap();
    for case in all["correlations"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let events: Vec<Value> = serde_json::from_value(parse(&case["events"])).unwrap();
        let cli = case["cli"].as_u64().unwrap_or(0) as usize;
        let got = match correlation_summary(&events, cli, health.clone(), window) {
            Ok(v) => Value::String(dumps(&v, true)),
            Err(e) => json!({"raises": e.type_name()}),
        };
        assert_eq!(got, case["answer"], "{name}");
    }
}

#[test]
fn browser_reports_merge_like_python() {
    let all = cases();
    let b = &all["browser"];
    let ops: Vec<Value> = serde_json::from_value(parse(&b["ops"])).unwrap();
    let times: Vec<String> = serde_json::from_value(b["times"].clone()).unwrap();
    let mut state = BrowserDiagnostics::default();
    for (i, (op, want)) in ops.iter().zip(b["snapshots"].as_array().unwrap()).enumerate() {
        let field = |k: &str| op.get(k).cloned().unwrap_or(Value::Null);
        state.ingest(&field("session_id"), &field("snapshot"), &field("resources"), &field("events"), &times[i % 3], b["max_resources"].as_i64().unwrap());
        assert_eq!(dumps(&state.snapshot(), true), want.as_str().unwrap(), "op {i} {op}");
    }
}
