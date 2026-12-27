//! A transfer's preparation child job (`media_manager/mm_vertical_mover.py`: `_run_metadata_child_job`).
//!
//! A transfer runs the canonical Metadata & Assets phases (inventory first, then metadata and assets) as child jobs of its own. A
//! child left by an earlier run is reused when it completed, or completed with only some videos not ready. It fails the transfer when
//! it ended any other way, and is queued again otherwise. A new child is created with the channels and stages to run. Either way the
//! parent's detail names the child (best effort), the parent shows what it is preparing, and the child is handed to the job manager.
//! The transfer then waits for the child, checking its controls every half second.

use ax_config::pyfmt::{py_json_dumps, py_truthy};
use serde_json::{json, Map, Value};

use crate::mover_scan::PyFault;
use crate::router_delivery::py_str;
use crate::transfer_rules::{preparation_gap_note, preparation_only_incomplete};

/// The child job's kind.
pub const CHILD_KIND: &str = "METADATA_CHANNEL_PIPELINE";

/// What a preparation child asks of the app.
pub trait ChildJobHost {
    /// `db.get_job(id)`: the row, or `None`.
    fn get_job(&self, id: &str) -> Result<Option<Value>, PyFault>;
    /// `db.create_job(kind, target, "", False, detail=detail)`: the new job's id.
    fn create_job(&self, kind: &str, target: &str, detail: &str) -> Result<String, PyFault>;
    /// `db.update_job(id, detail=detail)`
    fn set_job_detail(&self, id: &str, detail: &str) -> Result<(), PyFault>;
    /// `db.update_job(id, current_operation=text)`
    fn set_job_operation(&self, id: &str, text: &str) -> Result<(), PyFault>;
    /// `db.log(text, level, event=event, job_id=parent)`
    fn log(&self, text: &str, level: &str, event: &str);
    /// Whether there is a job manager (and its loop) to hand jobs to.
    fn has_manager(&self) -> bool;
    /// `manager_loop.call_soon_threadsafe(manager.submit, id)`
    fn submit(&self, id: &str);
    /// `await transfer_control_checkpoint()`: waits while paused; fails when the job is stopped.
    fn checkpoint(&self) -> Result<(), PyFault>;
    /// `await asyncio.sleep(seconds)`
    fn sleep(&self, seconds: f64);
}

/// What the preparation is for.
pub struct ChildJobRequest<'a> {
    /// The transfer's own job id, as Python's value (`None` reads `"None"`).
    pub parent_job_id: &'a Value,
    pub channel_ids: &'a [Value],
    pub stages: &'a [String],
    pub label: &'a str,
    /// The child an earlier run made (any truthy value).
    pub existing_job_id: &'a Value,
}

fn fault((class, text): (String, String)) -> PyFault {
    PyFault { class, text, seconds: 0 }
}

fn runtime(text: String) -> PyFault {
    PyFault { class: "RuntimeError".into(), text, seconds: 0 }
}

/// `str(row.get("status") or "")`
fn status_of(row: &Value) -> String {
    row.get("status").filter(|s| py_truthy(s)).map(py_str).unwrap_or_default()
}

fn ended(id: &str, status: &str) -> PyFault {
    runtime(format!("Metadata & Assets preparation child job {id} ended {status}. Open that child job in Operations for the detailed error."))
}

/// Names the child in the parent's detail (`preparation_jobs.inventory` or `.metadata_assets`); any failure is ignored, as Python's
/// `try/except Exception: pass` does.
fn note_child<H: ChildJobHost>(host: &H, parent: &str, stages: &[String], id: &str) {
    let note = || -> Option<()> {
        // A missing parent reads as an empty row, whose detail is `{}`.
        let row = host.get_job(parent).ok()?.unwrap_or(json!({}));
        let mut detail = match row.get("detail").filter(|d| py_truthy(d)) {
            None => json!({}),
            Some(Value::String(s)) => serde_json::from_str(s).ok()?,
            Some(_) => return None,
        };
        let Value::Object(prep) = detail.as_object_mut()?.entry("preparation_jobs").or_insert_with(|| Value::Object(Map::new())) else { return None };
        let key = if stages.iter().any(|s| s == "inventory") { "inventory" } else { "metadata_assets" };
        prep.insert(key.into(), json!(id));
        host.set_job_detail(parent, &py_json_dumps(&detail)).ok()
    };
    let _ = note();
}

/// `_run_metadata_child_job(db, manager, manager_loop, *, parent_job_id, channel_ids, stages, label, existing_job_id=None)`: the
/// child's id once it finished well, `None` when there is nothing to prepare.
pub fn run_metadata_child_job<H: ChildJobHost>(host: &H, r: &ChildJobRequest<'_>) -> Result<Option<String>, PyFault> {
    if r.channel_ids.is_empty() {
        return Ok(None);
    }
    let parent = py_str(r.parent_job_id);
    let id = if py_truthy(r.existing_job_id) {
        let id = py_str(r.existing_job_id);
        let row = host.get_job(&id)?.filter(py_truthy).unwrap_or(json!({}));
        let status = status_of(&row);
        if status == "COMPLETED" {
            return Ok(Some(id));
        }
        if status == "COMPLETED_WITH_ERRORS" && preparation_only_incomplete(&row).map_err(fault)? {
            return Ok(Some(id));
        }
        if matches!(status.as_str(), "FAILED" | "CANCELLED" | "COMPLETED_WITH_ERRORS") {
            return Err(ended(&id, &status));
        }
        if !host.has_manager() {
            return Err(runtime("Telegram Transfer Manager cannot resume Metadata & Assets preparation".into()));
        }
        host.submit(&id);
        id
    } else {
        let ids: Vec<String> = r.channel_ids.iter().map(py_str).collect();
        let detail = json!({
            "channel_ids": ids, "stages": r.stages, "limit": 0, "unbounded": true,
            "parent_transfer_job_id": if py_truthy(r.parent_job_id) { parent.clone() } else { String::new() },
            "transfer_preparation": true, "preparation_label": r.label,
        });
        host.create_job(CHILD_KIND, &ids.join(","), &py_json_dumps(&detail))?
    };
    note_child(host, &parent, r.stages, &id);
    host.set_job_operation(&parent, &format!("Preparing · {}", r.label))?;
    host.log(
        &format!("Telegram Transfer Manager: {} child Metadata & Assets job {id} queued for parent {parent}", r.label),
        "INFO",
        "telegram_transfer.preparation_queued",
    );
    if !host.has_manager() {
        return Err(runtime("Telegram Transfer Manager cannot schedule Metadata & Assets preparation".into()));
    }
    // A resumed child is handed over a second time here, as Python does.
    host.submit(&id);
    loop {
        host.checkpoint()?;
        let row = host.get_job(&id)?.filter(py_truthy).unwrap_or(json!({}));
        let status = status_of(&row);
        if matches!(status.as_str(), "COMPLETED" | "COMPLETED_WITH_ERRORS" | "FAILED" | "CANCELLED") {
            if status == "COMPLETED_WITH_ERRORS" && preparation_only_incomplete(&row).map_err(fault)? {
                host.log(
                    &format!("Telegram Transfer Manager: {} child job {id} finished with {}; continuing the transfer", r.label, preparation_gap_note(&row)),
                    "WARN",
                    "telegram_transfer.preparation_incomplete",
                );
            } else if status != "COMPLETED" {
                return Err(ended(&id, &status));
            }
            host.set_job_operation(&parent, &format!("Preparation complete · {}", r.label))?;
            host.log(
                &format!("Telegram Transfer Manager: {} Metadata & Assets child job {id} completed", r.label),
                "SUCCESS",
                "telegram_transfer.preparation_completed",
            );
            return Ok(Some(id));
        }
        host.sleep(0.5);
    }
}
