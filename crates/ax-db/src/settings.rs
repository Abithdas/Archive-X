//! `Database.setting` and `Database.set_setting` (telegram_archive/core/database.py), with everything those two do besides the `settings` row:
//!
//! - a secret key (`config.SECRET_KEYS`) lives in the sealed secrets file, never in the table; a row of one left by an old version is moved
//!   to the file when it is read, and writing one removes the row;
//! - the ThePornDB token is also found under its old name `tpdb_token`;
//! - reading a provider key that has no row first moves the old provider-keys file into the secrets file
//!   (`_load_persistent_metadata_keys`), and writing a non-empty provider key also stores it there;
//! - values are stored as the text Python's `json.dumps` writes (ASCII only, `", "` and `": "`), and a stored text that is not JSON is
//!   returned as it is.
//!
//! Each function works on the connection it is given and runs its statements one by one, as Python commits after each. Run on a
//! `Writer` transaction, a failure undoes the steps before it (Python keeps them): the only such step is the removal of the retired
//! Anthropic key row, which the next read does again.
//!
//! Not reproduced: Python's `json.loads` also reads `NaN`, `Infinity` and integers beyond 64 bits; such a stored value is returned here
//! as its text. Python's own code never writes one.
//!
//! Recorded from Python and replayed by `tests/settings.rs` (`tools/parity/gen_settings_vectors.py`).

use ax_config::pyfmt::{py_repr_str, py_strip, py_truthy};
use ax_config::secrets::{is_secret_key, SecretsStore};
use ax_core::pyjson::{dumps, float_repr};
use ax_core::vault::VaultError;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Map, Value};
use std::fmt;
use std::path::PathBuf;

/// `Database._PERSISTENT_METADATA_KEYS`.
pub const PERSISTENT_METADATA_KEYS: [&str; 6] = ["tpdb_api_token", "tpdb_token", "stashdb_api_key", "tmdb_api_key", "omdb_api_key", "opensubtitles_api_key"];

/// The purpose the old provider-keys file is sealed under (`auth/provider_keys.json`).
pub const PROVIDER_KEYS_PURPOSE: &str = "archive-x-provider-keys-v1";

/// Where a setting can live besides the table.
pub struct Stores {
    /// `config.SECRETS_PATH` with the vault.
    pub secrets: SecretsStore,
    /// `config.METADATA_KEYS_PATH`.
    pub provider_keys: PathBuf,
}

#[derive(Debug)]
pub enum SettingsError {
    Vault(VaultError),
    Sql(rusqlite::Error),
}

impl fmt::Display for SettingsError {
    /// The text Python's error would show, with its class name in front (`VaultError: ...`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SettingsError::Vault(e) => write!(f, "VaultError: {}", e.0),
            SettingsError::Sql(e) => write!(f, "sqlite3.Error: {e}"),
        }
    }
}

impl std::error::Error for SettingsError {}

impl From<VaultError> for SettingsError {
    fn from(e: VaultError) -> Self {
        SettingsError::Vault(e)
    }
}

impl From<rusqlite::Error> for SettingsError {
    fn from(e: rusqlite::Error) -> Self {
        SettingsError::Sql(e)
    }
}

type R<T> = Result<T, SettingsError>;

/// `Database.setting(key, default)`.
pub fn get(conn: &Connection, stores: &Stores, key: &str, default: Value) -> R<Value> {
    let value = setting_one(conn, stores, key, default.clone())?;
    if key == "tpdb_api_token" && (empty(&value) || py_eq(&value, &default)) {
        // An older version stored the ThePornDB token as "tpdb_token"; every lookup accepts it.
        let legacy = setting_one(conn, stores, "tpdb_token", Value::Null)?;
        if !empty(&legacy) {
            return Ok(legacy);
        }
    }
    Ok(value)
}

/// `Database.setting(key, default)` for a reader that must not write: the value, or `None` when Python's own read would change something
/// (move an old secret row to the secrets file, run the provider-keys move, seal a secrets file that is still clear text). The caller
/// then lets Python answer. Nothing here writes, not even the vault's key file.
pub fn get_read_only(conn: &Connection, stores: &Stores, key: &str, default: Value) -> R<Option<Value>> {
    let Some(value) = setting_one_read_only(conn, stores, key, default.clone())? else { return Ok(None) };
    if key == "tpdb_api_token" && (empty(&value) || py_eq(&value, &default)) {
        let Some(legacy) = setting_one_read_only(conn, stores, "tpdb_token", Value::Null)? else { return Ok(None) };
        if !empty(&legacy) {
            return Ok(Some(legacy));
        }
    }
    Ok(Some(value))
}

/// The secrets file's object without rewriting it; `None` when it is still clear text (Python seals it on its first read).
fn secrets_read_only(stores: &Stores) -> R<Option<Map<String, Value>>> {
    let path = &stores.secrets.path;
    let Ok(raw) = std::fs::read(path) else {
        return Ok(if path.exists() { None } else { Some(Map::new()) });
    };
    if !raw.starts_with(ax_core::vault::MAGIC) {
        return Ok(None);
    }
    let clear = stores.secrets.vault.unseal(&raw, ax_config::secrets::PURPOSE)?;
    match serde_json::from_slice::<Value>(&clear) {
        Ok(Value::Object(map)) => Ok(Some(map)),
        _ => Err(VaultError("Protected JSON data is invalid; no data was overwritten.".into()).into()),
    }
}

fn setting_one_read_only(conn: &Connection, stores: &Stores, key: &str, default: Value) -> R<Option<Value>> {
    if is_secret_key(key) {
        let Some(secrets) = secrets_read_only(stores)? else { return Ok(None) };
        let secret = secrets.get(key).cloned().unwrap_or(Value::Null);
        if !empty(&secret) {
            return Ok(Some(secret));
        }
        if let Some(text) = row(conn, key)? {
            if !empty(&loads_or_text(text)) {
                return Ok(None); // Python moves this row to the secrets file
            }
        }
        return Ok(Some(default));
    }
    match row(conn, key)? {
        Some(text) => Ok(Some(loads_or_text(text))),
        None if PERSISTENT_METADATA_KEYS.contains(&key) => Ok(None), // Python runs the provider-keys move first
        None => Ok(Some(default)),
    }
}

/// `Database.set_setting(key, value)`.
pub fn set(conn: &Connection, stores: &Stores, key: &str, value: &Value) -> R<()> {
    if is_secret_key(key) {
        stores.secrets.set(key, value.clone())?;
        conn.execute("DELETE FROM settings WHERE key=?", [key])?;
        return Ok(());
    }
    conn.execute("INSERT INTO settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [key, dumps(value, true).as_str()])?;
    if PERSISTENT_METADATA_KEYS.contains(&key) && py_truthy(value) {
        stores.secrets.set(key, value.clone())?;
    }
    Ok(())
}

fn row(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT value FROM settings WHERE key=?", [key], |r| r.get(0)).optional()
}

/// `json.loads(text)`, or the text itself when it is not JSON.
fn loads_or_text(text: String) -> Value {
    serde_json::from_str(&text).unwrap_or(Value::String(text))
}

/// `value in (None, "")`.
fn empty(v: &Value) -> bool {
    v.is_null() || v.as_str() == Some("")
}

fn setting_one(conn: &Connection, stores: &Stores, key: &str, default: Value) -> R<Value> {
    if is_secret_key(key) {
        let secret = stores.secrets.get(key, Value::Null)?;
        if !empty(&secret) {
            return Ok(secret);
        }
        // A row left by an older version is moved to the secrets file the first time it is read.
        if let Some(text) = row(conn, key)? {
            let value = loads_or_text(text);
            if !empty(&value) {
                stores.secrets.set(key, value.clone())?;
                conn.execute("DELETE FROM settings WHERE key=?", [key])?;
                return Ok(value);
            }
        }
        return Ok(default);
    }
    let found = match row(conn, key)? {
        Some(text) => Some(text),
        None if PERSISTENT_METADATA_KEYS.contains(&key) => {
            load_persistent_metadata_keys(conn, stores)?;
            row(conn, key)?
        }
        None => None,
    };
    Ok(found.map(loads_or_text).unwrap_or(default))
}

/// `Database._load_persistent_metadata_keys`: move the provider keys of the old provider-keys file (and of old rows) into the secrets file,
/// then empty the old file so a deleted key cannot come back from it.
pub fn load_persistent_metadata_keys(conn: &Connection, stores: &Stores) -> R<()> {
    // The assistant that used this key was removed (v18.9). Python logs a failure here and goes on.
    let _ = conn.execute("DELETE FROM settings WHERE key='anthropic_api_key'", []);
    let payload = stores.secrets.vault.read_json(&stores.provider_keys, PROVIDER_KEYS_PURPOSE, None)?;
    for key in PERSISTENT_METADATA_KEYS {
        if !empty(&stores.secrets.get(key, Value::Null)?) {
            continue;
        }
        let from_file = payload.get(key).filter(|v| py_truthy(v)).map(py_str).unwrap_or_default();
        let mut value = py_strip(&from_file).to_string();
        if let Some(text) = row(conn, key)? {
            let existing = loads_or_text(text);
            if !empty(&existing) {
                value = py_str(&existing);
            }
        }
        if !value.is_empty() {
            stores.secrets.set(key, Value::String(value))?;
        }
    }
    if stores.provider_keys.exists() {
        stores.secrets.vault.write_json(&stores.provider_keys, &Map::new(), PROVIDER_KEYS_PURPOSE)?;
    }
    Ok(())
}

/// Python's `str(value)` for a value read from JSON.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

/// Python's `repr(value)` for a value read from JSON.
fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => match n.as_i64().map(|i| i.to_string()).or_else(|| n.as_u64().map(|u| u.to_string())) {
            Some(int) => int,
            None => float_repr(n.as_f64().unwrap_or(0.0)),
        },
        Value::String(s) => py_repr_str(s),
        Value::Array(a) => format!("[{}]", a.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(o) => format!("{{{}}}", o.iter().map(|(k, v)| format!("{}: {}", py_repr_str(k), py_repr(v))).collect::<Vec<_>>().join(", ")),
    }
}

/// Python's `==` between two values read from JSON: `True == 1`, `0 == 0.0`, dicts equal whatever their order.
fn py_eq(a: &Value, b: &Value) -> bool {
    fn num(v: &Value) -> Option<f64> {
        match v {
            Value::Bool(b) => Some(f64::from(u8::from(*b))),
            Value::Number(n) => n.as_f64(),
            _ => None,
        }
    }
    match (a, b) {
        (Value::Number(x), Value::Number(y)) if x.is_i64() && y.is_i64() => x.as_i64() == y.as_i64(),
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Null, Value::Null) => true,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| py_eq(p, q)),
        (Value::Object(x), Value::Object(y)) => x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| py_eq(v, w))),
        _ => match (num(a), num(b)) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn python_equality_and_text() {
        assert!(py_eq(&json!(false), &json!(0)));
        assert!(py_eq(&json!(true), &json!(1.0)));
        assert!(!py_eq(&json!(false), &json!("")));
        assert!(!py_eq(&json!(null), &json!(0)));
        assert!(py_eq(&json!({"a": 1, "b": [true]}), &json!({"b": [1], "a": 1.0})));
        assert_eq!(py_str(&json!({"a": [1, 2.5, null, true, "x'y"]})), "{'a': [1, 2.5, None, True, \"x'y\"]}");
        assert_eq!(py_str(&json!(123)), "123");
        assert_eq!(py_str(&json!(1e16)), "1e+16");
    }
}
