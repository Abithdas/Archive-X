//! The rows of the job tables as the recorders write them, and loading them back.
#![allow(dead_code)]

use ax_db::rusqlite::{params_from_iter, types::ValueRef, Connection};
use serde_json::{json, Map, Value};

pub const TABLES: [&str; 6] = ["jobs", "job_executions", "resource_leases", "execution_lane_slots", "job_checkpoints", "job_journal"];

pub fn rows(c: &Connection, sql: &str) -> Vec<Value> {
    let mut st = c.prepare(sql).unwrap();
    let cols: Vec<String> = st.column_names().map(|s| s.to_string()).collect();
    st.query_map([], |r| {
        let mut m = Map::new();
        for (i, name) in cols.iter().enumerate() {
            if name == "event_id" {
                continue; // random
            }
            m.insert(
                name.clone(),
                match r.get_ref(i)? {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(v) => json!(v),
                    ValueRef::Real(v) => json!(v),
                    ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
                    ValueRef::Blob(_) => Value::Null,
                },
            );
        }
        Ok(Value::Object(m))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

pub fn state(c: &Connection) -> Value {
    let mut s = Map::new();
    for t in TABLES {
        s.insert(t.into(), json!(rows(c, &format!("SELECT * FROM {t} ORDER BY rowid"))));
    }
    s.insert("settings".into(), json!(rows(c, "SELECT key,value FROM settings WHERE key LIKE 'recovery.%' OR key LIKE 'maintenance.%' ORDER BY key")));
    Value::Object(s)
}

fn bind(v: &Value) -> ax_db::rusqlite::types::Value {
    use ax_db::rusqlite::types::Value as S;
    match v {
        Value::Null => S::Null,
        Value::Bool(b) => S::Integer(i64::from(*b)),
        Value::Number(n) => n.as_i64().map(S::Integer).unwrap_or_else(|| S::Real(n.as_f64().unwrap())),
        Value::String(s) => S::Text(s.clone()),
        other => S::Text(other.to_string()),
    }
}

pub fn load(c: &Connection, start: &Value) {
    c.execute("DELETE FROM settings WHERE key LIKE 'recovery.%' OR key LIKE 'maintenance.%'", []).unwrap();
    for (table, list) in start.as_object().unwrap() {
        for row in list.as_array().unwrap() {
            let row = row.as_object().unwrap();
            let cols: Vec<&String> = row.keys().collect();
            let marks = vec!["?"; cols.len()].join(",");
            let names = cols.iter().map(|c| format!("\"{c}\"")).collect::<Vec<_>>().join(",");
            c.execute(&format!("INSERT INTO {table} ({names}) VALUES ({marks})"), params_from_iter(row.values().map(bind))).unwrap();
        }
    }
}
