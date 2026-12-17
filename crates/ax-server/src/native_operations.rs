//! `GET /api/operations/thumbnails/status` (routes_telegram.py `thumbnail_index_status`): whether the thumbnail indexer is running, and how
//! far it is. Python reads `db.active_jobs("THUMBNAIL_INDEXER")` on its unfiltered reader; `jobs` has no mode view, so both modes give the
//! same answer, here as in Python. The query is Python's own text, so SQLite returns the same first job when two share a `created_at`.

use ax_db::rusqlite::types::ValueRef;
use hyper::{HeaderMap, Response, StatusCode};
use serde_json::{json, Value};

use crate::auth::json_error;
use crate::native::Native;
use crate::native_mapping::python_json_value;
use crate::optimize::json_response;
use crate::proxy::Body;

const ACTIVE_THUMBNAIL_JOBS: &str = "SELECT * FROM jobs WHERE status IN ('QUEUED','RUNNING','PAUSING','PAUSED','CANCEL_REQUESTED','INTERRUPTED','RECOVERING') \
    AND job_type=? ORDER BY created_at";

/// `int(value or 0)`; `None` where `int()` reads text its own way or fails.
fn count(v: ValueRef<'_>) -> Option<i64> {
    match v {
        ValueRef::Null => Some(0),
        ValueRef::Integer(i) => Some(i),
        // int() truncates; a float past 64 bits is a Python integer Rust would write otherwise
        ValueRef::Real(f) if f.is_finite() && f.abs() < 1e18 => Some(f.trunc() as i64),
        ValueRef::Text([]) => Some(0),
        _ => None,
    }
}

/// `str(value or "")`; `None` for a float (Python's `repr`), bytes or text that is not UTF-8.
fn text(v: ValueRef<'_>) -> Option<String> {
    match v {
        ValueRef::Null | ValueRef::Integer(0) => Some(String::new()),
        ValueRef::Integer(i) => Some(i.to_string()),
        ValueRef::Text(t) => Some(std::str::from_utf8(t).ok()?.to_string()),
        _ => None,
    }
}

fn status(c: &ax_db::rusqlite::Connection) -> ax_db::rusqlite::Result<Option<Value>> {
    let mut stmt = c.prepare(ACTIVE_THUMBNAIL_JOBS)?;
    let idx = |name: &str| stmt.column_index(name);
    let (id, st, completed, total, current, error) = (idx("id")?, idx("status")?, idx("completed")?, idx("total")?, idx("current_item")?, idx("error")?);
    let mut rows = stmt.query(["THUMBNAIL_INDEXER"])?;
    let Some(row) = rows.next()? else {
        return Ok(Some(json!({"running": false, "status": "idle", "id": null, "completed": 0, "total": 0, "current": "", "error": ""})));
    };
    let (Some(id), Some(st), Some(completed), Some(total), Some(current), Some(error)) = (
        python_json_value(row.get_ref(id)?),
        python_json_value(row.get_ref(st)?),
        count(row.get_ref(completed)?),
        count(row.get_ref(total)?),
        text(row.get_ref(current)?),
        text(row.get_ref(error)?),
    ) else {
        return Ok(None);
    };
    Ok(Some(json!({"running": true, "status": st, "id": id, "completed": completed, "total": total, "current": current, "error": error})))
}

impl Native {
    /// GET /api/operations/thumbnails/status
    pub(crate) async fn thumbnail_index_status(&self, request: &HeaderMap) -> Option<Response<Body>> {
        match self.db.read(status).await {
            Ok(Some(v)) => Some(json_response(request, serde_json::to_vec(&v).unwrap_or_default())),
            Ok(None) => None,
            Err(e) => {
                tracing::error!("thumbnail indexer status: {e}");
                Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The jobs could not be read"))
            }
        }
    }
}
