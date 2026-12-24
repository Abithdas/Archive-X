//! `ax_db::telegram_registry` keeps the registry as Python's `core/telegram_registry.py` does: every case of
//! `telegram_registry_cases.json`, recorded from Python by `tools/parity/gen_telegram_registry_vectors.py`, is run here on the same
//! tables (made from the recorded schema) and gives the same answers, errors and rows after every step.

use ax_config::secrets::SecretsStore;
use ax_core::vault::Vault;
use ax_db::rusqlite::Connection;
use ax_db::settings::Stores;
use ax_db::telegram_registry::{self as reg, RegistryError};
use serde_json::{json, Map, Value};

pub const TABLES: [&str; 4] = ["telegram_document_registry", "telegram_document_locations", "telegram_channel_registry_state", "telegram_move_cleanup"];

fn cases() -> Value {
    serde_json::from_str(include_str!("telegram_registry_cases.json")).unwrap()
}

fn open(dir: &std::path::Path, schema: &Value) -> (Connection, Stores) {
    let c = Connection::open(dir.join("a.db")).unwrap();
    for sql in schema.as_array().unwrap() {
        c.execute_batch(sql.as_str().unwrap()).unwrap();
    }
    let vault = Vault { secret: Some("registry-replay-key-0123456789abcdefghij".into()), key_dir: dir.to_path_buf(), encrypted_user_files: vec![] };
    let stores = Stores { secrets: SecretsStore::new(vault, dir.join("credentials.json")), provider_keys: dir.join("provider_keys.json") };
    (c, stores)
}

fn cell(v: ax_db::rusqlite::types::ValueRef<'_>) -> Value {
    use ax_db::rusqlite::types::ValueRef;
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
        ValueRef::Blob(_) => json!("<blob>"),
    }
}

/// The rows the recorder keeps, the same way (a retry's next time as the minutes on, its error as whether there is one).
fn dump(c: &Connection) -> Value {
    let mut out = Map::new();
    for table in TABLES {
        let mut stmt = c.prepare(&format!("SELECT * FROM {table} ORDER BY rowid")).unwrap();
        let names: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
        let mut rows = Vec::new();
        let mut q = stmt.query([]).unwrap();
        while let Some(r) = q.next().unwrap() {
            let mut item = Map::new();
            for (i, name) in names.iter().enumerate() {
                item.insert(name.clone(), cell(r.get_ref(i).unwrap()));
            }
            if table == "telegram_move_cleanup" {
                if let Some(next) = item["next_attempt_at"].as_str().map(str::to_string) {
                    if !["2000-01-01 00:00:00", "2999-01-01 00:00:00"].contains(&next.as_str()) {
                        let minutes: i64 = c.query_row("SELECT CAST(ROUND((julianday(?)-julianday('now'))*1440) AS INTEGER)", [&next], |r| r.get(0)).unwrap();
                        item.insert("next_attempt_at".into(), json!(format!("<in {minutes} minutes>")));
                    }
                }
                let pending = item["status"] == "PENDING";
                if item["last_error"].as_str().is_some_and(|e| !e.is_empty()) && pending {
                    item.insert("last_error".into(), json!("<error>"));
                }
            }
            rows.push(Value::Object(item));
        }
        out.insert(table.into(), Value::Array(rows));
    }
    let mut stmt = c.prepare("SELECT key,value FROM settings WHERE key LIKE 'inventory_highwater_v1_%' ORDER BY key").unwrap();
    let settings: Vec<Value> = stmt.query_map([], |r| Ok(json!({"key": r.get::<_, String>(0)?, "value": r.get::<_, String>(1)?}))).unwrap().map(Result::unwrap).collect();
    out.insert("settings".into(), Value::Array(settings));
    Value::Object(out)
}

fn object(v: &Value) -> Option<&Map<String, Value>> {
    v.as_object()
}

fn int(v: &Value) -> Option<i64> {
    v.as_i64()
}

fn run(c: &Connection, stores: &Stores, now: &str, o: &Value) -> Result<Value, RegistryError> {
    let s = |k: &str| o[k].as_str().unwrap().to_string();
    let i = |k: &str| o[k].as_i64().unwrap();
    Ok(match o["op"].as_str().unwrap() {
        "register" => {
            reg::register_known_message(c, now, &s("channel"), i("message"), o["record"].as_object().unwrap(), int(&o["media_id"]), int(&o["thumbnail_message_id"]))?.to_json()
        }
        "prepared" => json!(reg::mark_prepared(
            c,
            now,
            &s("channel"),
            i("message"),
            object(&o["prepared"]),
            o["oshash"].as_str().unwrap_or(""),
            o["phash"].as_str().unwrap_or("")
        )?),
        "document" => reg::document_for_location(c, &s("channel"), i("message"))?.map(Value::Object).unwrap_or(Value::Null),
        "scan" => {
            reg::record_channel_scan(c, now, &s("channel"), i("high_water"), &s("status"), object(&o["detail"]))?;
            Value::Null
        }
        "diagnostics" => Value::Array(reg::recent_channel_scan_diagnostics(c, i("limit"))?.iter().map(|d| d.to_json()).collect()),
        "resolve" => json!(reg::resolve_linked_thumbnail_message_id(c, &s("channel"), i("video"), int(&o["media_thumb"]), object(&o["location"]))),
        "unshared" => json!(reg::thumbnail_message_is_unshared(c, &s("channel"), i("video"), i("thumb"))),
        "rekey" => {
            let thumbnail = int(&o["thumbnail"]);
            reg::rekey_location(c, now, (&s("old_channel"), i("old_message")), (&s("new_channel"), i("new_message")), thumbnail, object(&o["destination"]))?;
            Value::Null
        }
        "high_water" => json!(reg::advance_channel_high_water(c, stores, now, &s("channel"), i("message"), &s("status"))?),
        other => panic!("{other}"),
    })
}

#[test]
fn every_recorded_registry_step_gives_the_same_answer_and_rows() {
    let all = cases();
    let list = all["cases"].as_array().unwrap();
    assert!(list.len() >= 8);
    for case in list {
        let name = case["name"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (c, stores) = open(dir.path(), &all["schema"]);
        for sql in case["seed"].as_array().unwrap() {
            c.execute_batch(sql.as_str().unwrap()).unwrap();
        }
        if let Some(seeded) = case.get("seed_settings").and_then(Value::as_object) {
            for (k, v) in seeded {
                c.execute("INSERT INTO settings(key,value) VALUES(?,?)", [k, &v.to_string()]).unwrap();
            }
        }
        for (step, (o, want)) in case["ops"].as_array().unwrap().iter().zip(case["results"].as_array().unwrap()).enumerate() {
            let now = want["now"].as_str().unwrap();
            let got = match run(&c, &stores, now, o) {
                Ok(answer) => json!({"answer": answer}),
                Err(RegistryError::Invalid(text)) => json!({"error": text}),
                Err(e) => panic!("{name} step {step}: {e}"),
            };
            let key = if want.get("error").is_some() { "error" } else { "answer" };
            assert_eq!(got.get(key), want.get(key), "{name} step {step} ({}): the answer", o["op"]);
            assert_eq!(dump(&c), want["state"], "{name} step {step} ({}): the rows", o["op"]);
        }
    }
}

/// Without the cache table, a thumbnail is resolved from the media row and the location only; without the media table, no
/// thumbnail is said to be unshared (it cannot be told).
#[test]
fn missing_tables_resolve_to_nothing_and_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let c = Connection::open(dir.path().join("b.db")).unwrap();
    assert_eq!(reg::resolve_linked_thumbnail_message_id(&c, "-100", 5, None, None), 0);
    assert_eq!(reg::resolve_linked_thumbnail_message_id(&c, "-100", 5, Some(6), None), 6);
    assert!(!reg::thumbnail_message_is_unshared(&c, "-100", 5, 6));
    c.execute_batch("CREATE TABLE media(id INTEGER PRIMARY KEY, source_channel TEXT, source_message_id INTEGER, thumbnail_message_id INTEGER, status TEXT)")
        .unwrap();
    assert!(reg::thumbnail_message_is_unshared(&c, "-100", 5, 6));
    c.execute_batch("CREATE TABLE thumbnail_cache(x)").unwrap();
    assert!(!reg::thumbnail_message_is_unshared(&c, "-100", 5, 6), "a cache table it cannot read fails closed");
    assert_eq!(reg::resolve_linked_thumbnail_message_id(&c, "-100", 5, None, None), 0, "nor does it stop the resolve");
}
