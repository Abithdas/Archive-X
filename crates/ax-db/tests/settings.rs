//! Replays what Python's `Database.setting` / `set_setting` did (`settings_cases.json`, from `tools/parity/gen_settings_vectors.py`): the same
//! answers, the same error texts, the same `settings` rows and the same contents of the secrets and provider-keys files after every step.

use ax_config::secrets::{SecretsStore, PURPOSE};
use ax_core::vault::{Vault, MAGIC};
use ax_db::rusqlite::Connection;
use ax_db::settings::{get, get_read_only, set, Stores, PROVIDER_KEYS_PURPOSE};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;

/// The decrypted object in a sealed file without rewriting it, as the recorder reads it.
fn peek(vault: &Vault, path: &Path, purpose: &str) -> Value {
    let Ok(raw) = fs::read(path) else { return Value::Null };
    let sealed = raw.starts_with(MAGIC);
    let clear = if sealed { vault.unseal(&raw, purpose).unwrap() } else { raw };
    match serde_json::from_slice::<Value>(&clear) {
        Ok(v) => json!({"sealed": sealed, "value": v}),
        Err(_) => json!({"sealed": sealed, "text": String::from_utf8_lossy(&clear)}),
    }
}

fn state(c: &Connection, stores: &Stores, baseline: &[String], setup_rows: &Map<String, Value>) -> Value {
    let mut q = c.prepare("SELECT key, value FROM settings ORDER BY key").unwrap();
    let rows: Map<String, Value> = q
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .filter(|(k, _)| !baseline.contains(k) || setup_rows.contains_key(k))
        .map(|(k, v)| (k, Value::String(v)))
        .collect();
    json!({
        "rows": rows,
        "secrets": peek(&stores.secrets.vault, &stores.secrets.path, PURPOSE),
        "provider_keys": peek(&stores.secrets.vault, &stores.provider_keys, PROVIDER_KEYS_PURPOSE),
    })
}

#[test]
fn every_recorded_get_and_set_gives_the_same_answer_rows_and_files() {
    let cases: Map<String, Value> = serde_json::from_str(include_str!("settings_cases.json")).unwrap();
    assert!(cases.len() >= 10);
    for (name, case) in &cases {
        let dir = tempfile::tempdir().unwrap();
        let auth = dir.path().join("auth");
        fs::create_dir_all(&auth).unwrap();
        let vault = Vault { secret: Some("settings-replay-key-0123456789abcdefghij".into()), key_dir: dir.path().to_path_buf(), encrypted_user_files: vec![] };
        let stores = Stores { secrets: SecretsStore::new(vault.clone(), auth.join("credentials.json")), provider_keys: auth.join("provider_keys.json") };
        let c = Connection::open(dir.path().join("a.db")).unwrap();
        ax_db::schema::create_fresh(&c).unwrap();
        // The rows Python's own start-up wrote are not part of the recording; the fresh schema's are the same set.
        let baseline: Vec<String> = case["baseline"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
        let setup = &case["setup"];
        let setup_rows = setup.get("rows").and_then(Value::as_object).cloned().unwrap_or_default();
        for (k, v) in &setup_rows {
            c.execute("INSERT INTO settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [k, v.as_str().unwrap()])
                .unwrap();
        }
        if let Some(s) = setup.get("secrets").and_then(Value::as_object) {
            vault.write_json(&stores.secrets.path, s, PURPOSE).unwrap();
        }
        if let Some(t) = setup.get("secrets_plain").and_then(Value::as_str) {
            fs::write(&stores.secrets.path, t).unwrap();
        }
        if let Some(p) = setup.get("provider_keys").and_then(Value::as_object) {
            vault.write_json(&stores.provider_keys, p, PROVIDER_KEYS_PURPOSE).unwrap();
        }
        if let Some(t) = setup.get("provider_keys_plain").and_then(Value::as_str) {
            fs::write(&stores.provider_keys, t).unwrap();
        }
        for (i, step) in case["steps"].as_array().unwrap().iter().enumerate() {
            let op = &step["op"];
            let key = op["key"].as_str().unwrap();
            if op["op"] == "get" {
                // The read-only reader answers exactly when Python's read changed nothing, and then with Python's answer.
                let before = state(&c, &stores, &baseline, &setup_rows);
                let ro = get_read_only(&c, &stores, key, op.get("default").cloned().unwrap_or(Value::Null));
                assert_eq!(state(&c, &stores, &baseline, &setup_rows), before, "{name} step {i} {op}: the read-only reader wrote something");
                let python_wrote = before != step["state"];
                match ro {
                    Ok(Some(v)) => {
                        assert!(!python_wrote, "{name} step {i} {op}: answered although Python's read changed something");
                        assert_eq!(v, step["result"], "{name} step {i} {op}: read-only answer");
                    }
                    Ok(None) => {
                        // Python's provider-keys move runs on every read of a provider key that has no row, even when it finds nothing to move
                        // (it rewrites the emptied file): that read writes, though nothing visible changes.
                        let migration_runs = !ax_config::secrets::is_secret_key(key)
                            && ax_db::settings::PERSISTENT_METADATA_KEYS.contains(&key)
                            && !before["rows"].as_object().unwrap().contains_key(key);
                        assert!(python_wrote || migration_runs, "{name} step {i} {op}: handed to Python although its read changed nothing");
                    }
                    Err(e) => assert_eq!(Value::String(e.to_string()), step["error"], "{name} step {i} {op}: read-only error"),
                }
            }
            let outcome = match op["op"].as_str().unwrap() {
                "get" => get(&c, &stores, key, op.get("default").cloned().unwrap_or(Value::Null)),
                _ => set(&c, &stores, key, &op["value"]).map(|()| Value::Null),
            };
            let (result, error) = match outcome {
                Ok(v) => (v, Value::Null),
                Err(e) => (Value::Null, Value::String(e.to_string())),
            };
            assert_eq!(error, step["error"], "{name} step {i} {op}: error");
            assert_eq!(result, step["result"], "{name} step {i} {op}: answer");
            assert_eq!(state(&c, &stores, &baseline, &setup_rows), step["state"], "{name} step {i} {op}: rows and files");
        }
    }
}

#[test]
fn the_fresh_schema_starts_with_the_rows_python_writes() {
    let cases: Map<String, Value> = serde_json::from_str(include_str!("settings_cases.json")).unwrap();
    let c = Connection::open_in_memory().unwrap();
    ax_db::schema::create_fresh(&c).unwrap();
    let mut q = c.prepare("SELECT key FROM settings ORDER BY key").unwrap();
    let keys: Vec<Value> = q.query_map([], |r| r.get::<_, String>(0)).unwrap().map(|k| Value::String(k.unwrap())).collect();
    for case in cases.values() {
        assert_eq!(&Value::Array(keys.clone()), &case["baseline"]);
    }
}
