//! `ax_db::split_groups` stores, verifies and reads split uploads as Python's `core/split_files.py` does: every case of
//! `split_groups_cases.json`, recorded from Python by `tools/parity/gen_split_groups_vectors.py`, runs here on the same tables (made
//! from the recorded schema) and gives the same answers, errors and rows after every step.

use ax_db::rusqlite::types::ValueRef;
use ax_db::rusqlite::Connection;
use ax_db::split_groups::{finalize_split_group, load_split_group, store_split_group, GroupFacts, NewGroup, NewPart};
use serde_json::{json, Map, Value};

fn cell(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
        ValueRef::Blob(_) => json!("<blob>"),
    }
}

fn dump(c: &Connection) -> Value {
    let mut out = Map::new();
    for table in ["split_file_groups", "split_file_parts"] {
        let mut stmt = c.prepare(&format!("SELECT * FROM {table} ORDER BY rowid")).unwrap();
        let names: Vec<String> = stmt.column_names().map(str::to_string).collect();
        let mut q = stmt.query([]).unwrap();
        let mut rows = Vec::new();
        while let Some(r) = q.next().unwrap() {
            let mut m = Map::new();
            for (i, n) in names.iter().enumerate() {
                m.insert(n.clone(), cell(r.get_ref(i).unwrap()));
            }
            rows.push(Value::Object(m));
        }
        out.insert(table.into(), Value::Array(rows));
    }
    Value::Object(out)
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

fn group(o: &Value) -> NewGroup {
    let f = &o["facts"];
    NewGroup {
        group_id: s(o, "group"),
        destination_channel: s(o, "channel"),
        logical_filename: s(o, "logical"),
        primary_message_id: o["primary"].as_i64(),
        thumbnail_message_id: o["thumb"].as_i64(),
        total_size: o["total"].as_i64().unwrap(),
        parts: o["parts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| NewPart {
                part_index: p["part_index"].as_i64().unwrap(),
                message_id: p["message_id"].as_i64().unwrap(),
                size_bytes: p["size_bytes"].as_i64().unwrap(),
                logical_filename: s(p, "logical_filename"),
                telegram_filename: s(p, "telegram_filename"),
            })
            .collect(),
        facts: GroupFacts {
            mime_type: s(f, "mime_type"),
            duration: f["duration"].as_f64().unwrap_or(0.0),
            width: f["width"].as_i64().unwrap_or(0),
            height: f["height"].as_i64().unwrap_or(0),
            fps: f["fps"].as_f64().unwrap_or(0.0),
            bitrate: f["bitrate"].as_i64().unwrap_or(0),
            codec: if s(f, "video_codec").is_empty() { s(f, "codec") } else { s(f, "video_codec") },
            audio_codec: s(f, "audio_codec"),
            caption: s(f, "caption"),
        },
        identity_key: s(o, "identity"),
        status: s(o, "status"),
    }
}

#[test]
fn every_recorded_step_gives_the_same_answer_and_rows() {
    let all: Value = serde_json::from_str(include_str!("split_groups_cases.json")).unwrap();
    for case in all["cases"].as_array().unwrap() {
        let dir = tempfile::tempdir().unwrap();
        let c = Connection::open(dir.path().join("a.db")).unwrap();
        for sql in all["schema"].as_array().unwrap() {
            c.execute_batch(sql.as_str().unwrap()).unwrap();
        }
        for sql in case["seed"].as_array().into_iter().flatten() {
            c.execute_batch(sql.as_str().unwrap()).unwrap();
        }
        for (step, (o, want)) in case["ops"].as_array().unwrap().iter().zip(case["results"].as_array().unwrap()).enumerate() {
            let now = want["now"].as_str().unwrap();
            let got = match o["op"].as_str().unwrap() {
                "store" => store_split_group(&c, &group(o), now).map(|()| Value::Null),
                "finalize" => finalize_split_group(&c, &s(o, "group"), &s(o, "status"), now).map(|()| Value::Null),
                _ => load_split_group(&c, &s(o, "channel"), o["message"].as_i64().unwrap()).map(|g| g.map(Value::Object).unwrap_or(Value::Null)),
            };
            let mut got = match got {
                Ok(answer) => json!({"answer": answer}),
                Err(e) => json!({"error": e.py_class(), "text": e.to_string()}),
            };
            got["now"] = json!(now);
            got["state"] = dump(&c);
            assert_eq!(got, *want, "{} step {step} ({})", case["name"], o["op"]);
        }
    }
}
