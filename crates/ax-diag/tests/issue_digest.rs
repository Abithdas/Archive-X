//! Replays `issue_digest_cases.json`, recorded from `core/issue_digest.py` by `tools/parity/gen_issue_digest_vectors.py`.

use ax_core::pyjson::dumps;
use ax_diag::issue_digest::{as_text, build, ts, FailedJob, SIGNATURES};
use serde_json::Value;

fn cases() -> Value {
    serde_json::from_str(include_str!("issue_digest_cases.json")).expect("cases")
}

fn list(text: &Value) -> Vec<Value> {
    serde_json::from_str(text.as_str().unwrap()).expect("list")
}

#[test]
fn the_signature_table_is_pythons() {
    let all = cases();
    let want: Vec<Vec<String>> = serde_json::from_value(all["signatures"].clone()).unwrap();
    let got: Vec<Vec<String>> = SIGNATURES.iter().map(|s| [s.id, s.area, s.severity, s.pattern, s.title, s.cause, s.check].map(String::from).to_vec()).collect();
    assert_eq!(got, want);
}

#[test]
fn every_digest_is_pythons() {
    let all = cases();
    for case in all["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let jobs: Vec<FailedJob> = case["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|j| FailedJob { job_type: j[0].clone(), error: j[1].clone(), updated_at: j[2].clone(), other_mode: j[3].as_bool().unwrap() })
            .collect();
        let got = build(
            &list(&case["events"]),
            &jobs,
            &list(&case["ignored"]),
            case["now"].as_f64().unwrap(),
            case["limit"].as_i64().unwrap(),
            case["sfw"].as_bool().unwrap(),
        )
        .unwrap_or_else(|_| panic!("{name}: unsure"));
        assert_eq!(dumps(&got, true), case["digest"].as_str().unwrap(), "{name}");
        assert_eq!(as_text(&got), case["text"].as_str().unwrap(), "{name}");
    }
}

#[test]
fn times_are_read_like_python_or_left_to_it() {
    let all = cases();
    let mut read = 0;
    for pair in all["times"].as_array().unwrap() {
        let (value, want) = (&pair[0], pair[1].as_f64().unwrap());
        if let Ok(got) = ts(Some(value)) {
            assert_eq!(got.to_bits(), want.to_bits(), "{value}");
            read += 1;
        }
    }
    // the forms the app writes, and the clearly broken ones, are read here; only the rarer ISO forms go to Python
    assert!(read >= 45, "only {read} read");
}
