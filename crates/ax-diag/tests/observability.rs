//! Replays `observability_cases.json`, recorded from `core/observability.py` by `tools/parity/gen_observability_vectors.py`.

use ax_core::pyjson::dumps;
use ax_diag::observability::{error_fingerprint, normalize_http_path, parse_traceparent, Ledger, LedgerConfig};
use serde_json::{json, Map, Value};

fn cases() -> Value {
    serde_json::from_str(include_str!("observability_cases.json")).expect("cases")
}

fn object(text: &str) -> Map<String, Value> {
    serde_json::from_str(text).expect("object")
}

#[test]
fn the_ledger_answers_like_python() {
    let all = cases();
    let context = object(all["context"].as_str().unwrap());
    let caller = object(all["caller"].as_str().unwrap());
    let started = all["started"].as_f64().unwrap();
    for case in all["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let config = LedgerConfig {
            max_recent: case["max_recent"].as_u64().unwrap() as usize,
            max_errors: case["max_errors"].as_u64().unwrap() as usize,
            dedup_window: all["dedup_window"].as_f64().unwrap(),
            incident_window: all["incident_window"].as_f64().unwrap(),
        };
        let mut ledger = Ledger::new(config, started, "2026-01-01T00:00:00+00:00");
        let ops: Vec<Value> = serde_json::from_str(case["ops"].as_str().unwrap()).unwrap();
        let answers = case["answers"].as_array().unwrap();
        assert_eq!(ops.len(), answers.len(), "{name}");
        let mut now = started;
        for (i, (op, want)) in ops.iter().zip(answers).enumerate() {
            if let Some(at) = op.get("at").and_then(Value::as_f64) {
                now = at;
            }
            let got = match op["op"].as_str().unwrap() {
                "ingest" => match ledger.ingest(op["item"].as_object().unwrap(), &context, &caller, now) {
                    Ok(event) => Value::Object(event),
                    Err(e) => json!({"raises": e.type_name()}),
                },
                "http" => {
                    let ms = op["ms"].as_f64().unwrap();
                    ledger.record_http_request(op["method"].as_str().unwrap(), op["path"].as_str().unwrap(), op["status"].as_i64().unwrap(), ms);
                    Value::Null
                }
                "snapshot" => match ledger.snapshot(op["recent_limit"].as_i64().unwrap(), op["errors_limit"].as_i64().unwrap(), now) {
                    Ok(v) => v,
                    Err(e) => json!({"raises": e.type_name()}),
                },
                "recent" => Value::Array(ledger.recent(op["limit"].as_i64().unwrap())),
                "health" => ledger.diagnostic_health(),
                "http_snapshot" => ledger.http_metrics_snapshot(now),
                "reset_http" => ledger.reset_http_metrics(op["started_at"].as_str().unwrap(), now),
                other => panic!("unknown op {other}"),
            };
            assert_eq!(dumps(&got, true), want.as_str().unwrap(), "{name}: op {i} {op}");
        }
    }
}

#[test]
fn traceparents_fingerprints_and_paths_match_python() {
    let all = cases();
    for pair in all["traceparents"].as_array().unwrap() {
        let got = parse_traceparent(pair[0].as_str()).map(|(t, s)| json!([t, s])).unwrap_or(Value::Null);
        assert_eq!(got, pair[1], "{}", pair[0]);
    }
    for pair in all["fingerprints"].as_array().unwrap() {
        let f = &pair[0];
        let got = error_fingerprint(f["event"].as_str().unwrap(), f["error_type"].as_str().unwrap(), f["message"].as_str().unwrap(), f["traceback_text"].as_str().unwrap());
        assert_eq!(got, pair[1].as_str().unwrap(), "{f}");
    }
    for pair in all["paths"].as_array().unwrap() {
        assert_eq!(normalize_http_path(pair[0].as_str().unwrap()), pair[1].as_str().unwrap(), "{}", pair[0]);
    }
}
