//! `ax_db::resource_state` and `ax_telegram::local_upload` answer as Python's `resource_registry.py` and `local_upload_bridge.py` do:
//! every case of `local_upload_cases.json`, recorded by `tools/parity/gen_local_upload_vectors.py`. Each case builds Python's whole
//! schema (its triggers too), writes the rows as Python's opening left them, runs the steps and compares each answer and the rows after it.

mod winpath;
use ax_db::resource_state::{self, States};
use ax_db::rusqlite::{params_from_iter, types::Value as Sql, types::ValueRef, Connection};
use ax_telegram::local_upload;
use serde_json::{json, Value};
use winpath::*;

fn cases() -> Value {
    serde_json::from_str(include_str!("local_upload_cases.json")).unwrap()
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap()
}

fn sql_value(v: &Value, folder: &str) -> Sql {
    match v {
        Value::Null => Sql::Null,
        Value::Bool(b) => Sql::Integer(i64::from(*b)),
        Value::Number(n) => n.as_i64().map_or_else(|| Sql::Real(n.as_f64().unwrap()), Sql::Integer),
        Value::String(t) => Sql::Text(native(t, "<folder>", folder)),
        other => panic!("not a cell: {other}"),
    }
}

fn cell(v: ValueRef, folder: &str) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(t) => json!(posix(&String::from_utf8_lossy(t), &[(folder, "<folder>")])),
        ValueRef::Blob(_) => json!("<blob>"),
    }
}

fn states(v: &Value) -> States<'_> {
    let get = |k: &str| v.get(k).and_then(Value::as_str);
    States {
        catalogue: get("catalogue"),
        metadata: get("metadata"),
        fingerprint: get("fingerprint"),
        snapshot: get("snapshot"),
        entity: get("entity"),
        provider: get("provider"),
        reason: get("reason"),
        external_access: get("external_access"),
        bump_revision: v.get("bump_revision").and_then(Value::as_bool).unwrap_or(false),
    }
}

#[test]
fn the_least_frame_width_is_pythons() {
    for pair in cases()["widths"].as_array().unwrap() {
        assert_eq!(local_upload::required_width(pair[0].as_i64().unwrap()), pair[1].as_i64().unwrap(), "{}", pair[0]);
    }
}

#[test]
fn identities_and_readiness_states_are_pythons() {
    let c = cases();
    let now = s(&c["now"]);
    for case in c["cases"].as_array().unwrap() {
        let name = s(&case["name"]);
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("folder");
        std::fs::create_dir_all(folder.join("sub")).unwrap();
        let real = ax_telegram::local_videos::realpath(&folder).to_string_lossy().into_owned();
        let conn = Connection::open_in_memory().unwrap();
        for sql in c["schema"].as_array().unwrap() {
            conn.execute_batch(s(sql)).unwrap_or_else(|e| panic!("{e}: {sql}"));
        }
        for table in case["start"].as_array().unwrap() {
            let cols: Vec<&str> = table[1].as_array().unwrap().iter().map(s).collect();
            let marks = vec!["?"; cols.len()].join(",");
            let insert = format!("INSERT INTO {}({}) VALUES({marks})", s(&table[0]), cols.join(","));
            for row in table[2].as_array().unwrap() {
                conn.execute(&insert, params_from_iter(row.as_array().unwrap().iter().map(|v| sql_value(v, &real)))).unwrap();
            }
        }
        for (i, (step, want)) in case["steps"].as_array().unwrap().iter().zip(case["results"].as_array().unwrap()).enumerate() {
            let answer = match s(&step["op"]) {
                "sql" => {
                    conn.execute_batch(s(&step["sql"])).unwrap();
                    Value::Null
                }
                "carry" => {
                    let path = native(s(&step["path"]), "<folder>", &real);
                    json!(local_upload::carry_identity(&conn, now, std::path::Path::new(&path), step["dest"].as_i64().unwrap()).unwrap())
                }
                "sync" => {
                    resource_state::sync_media_state(&conn, now, step["media"].as_i64().unwrap(), &states(&step["states"])).unwrap();
                    Value::Null
                }
                _ => {
                    resource_state::sync_message_state(&conn, now, s(&step["channel"]), step["message"].as_i64().unwrap(), &states(&step["states"])).unwrap();
                    Value::Null
                }
            };
            assert_eq!(answer, want["answer"], "{name}, step {}", i + 1);
            for (table, wanted) in want["tables"].as_object().unwrap() {
                let cols: Vec<&str> = wanted["columns"].as_array().unwrap().iter().map(s).collect();
                let mut stmt = conn.prepare(&format!("SELECT {} FROM {table} ORDER BY 1,2", cols.join(","))).unwrap();
                let rows: Vec<Value> = stmt
                    .query_map([], |r| Ok(Value::Array((0..cols.len()).map(|k| cell(r.get_ref(k).unwrap(), &real)).collect())))
                    .unwrap()
                    .map(Result::unwrap)
                    .collect();
                assert_eq!(Value::Array(rows), wanted["rows"], "{name}, step {}: {table}", i + 1);
            }
        }
    }
}
