//! Replays `transfer_dedupe_cases.json` (recorded from Python by `tools/parity/gen_transfer_dedupe_vectors.py`): the transfer's
//! destination duplicate index from saved data, over databases built from Archive X's schema, and its lookups.

use ax_db::rusqlite::Connection;
use ax_telegram::transfer_dedupe::{destination_duplicate_ids, duplicate_index_from_record, saved_destination_index, saved_oshashes, DupIndex, DupKey};
use serde_json::{json, Map, Value};

const CASES: &str = include_str!("transfer_dedupe_cases.json");

fn kind(k: &str) -> &'static str {
    match k {
        "oshash" => "oshash",
        "document_id" => "document_id",
        "signature" => "signature",
        other => panic!("unknown key kind {other}"),
    }
}

fn keys_json(keys: &[DupKey]) -> Value {
    json!(keys.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>())
}

fn index_json(index: &DupIndex) -> Value {
    json!(index.entries().into_iter().map(|(k, ids)| json!([k, ids])).collect::<Vec<_>>())
}

#[test]
fn saved_indexes_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let channel = all["channel"].as_str().unwrap();
    for s in all["scenarios"].as_array().unwrap() {
        let label = s["label"].as_str().unwrap();
        let conn = Connection::open_in_memory().unwrap();
        let db = match &s["rows"] {
            Value::String(none) if none == "none" => None,
            Value::Null => Some(&conn),
            Value::Array(rows) => {
                for sql in all["schema"].as_array().unwrap().iter().chain(rows) {
                    conn.execute_batch(sql.as_str().unwrap()).unwrap();
                }
                Some(&conn)
            }
            other => panic!("rows {other}"),
        };
        let (hashes, log) = saved_oshashes(db, channel);
        let got: Map<String, Value> = hashes.into_iter().map(|(k, v)| (k.to_string(), json!(v))).collect();
        assert_eq!(Value::Object(got), s["oshashes"], "{label}: hashes");
        assert_eq!(json!(log.into_iter().map(|l| json!([l, "WARN"])).collect::<Vec<_>>()), s["oshash_logs"], "{label}: hash log");
        let (found, log) = saved_destination_index(db, channel);
        let got = found.map(|(index, count)| json!({"entries": index_json(&index), "count": count})).unwrap_or(Value::Null);
        assert_eq!(got, s["index"], "{label}: index");
        assert_eq!(json!(log.into_iter().map(|l| json!([l, "WARN"])).collect::<Vec<_>>()), s["index_logs"], "{label}: index log");
    }
}

#[test]
fn records_and_lookups_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for c in all["records"].as_array().unwrap() {
        let got = match duplicate_index_from_record(c[0].as_object().unwrap()) {
            Ok(keys) => json!({"ok": keys_json(&keys)}),
            Err((class, text)) => json!({"error": [class, text]}),
        };
        assert_eq!(got, c[1], "{}", c[0]);
    }
    let mut index = DupIndex::default();
    for entry in all["lookup_index"].as_array().unwrap() {
        // Ids that are not numbers can only come from Python; the lookup skips them, so the index holds the numbers alone.
        for id in entry[1].as_array().unwrap() {
            if let Some(n) = id.as_i64().or_else(|| id.as_str().and_then(|s| s.parse().ok())) {
                index.add(&(kind(entry[0][0].as_str().unwrap()), entry[0][1].clone()), n);
            }
        }
    }
    for c in all["lookups"].as_array().unwrap() {
        let keys: Vec<DupKey> = c["keys"].as_array().unwrap().iter().map(|k| (kind(k[0].as_str().unwrap()), k[1].clone())).collect();
        assert_eq!(json!(destination_duplicate_ids(&index, &keys)), c["ids"], "{c}");
    }
}
