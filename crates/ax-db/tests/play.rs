//! Replays what Python's watch-progress, favourite and marker writes did (`play_cases.json`, from `tools/parity/gen_play_vectors.py`):
//! the same answer and the same rows of `watch_history`, `entity_favorites`, `scene_markers` and `provider_sync_state` after every step,
//! through `ax_db::play::Change::apply_to` (the path `ax-server tool play` takes).

mod common;

use ax_db::play::Change;
use ax_db::rusqlite::{params_from_iter, Connection};
use serde_json::{json, Map, Value};

fn state(c: &Connection) -> Value {
    json!({
        "watch_history": common::rows(c, "watch_history ORDER BY media_id"),
        "entity_favorites": common::rows(c, "entity_favorites ORDER BY entity_type, entity_id"),
        "scene_markers": common::rows(c, "scene_markers ORDER BY id"),
        "provider_sync_state": common::rows(c, "provider_sync_state ORDER BY provider, entity_type"),
        "media": common::rows(c, "(SELECT id, favorite, updated_at FROM media) ORDER BY id"),
    })
}

fn sql_value(v: &Value) -> ax_db::rusqlite::types::Value {
    use ax_db::rusqlite::types::Value as V;
    match v {
        Value::Null => V::Null,
        Value::Number(n) if n.is_i64() => V::Integer(n.as_i64().unwrap()),
        Value::Number(n) => V::Real(n.as_f64().unwrap()),
        Value::String(s) => V::Text(s.clone()),
        other => panic!("not a column value: {other}"),
    }
}

#[test]
fn every_recorded_write_gives_the_same_answer_and_rows() {
    let cases: Map<String, Value> = serde_json::from_str(include_str!("play_cases.json")).unwrap();
    assert!(cases.len() >= 6);
    let mut steps_seen = 0;
    for (name, case) in &cases {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.db");
        let c = Connection::open(&path).unwrap();
        ax_db::schema::create_fresh(&c).unwrap();
        for (table, rows) in case["setup"].as_object().unwrap() {
            for row in rows.as_array().unwrap() {
                let row = row.as_object().unwrap();
                let cols: Vec<&str> = row.keys().map(String::as_str).collect();
                let marks = vec!["?"; cols.len()].join(",");
                c.execute(&format!("INSERT INTO {table}({}) VALUES({marks})", cols.join(",")), params_from_iter(row.values().map(sql_value))).unwrap();
            }
        }
        assert_eq!(state(&c), case["state"], "{name}: the starting rows");
        for (i, step) in case["steps"].as_array().unwrap().iter().enumerate() {
            let change: Change = serde_json::from_value(step["op"].clone()).unwrap();
            let out = change.apply_to(&path).unwrap();
            assert_eq!(out.to_json(), step["result"], "{name} step {i} {}: the answer", step["op"]);
            assert_eq!(state(&c), step["state"], "{name} step {i} {}: the rows", step["op"]);
            steps_seen += 1;
        }
    }
    assert!(steps_seen >= 50);
}
