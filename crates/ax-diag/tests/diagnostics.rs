//! Replays `diagnostics_cases.json`, recorded from `core/diagnostics.py` by `tools/parity/gen_diagnostics_vectors.py`.

use ax_core::pyjson::dumps;
use ax_diag::diagnostics::{
    correlation_summary, event_item, event_line, redact_text, safe, structured_event_tail, tail_file, BrowserDiagnostics, EventError, EventInput, EventStream, Origin,
};
use ax_diag::observability::{Ledger, LedgerConfig};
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

#[test]
fn recorded_events_and_their_files_are_pythons() {
    let all = cases();
    let caller = parse(&all["caller"]).as_object().unwrap().clone();
    for case in all["streams"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let ctx = parse(&case["ctx"]).as_object().unwrap().clone();
        let config = LedgerConfig {
            max_recent: all["recent_limit"].as_u64().unwrap() as usize,
            max_errors: 100,
            dedup_window: all["dedup_window"].as_f64().unwrap(),
            incident_window: 15.0,
        };
        let mut ledger = Ledger::new(config, 1000.0, "2027-01-01T00:00:00+00:00");
        let dir = tempfile::tempdir().unwrap();
        // recorded where lines end in `\n`; on Windows Python's own file (and `EventStream::new`) ends them in `\r\n`
        let mut stream = EventStream::with_newline(dir.path().join("system_events.jsonl"), case["max_bytes"].as_u64().unwrap(), case["backups"].as_i64().unwrap(), "\n");
        let ops: Vec<Value> = serde_json::from_value(parse(&case["ops"])).unwrap();
        for (i, op) in ops.iter().enumerate() {
            let a = &op["args"];
            let s = |k: &str| a.get(k).and_then(Value::as_str);
            let tb = case["tracebacks"][i].as_str();
            let error = a
                .get("error")
                .map(|e| EventError { type_name: e["type"].as_str().unwrap(), message: e["message"].as_str().unwrap(), traceback: tb.unwrap() });
            let input = EventInput {
                event: s("event").unwrap(),
                level: s("level").unwrap_or("INFO"),
                message: s("message").unwrap_or(""),
                job_id: s("job_id"),
                pipeline: a.get("pipeline"),
                operation: s("operation"),
                error,
                details: a.get("details").and_then(Value::as_object),
            };
            let origin = Origin { now_iso: op["now"].as_str().unwrap(), pid: 4242, tid: 777, launch_env: case["env"].as_str() };
            let item = event_item(&input, &ctx, &origin);
            assert_eq!(dumps(&Value::Object(item.clone()), true), case["given"][i].as_str().unwrap(), "{name}: op {i}");
            let item = safe(&Value::Object(item)).as_object().unwrap().clone();
            let event = ledger.ingest(&item, &ctx, &caller, op["mono"].as_f64().unwrap()).unwrap();
            if let Some(line) = event_line(event) {
                assert!(!stream.append(&line).unwrap().rotation_failed, "{name}: op {i}");
            }
        }
        let mut got = serde_json::Map::new();
        let mut names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        for n in names {
            got.insert(n.clone(), std::fs::read_to_string(dir.path().join(&n)).unwrap().into());
        }
        assert_eq!(Value::Object(got), case["files"], "{name}");
    }
}

#[test]
fn the_stream_ends_lines_as_python_does_on_this_system() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("system_events.jsonl");
    let mut stream = EventStream::new(&path, 1 << 20, 5);
    stream.append("{\"a\":1}\n").unwrap();
    stream.append("{\"b\":2}\n").unwrap();
    let want = if cfg!(windows) { "{\"a\":1}\r\n{\"b\":2}\r\n" } else { "{\"a\":1}\n{\"b\":2}\n" };
    assert_eq!(std::fs::read_to_string(&path).unwrap(), want);
    let mut crlf = EventStream::with_newline(dir.path().join("crlf.jsonl"), 1 << 20, 5, "\r\n");
    crlf.append("x\n").unwrap();
    assert_eq!(std::fs::read(dir.path().join("crlf.jsonl")).unwrap(), b"x\r\n");
}
