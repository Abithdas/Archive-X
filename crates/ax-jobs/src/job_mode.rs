//! Port of `telegram_archive/core/job_mode.py`: which content mode (SFW or NSFW) a background job belongs to, so each mode lists only
//! its own tasks and only counts the other's.
//!
//! A job belongs to the mode of the channels (or local folders) it names: its source and destination columns, and the channel ids in its
//! detail. It is an SFW job only when every channel it names is rated `sfw`; any other rating, and a channel the library does not know,
//! count as NSFW, as everywhere else. A job that names no channel (a backup, a cleanup) belongs to both and is always listed.
//!
//! Replayed by `tests/job_routes.rs` through the transfer lanes, recorded from Python.

use crate::manager_policy::py_str;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};

/// Job rows as the database hands them over.
pub type Jobs = Vec<Map<String, Value>>;

const DETAIL_KEYS: [&str; 12] = [
    "channel_ids",
    "channels",
    "source_channels",
    "source_channel",
    "source_channel_ids",
    "destination_channel",
    "destination_channel_id",
    "channel_id",
    "channel",
    "folder_id",
    "folder_ids",
    "target_channel",
];

/// `re.findall(r"-?\d{5,}", text)`: runs of five digits or more, with a minus sign in front when there is one. ASCII digits only, where
/// Python's `\d` also takes the digits of other scripts.
fn long_numbers(text: &str, out: &mut BTreeSet<String>) {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        let digits_from = if b[i] == b'-' { i + 1 } else { i };
        let mut end = digits_from;
        while end < b.len() && b[end].is_ascii_digit() {
            end += 1;
        }
        if end - digits_from >= 5 {
            out.insert(text[start..end].to_string());
            i = end;
        } else {
            i += 1;
        }
    }
}

fn ids_in(value: &Value, out: &mut BTreeSet<String>, depth: u32) {
    if depth > 3 {
        return;
    }
    match value {
        Value::Number(n) if !n.is_f64() => {
            // a whole number is a channel id when it is long enough
            let long = n.as_i64().is_none_or(|i| i.unsigned_abs() >= 10_000);
            if long {
                out.insert(n.to_string());
            }
        }
        Value::String(s) => long_numbers(s, out),
        Value::Object(o) => {
            for key in ["id", "telegram_id", "channel_id"] {
                if let Some(v) = o.get(key) {
                    ids_in(v, out, depth + 1);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                ids_in(item, out, depth + 1);
            }
        }
        _ => {}
    }
}

/// `json.loads(text or "{}")`, or `{}` when it cannot be read.
fn loaded_detail(raw: Option<&Value>) -> Value {
    match raw {
        Some(Value::String(s)) if !s.is_empty() => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
        _ => json!({}),
    }
}

/// `channel_ids_of`: the channel and folder ids a job works on.
pub fn channel_ids_of(job: &Map<String, Value>) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    for key in ["source_channel", "destination_channel"] {
        if let Some(v) = job.get(key) {
            ids_in(v, &mut ids, 0);
        }
    }
    if let Value::Object(detail) = loaded_detail(job.get("detail")) {
        for key in DETAIL_KEYS {
            if let Some(v) = detail.get(key) {
                ids_in(v, &mut ids, 0);
            }
        }
    }
    ids
}

/// `modes_of`: job id → `sfw`, `nsfw`, or `""` for a job that names no channel. `ratings` gets every id named, sorted, once, and answers
/// `COALESCE(content_rating, 'nsfw')` of those it knows; it is not asked when no job names a channel.
pub fn modes_of(jobs: &[Map<String, Value>], ratings: impl FnOnce(&[String]) -> HashMap<String, String>) -> HashMap<String, &'static str> {
    let wanted: Vec<(String, BTreeSet<String>)> = jobs.iter().map(|j| (py_str(j.get("id").unwrap_or(&Value::Null)), channel_ids_of(j))).collect();
    let every: BTreeSet<String> = wanted.iter().flat_map(|(_, ids)| ids.iter().cloned()).collect();
    let known: HashMap<String, String> =
        if every.is_empty() { HashMap::new() } else { ratings(&every.into_iter().collect::<Vec<_>>()).into_iter().map(|(id, r)| (id, r.to_lowercase())).collect() };
    let mut out = HashMap::new();
    for (job_id, ids) in wanted {
        let mode = if ids.is_empty() {
            ""
        } else if ids.iter().all(|i| known.get(i).is_some_and(|r| r == "sfw")) {
            "sfw"
        } else {
            "nsfw"
        };
        out.insert(job_id, mode);
    }
    out
}

/// `split_by_mode`: the jobs of this mode (with those of both), and the other mode's.
pub fn split_by_mode(jobs: Jobs, modes: &HashMap<String, &str>, mode: &str) -> (Jobs, Jobs) {
    jobs.into_iter().partition(|j| {
        let m = modes.get(&py_str(j.get("id").unwrap_or(&Value::Null))).copied().unwrap_or("");
        m.is_empty() || m == mode
    })
}

/// `other_summary`: how many tasks the other mode has, and how many of them run now, without saying what they are.
pub fn other_summary(other: &[Map<String, Value>]) -> Value {
    let running = other
        .iter()
        .filter(|j| {
            let status = j.get("status").filter(|s| crate::manager_policy::truthy(s)).map(py_str).unwrap_or_default().to_uppercase();
            ["RUNNING", "PAUSING", "RECOVERING"].contains(&status.as_str())
        })
        .count();
    json!({"count": other.len(), "running": running})
}

/// `watchdogs_for_mode`: the watchdog snapshot as the open mode may show it. The other mode's tasks' rows go, and in SFW the operations
/// a task's children report (their text can name an adult file) are not listed. A snapshot that is not an object with a list of rows is
/// left as it is.
pub fn watchdogs_for_mode(snapshot: Value, other: &[Map<String, Value>], sfw: bool) -> Value {
    let Value::Object(mut snap) = snapshot else { return snapshot };
    let Some(Value::Array(rows)) = snap.get("jobs") else { return Value::Object(snap) };
    let hidden: BTreeSet<String> = other.iter().map(|j| py_str(j.get("id").unwrap_or(&Value::Null))).collect();
    let mut kept = Vec::new();
    for row in rows {
        let Value::Object(r) = row else {
            kept.push(row.clone());
            continue;
        };
        if hidden.contains(&py_str(r.get("name").unwrap_or(&Value::Null))) {
            continue;
        }
        let mut r = r.clone();
        if sfw {
            if let Some(Value::Object(meta)) = r.get_mut("metadata") {
                if meta.contains_key("active_child_operations") {
                    meta.insert("active_child_operations".into(), json!([]));
                }
            }
        }
        kept.push(Value::Object(r));
    }
    snap.insert("jobs".into(), Value::Array(kept));
    Value::Object(snap)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: &str, source: Value, detail: &str) -> Map<String, Value> {
        json!({"id": id, "source_channel": source, "destination_channel": "", "detail": detail}).as_object().unwrap().clone()
    }

    #[test]
    fn the_ids_a_job_names() {
        let ids = channel_ids_of(&job("a", json!("-1009000000001,-12,123456"), r#"{"channel_ids": [-1009000000002, 9999, 10000, true, 1.5e6], "channel": {"id": "x77777"}}"#));
        let want: BTreeSet<String> = ["-1009000000001", "123456", "-1009000000002", "10000", "77777"].iter().map(|s| s.to_string()).collect();
        assert_eq!(ids, want);
        // deeper than three levels is not looked at
        assert!(channel_ids_of(&job("b", json!(""), r#"{"channels": [[[[123456]]]]}"#)).is_empty());
        assert_eq!(channel_ids_of(&job("c", json!(""), r#"{"channels": [[[123456]]]}"#)).len(), 1);
        assert!(channel_ids_of(&job("d", json!(""), "not json")).is_empty());
    }

    #[test]
    fn only_all_sfw_channels_make_an_sfw_job() {
        let jobs = [job("a", json!("11111"), ""), job("b", json!("11111,22222"), ""), job("c", json!("33333"), ""), job("d", json!(""), ""), job("e", json!("44444"), "")];
        let ratings = |ids: &[String]| {
            assert_eq!(ids, ["11111", "22222", "33333", "44444"]);
            HashMap::from([("11111".to_string(), "SFW".to_string()), ("22222".to_string(), "nsfw".to_string()), ("33333".to_string(), "mixed".to_string())])
        };
        let modes = modes_of(&jobs, ratings);
        assert_eq!((modes["a"], modes["b"], modes["c"], modes["d"], modes["e"]), ("sfw", "nsfw", "nsfw", "", "nsfw"));
        assert!(modes_of(&[job("d", json!(""), "")], |_| panic!("not asked")).values().all(|m| m.is_empty()));
    }
}
