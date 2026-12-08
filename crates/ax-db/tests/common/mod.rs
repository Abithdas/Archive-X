//! Shared by the replay tests: the tables as the Python side creates them, and rows as Python's `json.dumps` sees them.
#![allow(dead_code)]

use ax_db::rusqlite::{types::ValueRef, Connection};
use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};

pub fn schema() -> Value {
    serde_json::from_str(include_str!("../../schema/schema.json")).unwrap()
}

/// The table from the committed snapshot, with the keys it lists, `extra` constraints, and the defaults Python's DDL has for columns the code leaves out.
pub fn create_table(c: &Connection, snapshot: &Value, table: &str, extra: &str) {
    let cols = snapshot[table].as_array().unwrap();
    let pks: Vec<&str> = cols.iter().filter(|c| c["pk"] == true).map(|c| c["name"].as_str().unwrap()).collect();
    let mut defs: Vec<String> = Vec::new();
    for col in cols {
        let name = col["name"].as_str().unwrap();
        let ty = col["type"].as_str().unwrap();
        let single_integer_key = pks.len() == 1 && pks[0] == name && ty == "INTEGER";
        let mut def = format!("\"{name}\" {ty}");
        if single_integer_key {
            def.push_str(" PRIMARY KEY AUTOINCREMENT");
        } else if col["notnull"] == true {
            def.push_str(" NOT NULL");
            if (table, name) == ("job_executions", "failure_class") {
                def.push_str(" DEFAULT ''");
            }
        }
        defs.push(def);
    }
    if pks.len() > 1 || (pks.len() == 1 && !defs.iter().any(|d| d.contains("PRIMARY KEY"))) {
        defs.push(format!("PRIMARY KEY({})", pks.iter().map(|p| format!("\"{p}\"")).collect::<Vec<_>>().join(", ")));
    }
    if !extra.is_empty() {
        defs.push(extra.to_string());
    }
    c.execute_batch(&format!("CREATE TABLE \"{table}\" ({});", defs.join(", "))).unwrap();
}

/// `YYYY-MM-DDTHH:MM:SS` with an optional `.ffffff`, then `+00:00`.
pub fn is_iso(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 25 || !s.ends_with("+00:00") {
        return false;
    }
    let body = &b[..b.len() - 6];
    let ok_date = body.len() >= 19
        && body[4] == b'-'
        && body[7] == b'-'
        && body[10] == b'T'
        && body[13] == b':'
        && body[16] == b':'
        && body[..19].iter().enumerate().all(|(i, c)| matches!(i, 4 | 7 | 10 | 13 | 16) || c.is_ascii_digit());
    let rest = &body[19..];
    ok_date && (rest.is_empty() || (rest.len() == 7 && rest[0] == b'.' && rest[1..].iter().all(|c| c.is_ascii_digit())))
}

/// One row, every column, as JSON (integers stay integers, reals stay reals).
pub fn rows(c: &Connection, table: &str) -> Vec<Map<String, Value>> {
    let mut st = c.prepare(&format!("SELECT * FROM {table}")).unwrap();
    let cols: Vec<String> = st.column_names().map(|s| s.to_string()).collect();
    st.query_map([], |r| {
        let mut m = Map::new();
        for (i, name) in cols.iter().enumerate() {
            m.insert(
                name.clone(),
                match r.get_ref(i)? {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(v) => Value::from(v),
                    ValueRef::Real(v) => Value::from(v),
                    ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).to_string()),
                    ValueRef::Blob(_) => Value::Null,
                },
            );
        }
        Ok(m)
    })
    .unwrap()
    .map(|r| r.unwrap())
    .collect()
}

pub fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

pub fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Every string literal in `source` (normal and raw, escapes dropped), up to the first `#[cfg(test)]`: test modules write fixtures, the app does
/// not run them.
pub fn string_literals(source: &str) -> Vec<String> {
    let source = source.split("#[cfg(test)]").next().unwrap_or("");
    let b: Vec<char> = source.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == '/' && b.get(i + 1) == Some(&'/') {
            while i < b.len() && b[i] != '\n' {
                i += 1;
            }
        } else if c == '\'' {
            // a char literal such as '"' or '\"'; a lifetime has no closing quote nearby
            if b.get(i + 2) == Some(&'\'') {
                i += 3;
            } else if b.get(i + 1) == Some(&'\\') && b.get(i + 3) == Some(&'\'') {
                i += 4;
            } else {
                i += 1;
            }
        } else if c == 'r' && (b.get(i + 1) == Some(&'"') || b.get(i + 1) == Some(&'#')) && (i == 0 || !(b[i - 1].is_alphanumeric() || b[i - 1] == '_')) {
            let mut j = i + 1;
            let mut hashes = 0;
            while b.get(j) == Some(&'#') {
                hashes += 1;
                j += 1;
            }
            if b.get(j) != Some(&'"') {
                i += 1;
                continue;
            }
            j += 1;
            let close: String = std::iter::once('"').chain(std::iter::repeat_n('#', hashes)).collect();
            let rest: String = b[j..].iter().collect();
            let end = rest.find(&close).unwrap_or(rest.len());
            out.push(rest[..end].to_string());
            i = j + rest[..end].chars().count() + close.chars().count();
        } else if c == '"' {
            i += 1;
            let mut text = String::new();
            while i < b.len() && b[i] != '"' {
                if b[i] == '\\' {
                    i += 1;
                    match b.get(i) {
                        // a backslash at the end of a line continues the literal without the newline and the next line's indent
                        // (`\r\n` too: a Windows checkout has CRLF line ends, which rustc reads the same way)
                        Some('\n') | Some('\r') => {
                            i += 1;
                            while i < b.len() && b[i].is_whitespace() {
                                i += 1;
                            }
                        }
                        Some(&e) => {
                            text.push(match e {
                                'n' => '\n',
                                't' => '\t',
                                'r' => '\r',
                                '0' => '\0',
                                other => other,
                            });
                            i += 1;
                        }
                        None => {}
                    }
                    continue;
                }
                text.push(b[i]);
                i += 1;
            }
            out.push(text);
            i += 1;
        } else {
            i += 1;
        }
    }
    out
}

/// The literals of `source` as one text, separated by spaces.
pub fn string_literals_joined(source: &str) -> String {
    string_literals(source).join(" ")
}
