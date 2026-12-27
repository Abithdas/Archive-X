//! What Python does with a value it read from SQLite: `str(x)`, `int(x)`, `float(x)`, `bool(x)`, `x or ""`, and the JSON of it.

use ax_config::pyfmt::{is_py_space, py_strip};
use ax_core::pyjson::float_repr;
use rusqlite::types::Value;
use rusqlite::Connection;

use super::UpgradeError;

/// One row with its column names, as `dict(row)` sees it.
#[derive(Debug, Clone, Default)]
pub struct Row(pub Vec<(String, Value)>);

impl Row {
    /// `row[name]` (`dict(row).get(name)`: NULL when the column is not there).
    pub fn get(&self, name: &str) -> &Value {
        self.0.iter().find(|(k, _)| k == name).map(|(_, v)| v).unwrap_or(&Value::Null)
    }

    pub fn has(&self, name: &str) -> bool {
        self.0.iter().any(|(k, _)| k == name)
    }
}

/// Every row of a query, with its column names.
pub fn rows(conn: &Connection, sql: &str, params: impl rusqlite::Params) -> rusqlite::Result<Vec<Row>> {
    let mut stmt = conn.prepare(sql)?;
    let names: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
    let out = stmt.query_map(params, |r| {
        let mut cells = Vec::with_capacity(names.len());
        for (i, n) in names.iter().enumerate() {
            cells.push((n.clone(), r.get::<_, Value>(i)?));
        }
        Ok(Row(cells))
    })?;
    out.collect()
}

/// `bool(x)`.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Integer(i) => *i != 0,
        Value::Real(f) => *f != 0.0,
        Value::Text(s) => !s.is_empty(),
        Value::Blob(b) => !b.is_empty(),
    }
}

/// `str(x)`. A blob (`b'...'` in Python) is refused: no column these steps read holds one.
pub fn text(v: &Value) -> Result<String, UpgradeError> {
    match v {
        Value::Null => Ok("None".into()),
        Value::Integer(i) => Ok(i.to_string()),
        Value::Real(f) => Ok(float_repr(*f)),
        Value::Text(s) => Ok(s.clone()),
        Value::Blob(_) => Err(UpgradeError::Data("a text column holds binary data".into())),
    }
}

/// `str(x or "")`.
pub fn text_or_empty(v: &Value) -> Result<String, UpgradeError> {
    if truthy(v) {
        text(v)
    } else {
        Ok(String::new())
    }
}

/// `int(x)`: a whole number, a float cut toward zero, or a text that is a whole number (with spaces around and `_` between digits).
pub fn int(v: &Value) -> Result<i64, UpgradeError> {
    let bad = || UpgradeError::Data(format!("not a whole number: {v:?}"));
    match v {
        Value::Integer(i) => Ok(*i),
        Value::Real(f) if f.is_finite() => Ok(f.trunc() as i64),
        Value::Text(s) => {
            let t = py_strip(s);
            let (sign, digits) = match t.strip_prefix('-') {
                Some(rest) => (-1, rest),
                None => (1, t.strip_prefix('+').unwrap_or(t)),
            };
            if digits.is_empty() || digits.starts_with('_') || digits.ends_with('_') || digits.contains("__") || !digits.chars().all(|c| c.is_ascii_digit() || c == '_') {
                return Err(bad());
            }
            digits.replace('_', "").parse::<i64>().map(|n| sign * n).map_err(|_| bad())
        }
        _ => Err(bad()),
    }
}

/// `int(x or 0)`.
pub fn int_or_zero(v: &Value) -> Result<i64, UpgradeError> {
    if truthy(v) {
        int(v)
    } else {
        Ok(0)
    }
}

/// `float(x or 0)`.
pub fn float_or_zero(v: &Value) -> Result<f64, UpgradeError> {
    if !truthy(v) {
        return Ok(0.0);
    }
    match v {
        Value::Integer(i) => Ok(*i as f64),
        Value::Real(f) => Ok(*f),
        Value::Text(s) => py_strip(s).replace('_', "").parse::<f64>().map_err(|_| UpgradeError::Data(format!("not a number: {s:?}"))),
        _ => Err(UpgradeError::Data("not a number".into())),
    }
}

/// The value as JSON (`json.dumps` of what sqlite3 returned); `None` for what `json.dumps` refuses (bytes) or writes as NaN/Infinity.
pub fn json(v: &Value) -> Option<serde_json::Value> {
    Some(match v {
        Value::Null => serde_json::Value::Null,
        Value::Integer(i) => (*i).into(),
        Value::Real(f) => serde_json::Number::from_f64(*f)?.into(),
        Value::Text(s) => s.clone().into(),
        Value::Blob(_) => return None,
    })
}

/// `" ".join(s.split())`.
pub fn split_join(s: &str) -> String {
    s.split(is_py_space).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

/// Python's `bool` of a value read from JSON.
pub fn json_truthy(v: &serde_json::Value) -> bool {
    use serde_json::Value as J;
    match v {
        J::Null => false,
        J::Bool(b) => *b,
        J::Number(n) => n.as_f64() != Some(0.0),
        J::String(s) => !s.is_empty(),
        J::Array(a) => !a.is_empty(),
        J::Object(o) => !o.is_empty(),
    }
}

/// `str(value or "")` of a value read from JSON.
pub fn json_text_or_empty(v: &serde_json::Value) -> String {
    if json_truthy(v) {
        crate::settings::py_str(v)
    } else {
        String::new()
    }
}
