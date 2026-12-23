//! A parent job waiting on a child job it started (`jobs/manager.py` `register_supervised_child`, `unregister_supervised_child`,
//! `supervised_child`, `observe_supervised_child`).
//!
//! The record lives only while the parent waits; the child's row and its activity are the durable truth. A child that merely has a
//! live task is alive, not progressing: progress is a change of its status, admission, operation, item or counters, or a newer
//! activity event. A known queue, resource, playback or rate-limit wait counts as progress, so it never hits the parent's
//! no-progress deadline. Times are the manager's monotonic clock, passed in. `tests/supervision.rs` replays what Python did
//! (`tools/parity/gen_supervision_vectors.py`).

use std::collections::BTreeMap;

use ax_core::text::casefold;
use serde_json::{json, Map, Value};

/// The operations that are a legitimate wait (matched as parts of the casefolded operation).
const LEGITIMATE_WAITS: [&str; 22] = [
    "paused while a video is playing",
    "waiting for playback",
    "waiting for resource capacity",
    "waiting for resources",
    "waiting for shared cpu/disk capacity",
    "waiting for shared cpu/disk worker capacity",
    "waiting for reserved metadata worker capacity",
    "waiting for independent worker capacity",
    "waiting for worker category capacity",
    "waiting for execution lane",
    "waiting for orchestrator capacity",
    "waiting for telegram transfer capacity",
    "waiting for telegram rate-limit cooldown",
    "waiting for background priority",
    "waiting for download engine",
    "waiting for qbit",
    "retry scheduled",
    "retry budget preserved",
    "telegram floodwait",
    "flood_wait",
    "flood wait",
    "rate limit cooldown",
];

/// What progress is compared by: status, admission, operation, item, then `progress`, `completed` and `total` as stored.
#[derive(Debug, Clone)]
pub struct Signature {
    pub status: String,
    pub admission: String,
    pub operation: String,
    pub item: String,
    pub counters: [Value; 3],
}

/// Python compares the counters as numbers: `3 == 3.0`, and `True == 1`.
fn same_number(a: &Value, b: &Value) -> bool {
    let num = |v: &Value| match v {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        _ => None,
    };
    match (num(a), num(b)) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

impl PartialEq for Signature {
    fn eq(&self, o: &Self) -> bool {
        self.status == o.status
            && self.admission == o.admission
            && self.operation == o.operation
            && self.item == o.item
            && self.counters.iter().zip(&o.counters).all(|(a, b)| same_number(a, b))
    }
}

impl Signature {
    /// The tuple as Python's JSON writes it.
    pub fn to_json(&self) -> Value {
        json!([self.status, self.admission, self.operation, self.item, self.counters[0], self.counters[1], self.counters[2]])
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Child {
    pub parent_job_id: String,
    pub child_job_id: String,
    pub label: String,
    pub registered_monotonic: f64,
    pub last_observed_monotonic: f64,
    pub last_progress_monotonic: f64,
    pub last_activity_id: Option<i64>,
    pub last_signature: Option<Signature>,
    pub last_progress_reason: Option<&'static str>,
}

impl Child {
    /// The record as Python's dict has it (`supervised_child`).
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("parent_job_id".into(), json!(self.parent_job_id));
        m.insert("child_job_id".into(), json!(self.child_job_id));
        m.insert("label".into(), json!(self.label));
        m.insert("registered_monotonic".into(), json!(self.registered_monotonic));
        m.insert("last_observed_monotonic".into(), json!(self.last_observed_monotonic));
        m.insert("last_progress_monotonic".into(), json!(self.last_progress_monotonic));
        m.insert("last_activity_id".into(), json!(self.last_activity_id));
        m.insert("last_signature".into(), self.last_signature.as_ref().map(Signature::to_json).unwrap_or(Value::Null));
        if let Some(r) = self.last_progress_reason {
            m.insert("last_progress_reason".into(), json!(r));
        }
        Value::Object(m)
    }
}

/// `str(value or "")` for a row's text field.
fn field(row: &Map<String, Value>, key: &str) -> String {
    match row.get(key) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(false)) => String::new(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => String::new(),
        Some(other) => other.to_string(),
    }
}

/// `row.get("current_operation") or row.get("operation")`.
fn operation(row: &Map<String, Value>) -> String {
    let op = field(row, "current_operation");
    if op.is_empty() {
        field(row, "operation")
    } else {
        op
    }
}

#[derive(Debug, Default)]
pub struct Supervision {
    children: BTreeMap<String, Child>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Invalid(pub &'static str);

impl Supervision {
    /// `register_supervised_child`. Registering again for the same parent keeps the progress watermark (a parent resuming its wait).
    pub fn register(&mut self, parent_job_id: &str, child_job_id: &str, label: &str, now: f64) -> Result<Value, Invalid> {
        let (parent, child) = (parent_job_id.trim(), child_job_id.trim());
        if parent.is_empty() || child.is_empty() || parent == child {
            return Err(Invalid("parent and child job IDs must be non-empty and different"));
        }
        let previous = self.children.get(child).filter(|p| p.parent_job_id == parent).cloned();
        let label: String = if label.is_empty() { "child".into() } else { label.chars().take(120).collect() };
        let record = match previous {
            Some(p) => Child {
                label,
                // `float(previous.get("registered_monotonic") or now)`: a zero time counts as none
                registered_monotonic: if p.registered_monotonic != 0.0 { p.registered_monotonic } else { now },
                last_observed_monotonic: now,
                ..p
            },
            None => Child {
                parent_job_id: parent.into(),
                child_job_id: child.into(),
                label,
                registered_monotonic: now,
                last_observed_monotonic: now,
                last_progress_monotonic: now,
                last_activity_id: None,
                last_signature: None,
                last_progress_reason: None,
            },
        };
        let out = record.to_json();
        self.children.insert(child.into(), record);
        Ok(out)
    }

    /// `unregister_supervised_child`: only the parent that registered the child can let it go.
    pub fn unregister(&mut self, parent_job_id: &str, child_job_id: &str) {
        let child = child_job_id.trim();
        if self.children.get(child).is_some_and(|c| c.parent_job_id == parent_job_id.trim()) {
            self.children.remove(child);
        }
    }

    pub fn child(&self, child_job_id: &str) -> Option<&Child> {
        self.children.get(child_job_id.trim())
    }

    /// `observe_supervised_child`: compare the child's row (and its newest activity id) with the last look.
    pub fn observe(&mut self, child_job_id: &str, row: &Map<String, Value>, activity_id: Option<i64>, now: f64) -> Value {
        let child_id = child_job_id.trim();
        let Some(record) = self.children.get_mut(child_id) else {
            return json!({"registered": false, "no_progress_seconds": 0.0, "waiting": false});
        };
        let signature = Signature {
            status: field(row, "status").to_uppercase(),
            admission: field(row, "admission_state").to_uppercase(),
            operation: operation(row),
            item: field(row, "current_item"),
            counters: ["progress", "completed", "total"].map(|k| row.get(k).cloned().unwrap_or(Value::Null)),
        };
        let mut progress_changed = record.last_signature.as_ref().is_some_and(|p| *p != signature);
        if let (Some(cur), Some(prev)) = (activity_id, record.last_activity_id) {
            if cur > prev {
                progress_changed = true;
            }
        }
        let operation = casefold(operation(row).trim());
        let waiting = ["QUEUED", "PAUSED", "INTERRUPTED"].contains(&signature.status.as_str())
            || ["WAITING", "BLOCKED", "DELAYED"].contains(&signature.admission.as_str())
            || LEGITIMATE_WAITS.iter().any(|t| operation.contains(t));
        if record.last_signature.is_none() || progress_changed || waiting {
            record.last_progress_monotonic = now;
            record.last_progress_reason = Some(if waiting {
                "legitimate_wait"
            } else if progress_changed {
                "child_state_or_activity_changed"
            } else {
                "supervision_started"
            });
        }
        let sig_json = signature.to_json();
        record.last_signature = Some(signature);
        if activity_id.is_some() {
            record.last_activity_id = activity_id;
        }
        record.last_observed_monotonic = now;
        json!({
            "registered": true,
            "parent_job_id": record.parent_job_id,
            "child_job_id": child_id,
            "label": if record.label.is_empty() { "child" } else { &record.label },
            "progress_changed": progress_changed,
            "waiting": waiting,
            "last_progress_reason": record.last_progress_reason.unwrap_or(""),
            // `float(record.get("last_progress_monotonic") or now)`: a zero time counts as none
            "no_progress_seconds": if record.last_progress_monotonic == 0.0 { 0.0 } else { (now - record.last_progress_monotonic).max(0.0) },
            "signature": sig_json,
            "last_activity_id": record.last_activity_id,
        })
    }
}
