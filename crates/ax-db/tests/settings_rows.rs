//! Replays what Python's runtime writes of `settings` did (`settings_rows_cases.json`, from `tools/parity/gen_settings_rows_vectors.py`):
//! each recorded change, applied through `ax_db::settings_rows::Change::apply_to` (the path `ax-server tool settings` takes), leaves the
//! same rows of `settings` and the same count of settings changes in `data_versions` as Python's write did.

mod common;

use ax_db::rusqlite::Connection;
use ax_db::settings_rows::Change;
use serde_json::{json, Map, Value};

fn state(c: &Connection) -> Value {
    json!({
        "settings": common::rows(c, "(SELECT key, value FROM settings) ORDER BY key"),
        "data_versions": common::rows(c, "(SELECT scope, version FROM data_versions WHERE scope='settings')"),
    })
}

#[test]
fn every_recorded_change_leaves_the_same_rows() {
    let cases: Map<String, Value> = serde_json::from_str(include_str!("settings_rows_cases.json")).unwrap();
    assert!(cases.len() >= 5);
    let mut changes = 0;
    for (name, case) in &cases {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.db");
        let c = Connection::open(&path).unwrap();
        ax_db::schema::create_fresh(&c).unwrap();
        c.execute_batch("DELETE FROM settings; UPDATE data_versions SET version=0;").unwrap();
        for (key, text) in case["rows"].as_object().unwrap() {
            c.execute("INSERT INTO settings(key,value) VALUES(?,?)", [key, text.as_str().unwrap()]).unwrap();
        }
        c.execute("UPDATE data_versions SET version=0", []).unwrap();
        assert_eq!(state(&c), case["state"], "{name}: the starting rows");
        for (i, step) in case["steps"].as_array().unwrap().iter().enumerate() {
            for change in step["changes"].as_array().unwrap() {
                let change: Change = serde_json::from_value(change.clone()).unwrap();
                change.apply_to(&path).unwrap();
                changes += 1;
            }
            assert_eq!(state(&c), step["state"], "{name} step {i} {}", step["call"]);
        }
    }
    assert!(changes >= 20);
}
