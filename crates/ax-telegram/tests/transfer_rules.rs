//! Replays `transfer_rules_cases.json` (recorded from Python by `tools/parity/gen_transfer_rules_vectors.py`): the vertical mover's
//! and transfer job's state loaders and small rules.

use ax_telegram::thumbnail_capture::PyError;
use ax_telegram::transfer_rules::*;
use serde_json::{json, Value};

const CASES: &str = include_str!("transfer_rules_cases.json");

fn all() -> Value {
    serde_json::from_str(CASES).unwrap()
}

fn outcome<T: Into<Value>>(r: Result<T, PyError>) -> Value {
    match r {
        Ok(v) => json!({"ok": v.into()}),
        Err((c, t)) => json!({"error": [c, t]}),
    }
}

fn saved(v: &Value) -> Option<Value> {
    (v != "<missing>").then(|| v.clone())
}

#[test]
fn state_loaders_match_python() {
    for row in all()["states"].as_array().unwrap() {
        let s = &row["saved"];
        assert_eq!(outcome(vertical_mobile_load_state(saved(s))), row["vertical"], "vertical {s}");
        assert_eq!(json!({"ok": channel_cleanup_state_load(saved(s))}), row["cleanup"], "cleanup {s}");
        for t in row["transfer"].as_array().unwrap() {
            assert_eq!(json!({"ok": transfer_job_state_load(saved(s), &t[0], t[1].as_bool().unwrap())}), t[2], "transfer {s} {t}");
        }
    }
}

#[test]
fn small_rules_match_python() {
    let all = all();
    for c in all["mode_keys"].as_array().unwrap() {
        assert_eq!(outcome(media_mode_key("-1001", "-1002", &c[0], "FILE", "VIDEO")), c[1], "{c}");
    }
    for c in all["keeps_source"].as_array().unwrap() {
        assert_eq!(keeps_source(&c[0]), c[1], "{c}");
    }
    for c in all["document_ids"].as_array().unwrap() {
        assert_eq!(transfer_document_id(Some(&c[0]), Some(&c[1])), c[2], "{c}");
    }
    for c in all["duplicate_keys"].as_array().unwrap() {
        let got: Vec<Value> = transfer_duplicate_keys(json!("SIG"), c[0].as_str().unwrap(), &c[1]).into_iter().map(|(k, v)| json!([k, v])).collect();
        assert_eq!(json!(got), c[2], "{c}");
    }
    for c in all["preparation"].as_array().unwrap() {
        assert_eq!(outcome(preparation_only_incomplete(&c[0])), c[1], "{c}");
        assert_eq!(preparation_gap_note(&c[0]), c[2], "{c}");
    }
    for c in all["confirm"].as_array().unwrap() {
        let b = |i: usize| c[i].as_bool().unwrap();
        assert_eq!(transfer_requires_cli_confirmation(b(0), b(1), b(2)), b(3), "{c}");
    }
    for c in all["groups"].as_array().unwrap() {
        let posted: Vec<f64> = c[0].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
        assert_eq!(group_should_finish(&posted, c[1].as_i64().unwrap(), c[2].as_bool().unwrap(), c[3].as_f64().unwrap()), c[4], "{c}");
    }
    for c in all["batch_sizes"].as_array().unwrap() {
        assert_eq!(delivery_batch_size(&c[0]), c[1], "{c}");
    }
}
