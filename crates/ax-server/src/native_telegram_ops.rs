//! Telegram family routes answered by the front door (Phase 4 step 6):
//! - `GET /api/operations/workflows` (routes_telegram `operations_workflows`): the fixed workflow registry (`core/workflows.py`).
//! - `GET /api/media/caption-sync?media_id=` (routes_media `media_caption_sync_state`): the last Telegram caption sync of a video.
//!   Another mode's video is `Not found`, as Python's guard answers it. Python creates the table on its first read, so without the
//!   table (or with a spelling of the id `int()` reads its own way, or a value Python would print its own way) Python answers.

use ax_db::content_guard::{item_hidden, Item};
use hyper::{HeaderMap, Response, StatusCode};
use serde_json::{json, Map, Value};

use crate::auth::json_error;
use crate::native::{query_params, Native};
use crate::native_mapping::{plain_int, python_json_value};
use crate::optimize::json_response;
use crate::proxy::Body;

/// `WORKFLOWS`: (id, label, stages, operator module, notes).
const WORKFLOWS: [(&str, &str, &[&str], &str, &str); 6] = [
    (
        "telegram_transfer",
        "Telegram Transfer",
        &["inventory", "duplicate_check", "cleanup_check", "metadata", "entities", "snapshots", "classify", "deliver", "verify", "record_state"],
        "Telegram Transfer Manager",
        "",
    ),
    (
        "local_upload",
        "Local Upload",
        &["validate", "inventory", "metadata", "entities", "snapshots", "classify", "deliver", "verify", "record_state", "cleanup"],
        "Telegram Transfer Manager",
        "Compatibility workflow; UI is unified under Telegram Transfer.",
    ),
    (
        "telegram_migration",
        "Telegram Migration",
        &["inventory", "duplicate_check", "cleanup_check", "metadata", "entities", "snapshots", "classify", "deliver", "verify", "record_state"],
        "Telegram Transfer Manager",
        "",
    ),
    (
        "content_automation",
        "Content Automation",
        &[
            "discover",
            "torrent_verify",
            "inventory",
            "metadata_match",
            "performer_data",
            "channel_data",
            "snapshots",
            "db_commit",
            "content_plan",
            "telegram_transfer",
            "verify",
            "torrent_remove",
            "source_delete",
        ],
        "Content Automation",
        "Torrent acquisition is preparation-first; Metadata & Assets commits reusable state before Telegram Transfer Manager delivery.",
    ),
    (
        "metadata_assets",
        "Metadata & Assets",
        &["inventory", "metadata", "performers", "channel_data", "snapshots"],
        "Metadata & Assets Manager",
        "",
    ),
    ("backup_restore", "Backup & Restore", &["snapshot", "backup", "verify", "cleanup"], "Backup & Restore", ""),
];

/// `workflow_snapshot()`
pub fn workflow_snapshot() -> Value {
    let mut out = Map::new();
    for (id, label, stages, module, notes) in WORKFLOWS {
        out.insert(id.into(), json!({"label": label, "stages": stages, "operator_module": module, "notes": notes}));
    }
    Value::Object(out)
}

const CAPTION_SYNC: &str = "SELECT media_id,source_channel,source_message_id,status,caption_text,last_error,attempts,last_attempt_at,synced_at \
                            FROM main.telegram_caption_sync WHERE media_id=?";

/// What the caption sync read found.
enum Found {
    Hidden,
    State(Value),
    /// Python's to answer (no table yet, or a value it would print its own way).
    Python,
}

impl Native {
    pub(crate) async fn operations_workflows(&self, request: &HeaderMap) -> Option<Response<Body>> {
        let body = json!({"ok": true, "workflows": workflow_snapshot()});
        Some(json_response(request, serde_json::to_vec(&body).unwrap_or_default()))
    }

    pub(crate) async fn caption_sync_state(&self, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        let params = query_params(query)?;
        // `int(request.query_params.get("media_id") or 0)`: an empty or missing id is 0; other spellings are Python's
        let raw = params.get("media_id").map(String::as_str).unwrap_or("");
        let media_id = if raw.is_empty() { 0 } else { plain_int(raw)? };
        if media_id == 0 {
            return Some(json_error(StatusCode::BAD_REQUEST, "media_id is required"));
        }
        let read = self
            .db
            .read(move |c| {
                if item_hidden(c, &Item::Media(media_id))? {
                    return Ok(Found::Hidden);
                }
                let table: Option<i64> =
                    ax_db::rusqlite::OptionalExtension::optional(
                        c.query_row("SELECT 1 FROM main.sqlite_master WHERE type='table' AND name='telegram_caption_sync'", [], |r| r.get(0)),
                    )?;
                if table.is_none() {
                    return Ok(Found::Python);
                }
                let mut stmt = c.prepare(CAPTION_SYNC)?;
                let names: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
                let mut rows = stmt.query([media_id])?;
                let Some(row) = rows.next()? else { return Ok(Found::State(Value::Null)) };
                let mut m = Map::new();
                for (i, name) in names.iter().enumerate() {
                    let Some(v) = python_json_value(row.get_ref(i)?) else { return Ok(Found::Python) };
                    m.insert(name.clone(), v);
                }
                Ok(Found::State(Value::Object(m)))
            })
            .await;
        match read {
            Ok(Found::Hidden) => Some(json_error(StatusCode::NOT_FOUND, "Not found")),
            Ok(Found::State(state)) => Some(json_response(request, serde_json::to_vec(&json!({ "state": state })).unwrap_or_default())),
            Ok(Found::Python) => None,
            Err(e) => {
                tracing::error!("caption sync state: {e}");
                Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The caption sync state could not be read"))
            }
        }
    }
}
