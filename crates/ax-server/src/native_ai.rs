//! The assistant's notebook pages, read by the front door with `ax-ai` (Phase 1 of docs/rust-migration-plan.md).
//!
//! Only reads, and only when nothing has to be repaired: Python's `active_investigation()` creates the first investigation, or picks
//! one when the stored choice is gone, and writes that down. Those cases (and any value that is not a plain id) go to Python, which
//! still owns these tables while its assistant writes to them.

use ax_db::rusqlite::Connection;
use hyper::{HeaderMap, Response, StatusCode};
use serde_json::{json, Map, Value};

use crate::auth::json_error;
use crate::native::Native;
use crate::optimize::json_response;
use crate::proxy::Body;

/// The active investigation when it can be found without writing anything.
fn active_without_repair(c: &Connection) -> Option<Map<String, Value>> {
    use ax_db::rusqlite::OptionalExtension;
    // settings hold JSON text (`db.set_setting` writes json.dumps of the value)
    // each content mode has its own active investigation (`ai_persistence.active_key`)
    let key = ax_ai::settings::active_investigation_key(ax_ai::settings::content_mode(c));
    let text: String = c.query_row("SELECT value FROM settings WHERE key=?", [key], |r| r.get(0)).optional().ok()??;
    let raw: Value = serde_json::from_str(&text).ok()?;
    let id = match &raw {
        Value::Number(n) => n.as_i64()?,
        Value::String(s) => ax_config::pyfmt::py_int_str(s).ok()?,
        _ => return None,
    };
    if id == 0 {
        return None;
    }
    ax_ai::persistence::get_investigation(c, Some(id)).ok()?
}

/// Never called: every read below names its investigation, so nothing is created.
fn no_clock() -> String {
    String::new()
}

impl Native {
    /// `GET /api/ai/history`: the active investigation with its last 200 messages, 100 observations and 50 pieces of evidence.
    pub(crate) async fn ai_history(&self, request: &HeaderMap) -> Option<Response<Body>> {
        let read = self.db.read(|c| {
            let Some(active) = active_without_repair(c) else { return Ok(None) };
            let id = active.get("id").and_then(Value::as_i64);
            let answer = (|| -> Result<Value, ax_config::ConfigError> {
                Ok(json!({
                    "investigation": active,
                    "messages": ax_ai::persistence::list_chat_messages(c, &no_clock, 200, id)?,
                    "observations": ax_ai::persistence::list_observations(c, &no_clock, 100, id)?,
                    "evidence": ax_ai::persistence::list_evidence_history(c, &no_clock, id, 50)?,
                }))
            })();
            Ok(answer.ok())
        });
        self.ai_answer(read.await, request, "ai history")
    }

    /// `GET /api/ai/investigations`: the active id and the 50 most recently changed investigations.
    pub(crate) async fn ai_investigations(&self, request: &HeaderMap) -> Option<Response<Body>> {
        let read = self.db.read(|c| {
            let Some(active) = active_without_repair(c) else { return Ok(None) };
            Ok(ax_ai::persistence::list_investigations(c, 50)
                .ok()
                .map(|list| json!({"active_id": active.get("id").cloned().unwrap_or(Value::Null), "investigations": list})))
        });
        self.ai_answer(read.await, request, "ai investigations")
    }

    fn ai_answer(&self, read: Result<Option<Value>, ax_db::DbError>, request: &HeaderMap, what: &str) -> Option<Response<Body>> {
        match read {
            Ok(Some(v)) => Some(json_response(request, serde_json::to_vec(&v).unwrap_or_default())),
            Ok(None) => None, // Python repairs the selection first
            Err(e) => {
                tracing::error!("{what}: {e}");
                Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The assistant's notebook could not be read"))
            }
        }
    }
}
