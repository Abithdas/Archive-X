//! What the tests compare is recorded on Linux. A path or message made on Windows is put in the cases' spelling here: each base
//! folder by its token (as written, in Python's repr with each backslash doubled, and with `/`), then `/` between parts, and Python's
//! Windows wording of a missing file or folder as Linux's. Elsewhere only the base folders are replaced.

#![allow(dead_code)]

use serde_json::Value;

const WINDOWS_ERRORS: [(&str, &str); 2] = [
    ("[WinError 2] The system cannot find the file specified", "[Errno 2] No such file or directory"),
    ("[WinError 3] The system cannot find the path specified", "[Errno 2] No such file or directory"),
];

pub fn posix(text: &str, bases: &[(&str, &str)]) -> String {
    let mut s = text.to_string();
    for (base, token) in bases {
        if cfg!(windows) {
            s = s.replace(&base.replace('\\', "\\\\"), token).replace(&base.replace('\\', "/"), token);
        }
        s = s.replace(base, token);
    }
    if cfg!(windows) {
        s = s.replace("\\\\", "/").replace('\\', "/");
        for (windows, linux) in WINDOWS_ERRORS {
            s = s.replace(windows, linux);
        }
    }
    s
}

/// [`posix`] over every string of a value, keys too.
pub fn posix_value(v: &Value, bases: &[(&str, &str)]) -> Value {
    match v {
        Value::String(s) => Value::String(posix(s, bases)),
        Value::Array(a) => Value::Array(a.iter().map(|x| posix_value(x, bases)).collect()),
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (posix(k, bases), posix_value(x, bases))).collect()),
        other => other.clone(),
    }
}

/// `/` between parts on Windows (a relative path, a name under a folder); unchanged elsewhere.
pub fn slashes(text: &str) -> String {
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.to_string()
    }
}

/// A canonical path as Python's `resolve()` gives it: on Windows without the verbatim `\\?\` prefix `canonicalize` adds (a path
/// under that prefix has `..` and `/` resolved when joined, which Python's paths never do).
pub fn unverbatim(path: std::path::PathBuf) -> std::path::PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => std::path::PathBuf::from(rest),
        _ => path,
    }
}

/// A recorded path under `token` as this system writes it: the token by `base` and, on Windows, `\` between the parts (as Python's
/// `realpath` and `os.path.join` write it there). Text without the token is left as it is.
pub fn native(text: &str, token: &str, base: &str) -> String {
    if !text.contains(token) {
        return text.to_string();
    }
    let rest = text.replace(token, "\u{0}");
    let rest = if cfg!(windows) { rest.replace('/', "\\") } else { rest };
    rest.replace('\u{0}', base)
}
