//! The database side of the job control routes (`ax_jobs::job_routes`) as the front door runs them while it runs the jobs (wiring
//! batch W2d): the rows, the journal, the dependencies and the maintenance settings that `web/routes_jobs.py` reads and writes through
//! the app's database. Like the manager's own writes of the job tables, these run in the app only while the front door has the jobs
//! (`crates/ax-db/OWNERSHIP.md`).

use std::collections::HashMap;

use ax_db::rusqlite::Connection;
use serde_json::{Map, Value};

use crate::job_routes::NewJob;
use crate::manager_policy::py_str;

/// `db.get_job`.
pub fn get_job(c: &Connection, job_id: &str) -> Result<Option<Map<String, Value>>, String> {
    ax_db::job_reads::get_job(c, job_id).map_err(|e| e.to_string())
}

/// `jobs.is_active`.
pub fn is_active(c: &Connection, job_type: &str) -> Result<bool, String> {
    crate::queueing::is_active(c, job_type).map_err(|e| e.to_string())
}

/// `db.update_job`.
pub fn update_job(c: &Connection, job_id: &str, fields: &Map<String, Value>) -> Result<(), String> {
    ax_db::jobs::update_job(c, job_id, fields).map_err(|e| e.to_string())
}

/// `jobs.clear_maintenance_suppression`.
pub fn clear_maintenance_suppression(c: &Connection, job_type: &str, reason: &str) -> Result<(), String> {
    crate::recovery::clear_maintenance_suppression(c, job_type, reason).map_err(|e| e.to_string())
}

/// `jobs.recovery.record(...)`, under the launch the manager runs.
pub fn record_recovery(c: &Connection, launch_id: &str, job_id: &str, event: &str, status: &str, operation: &str, payload: Value) -> Result<(), String> {
    crate::recovery::record_operation(c, launch_id, job_id, event, status, operation, payload).map_err(|e| e.to_string())
}

/// `jobs.recovery_snapshot()`.
pub fn recovery_snapshot(c: &Connection, launch_id: &str) -> Result<Value, String> {
    crate::recovery::recovery_snapshot(c, launch_id).map_err(|e| e.to_string())
}

/// `db.create_job(job_type, source, destination, False, detail, depends_on=..., priority=..., ...)`: the job and its journal entry
/// in one transaction, then its dependencies in a step of their own, as Python commits them. `Err` where Python raises.
pub fn create_job(c: &Connection, job: &NewJob) -> Result<String, String> {
    let (row, deps) = new_job(job)?;
    let tx = c.unchecked_transaction().map_err(|e| e.to_string())?;
    let id = ax_db::jobs::create_job(&tx, &job.job_type, &row).map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    ax_db::jobs::add_job_dependencies(c, &id, &deps, "SUCCESS").map_err(|e| e.to_string())?;
    Ok(id)
}

/// Python's `int(value)` for a number a client sent: a whole number, a float cut toward zero, a bool, or a string of digits.
fn py_int(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// `db.create_job`'s arguments as the route passes them on, or why Python would raise.
fn new_job(job: &NewJob) -> Result<(ax_db::jobs::NewJob, Vec<String>), String> {
    let priority = match &job.priority {
        Value::Null => None,
        v => Some(py_int(v).ok_or_else(|| format!("priority {v} is not a number"))?),
    };
    let max_retries = py_int(&job.max_retries).ok_or_else(|| format!("max_retries {} is not a number", job.max_retries))?;
    let deadline_at = match &job.deadline_at {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        v => return Err(format!("deadline_at {v} cannot be stored")),
    };
    // `for x in dependencies or []` and `str(x)`; Python's `or` already turned an empty value into `[]`
    let depends_on = match &job.depends_on {
        Value::Null => Vec::new(),
        Value::Array(a) => a.iter().map(py_str).collect(),
        Value::Object(m) => m.keys().cloned().collect(),
        v => return Err(format!("depends_on {v} is not a list")),
    };
    Ok((
        ax_db::jobs::NewJob {
            source: job.source.clone(),
            destination: job.destination.clone(),
            detail: job.detail.clone(),
            priority,
            max_retries,
            deadline_at,
            resource_requirements: Some(job.resource_requirements.clone()),
            ..Default::default()
        },
        depends_on,
    ))
}

// -- what the status, the bootstrap, the watchdogs and the diagnostics summary read (W2d part 2) ------------------------------------

/// `content_mode.get_mode(db)`: `"nsfw"` only when that is what is saved; anything else, or nothing readable, is SFW (the side that
/// shows less).
pub fn content_mode(c: &Connection) -> String {
    use ax_db::rusqlite::OptionalExtension;
    // `Database.setting` reads text that is not JSON as it is
    let raw: Option<String> = c.query_row("SELECT value FROM settings WHERE key='content_mode'", [], |r| r.get(0)).optional().ok().flatten();
    let text = match raw.map(|t| serde_json::from_str::<Value>(&t).unwrap_or(Value::String(t))) {
        Some(Value::String(s)) => s,
        _ => String::new(),
    };
    if ax_core::scene_parser::py_strip(&text).to_lowercase() == "nsfw" { "nsfw" } else { "sfw" }.to_string()
}

/// `COALESCE(content_rating, 'nsfw')` of the channels among `ids` (`job_mode.split_by_mode`).
pub fn channel_ratings(c: &Connection, ids: &[String]) -> Result<HashMap<String, String>, String> {
    let mut out = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let marks = vec!["?"; ids.len()].join(",");
    let sql = format!("SELECT CAST(telegram_id AS TEXT), COALESCE(content_rating,'nsfw') FROM main.channels WHERE CAST(telegram_id AS TEXT) IN ({marks})");
    let mut st = c.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = st
        .query_map(ax_db::rusqlite::params_from_iter(ids.iter()), |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| e.to_string())?;
    for row in rows {
        let (id, rating) = row.map_err(|e| e.to_string())?;
        out.insert(id, rating);
    }
    Ok(out)
}

/// `db.job_dashboard_snapshot()`: the active jobs by `created_at`, and the last finished job of each type.
pub fn dashboard_snapshot(c: &Connection) -> Result<(Vec<Map<String, Value>>, Value), String> {
    let v = ax_db::job_reads::job_dashboard_snapshot(c).map_err(|e| e.to_string())?;
    let mut parts = match v {
        Value::Array(a) => a.into_iter(),
        _ => return Err("job_dashboard_snapshot".into()),
    };
    let active = match parts.next() {
        Some(Value::Array(rows)) => rows.into_iter().filter_map(|r| if let Value::Object(o) = r { Some(o) } else { None }).collect(),
        _ => Vec::new(),
    };
    Ok((active, parts.next().unwrap_or_else(|| Value::Object(Map::new()))))
}

/// `db.active_jobs()`.
pub fn active_jobs(c: &Connection) -> Result<Vec<Map<String, Value>>, String> {
    ax_db::job_reads::active_jobs(c, None).map_err(|e| e.to_string())
}

/// `db.job_dependencies(job_id)`: a job's dependencies with each one's status, oldest first.
pub fn job_dependencies(c: &Connection, job_id: &str) -> Result<Value, String> {
    let rows = ax_db::job_reads::rows_as_maps(
        c,
        "SELECT d.*, j.status AS dependency_status FROM job_dependencies d LEFT JOIN jobs j ON j.id=d.depends_on_job_id WHERE d.job_id=? ORDER BY d.created_at",
        [job_id],
    )
    .map_err(|e| e.to_string())?;
    Ok(Value::Array(rows.into_iter().map(Value::Object).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_new_jobs_numbers_are_read_as_python_reads_them() {
        let job = |priority: Value, max_retries: Value, deadline_at: Value, depends_on: Value| NewJob {
            job_type: "METADATA_SYNC".into(),
            source: "s".into(),
            destination: "d".into(),
            detail: "{}".into(),
            depends_on,
            priority,
            max_retries,
            deadline_at,
            resource_requirements: json!({}),
        };
        let (row, deps) = new_job(&job(json!(7.9), json!("4"), json!("2026-12-31"), json!(["a", 5]))).unwrap();
        assert_eq!((row.priority, row.max_retries, row.deadline_at.as_deref()), (Some(7), 4, Some("2026-12-31")));
        assert_eq!(deps, vec!["a".to_string(), "5".to_string()]);
        let (row, deps) = new_job(&job(Value::Null, json!(true), Value::Null, json!({"x": 1}))).unwrap();
        assert_eq!((row.priority, row.max_retries, row.deadline_at, deps), (None, 1, None, vec!["x".to_string()]));
        assert!(new_job(&job(json!("high"), json!(3), Value::Null, json!([]))).is_err(), "int('high') raises");
        assert!(new_job(&job(Value::Null, json!(null), Value::Null, json!([]))).is_err(), "int(None) raises");
        assert!(new_job(&job(Value::Null, json!(3), json!([1]), json!([]))).is_err(), "a list cannot be stored");
        assert!(new_job(&job(Value::Null, json!(3), Value::Null, json!(5))).is_err(), "a number is not iterable");
    }
}
