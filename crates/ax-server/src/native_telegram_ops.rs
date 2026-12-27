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

/// `automation.CONFIG_KEY`
const AUTOMATION_KEY: &str = "content_automation_config";
/// The qBittorrent login fields: kept in the secrets file, never in the database.
const QBIT_SECRETS: [&str; 3] = ["qbittorrent_username", "qbittorrent_password", "qbittorrent_api_key"];
const OVERSIZED_FILE_POLICIES: [&str; 3] = ["skip", "optimize", "split"];

/// `automation.DEFAULT_CONFIG`, in its order; the two folders come from the backend (`download_path`, `torrent_engine_metadata`).
fn default_config(download_path: &str, engine_dir: &str) -> Map<String, Value> {
    let mut m = Map::new();
    for (k, v) in [
        ("enabled", json!(false)),
        ("rss_url", json!("")),
        ("poll_interval", json!(120)),
        ("max_concurrent_torrents", json!(1)),
        ("torrent_metadata_timeout_minutes", json!(30)),
        ("torrent_stall_timeout_minutes", json!(120)),
        ("only_1080p", json!(true)),
        ("rss_must_contain", json!("1080p")),
        ("rss_must_not_contain", json!("")),
        ("rss_use_regex", json!(false)),
        ("rss_min_size_mb", json!(0)),
        ("rss_max_size_mb", json!(0)),
        ("download_path", json!(download_path)),
        ("torrent_engine_metadata", json!(engine_dir)),
        ("torrent_backend", json!("qbittorrent")),
        ("torrent_listen_port", json!(6881)),
        ("torrent_enable_dht_upnp", json!(false)),
        ("torrent_allow_incoming_peers", json!(false)),
        ("qbittorrent_url", json!("http://127.0.0.1:8080")),
        ("qbittorrent_username", json!("admin")),
        ("qbittorrent_password", json!("")),
        ("qbittorrent_api_key", json!("")),
        ("qbittorrent_auto_start", json!(true)),
        ("qbittorrent_auto_install", json!(true)),
        ("qbittorrent_auto_configure_local_webui", json!(true)),
        ("destination_channel", json!("")),
        ("remove_torrent_after_delivery", json!(true)),
        ("delete_local_after_delivery", json!(true)),
        ("split_upload", json!(false)),
        ("oversized_file_policy", json!("optimize")),
    ] {
        m.insert(k.into(), v);
    }
    m
}

/// `int(v or default)`; `None` for a value `int()` reads its own way (a float, `True`, text).
fn int_or(v: &Value, default: i64) -> Option<i64> {
    if !ax_config::pyfmt::py_truthy(v) {
        return Some(default);
    }
    v.as_i64() // not a float, `true` or text
}

/// `str(v or "").strip()`; `None` for a value `str()` writes its own way.
fn text_or_empty(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(ax_config::pyfmt::py_strip(s).to_string()),
        _ if !ax_config::pyfmt::py_truthy(v) => Some(String::new()),
        _ => None,
    }
}

/// `automation.get_config(db, masked=True)` over the stored value `raw` (`db.setting(CONFIG_KEY, {})`) and the secrets file (`secret`).
/// `None` when Python's own read would write (an old login field or a key it no longer knows is in the stored value: Python cleans it
/// out) or fail (an oversized-file policy it refuses), or when a value is one `int()` or `str()` reads its own way.
pub fn automation_config(raw: &Value, secret: impl Fn(&str) -> Option<Value>, download_path: &str, engine_dir: &str) -> Option<Value> {
    let mut out = default_config(download_path, engine_dir);
    let empty = Map::new();
    let raw = raw.as_object().unwrap_or(&empty);
    if raw.keys().any(|k| QBIT_SECRETS.contains(&k.as_str()) || !out.contains_key(k)) {
        return None;
    }
    for (k, v) in raw {
        out.insert(k.clone(), v.clone());
    }
    let truthy = |out: &Map<String, Value>, k: &str| ax_config::pyfmt::py_truthy(&out[k]);
    let clamp = |v: i64, lo: i64, hi: i64| v.clamp(lo, hi);
    let poll = clamp(int_or(&out["poll_interval"], 120)?, 30, 3600);
    out.insert("poll_interval".into(), json!(poll));
    let max = clamp(int_or(&out["max_concurrent_torrents"], 1)?, 1, 10);
    out.insert("max_concurrent_torrents".into(), json!(max));
    for (key, default) in [("torrent_metadata_timeout_minutes", 30), ("torrent_stall_timeout_minutes", 120)] {
        let v = &out[key];
        let value = match v {
            Value::Null => default,
            Value::Array(_) | Value::Object(_) => default, // int() refuses with TypeError: the default
            _ => v.as_i64()?,
        };
        out.insert(key.into(), json!(clamp(value, 0, 10080)));
    }
    let b = truthy(&out, "only_1080p");
    out.insert("only_1080p".into(), json!(b));
    for key in ["rss_must_contain", "rss_must_not_contain"] {
        let s = text_or_empty(&out[key])?;
        out.insert(key.into(), json!(s));
    }
    let mut lo = clamp(int_or(&out["rss_min_size_mb"], 0)?, 0, 10240);
    let mut hi = clamp(int_or(&out["rss_max_size_mb"], 0)?, 0, 10240);
    if hi != 0 && lo > hi {
        std::mem::swap(&mut lo, &mut hi);
    }
    out.insert("rss_min_size_mb".into(), json!(lo));
    out.insert("rss_max_size_mb".into(), json!(hi));
    let b = truthy(&out, "rss_use_regex");
    out.insert("rss_use_regex".into(), json!(b));
    for key in ["rss_url", "download_path", "torrent_engine_metadata", "destination_channel"] {
        let s = text_or_empty(&out[key])?;
        out.insert(key.into(), json!(s));
    }
    out.insert("torrent_backend".into(), json!("qbittorrent"));
    let port = clamp(int_or(&out["torrent_listen_port"], 6881)?, 0, 65535);
    out.insert("torrent_listen_port".into(), json!(port));
    for key in ["qbittorrent_url", "qbittorrent_username", "qbittorrent_password", "qbittorrent_api_key"] {
        let s = text_or_empty(&out[key])?;
        out.insert(key.into(), json!(s));
    }
    for key in QBIT_SECRETS {
        match secret(key) {
            None => {}
            Some(Value::String(s)) if s.is_empty() => {}
            Some(Value::String(s)) => {
                out.insert(key.into(), json!(ax_config::pyfmt::py_strip(&s)));
            }
            Some(_) => return None, // str() of a number or a list: Python's to write
        }
    }
    for key in ["torrent_enable_dht_upnp", "torrent_allow_incoming_peers", "enabled"] {
        let b = truthy(&out, key);
        out.insert(key.into(), json!(b));
    }
    // normalize_oversized_file_policy(raw.get("oversized_file_policy"), legacy_split_upload=bool(raw.get("split_upload", False)))
    let policy = match raw.get("oversized_file_policy").unwrap_or(&Value::Null) {
        v if !ax_config::pyfmt::py_truthy(v) => {
            let split = raw.get("split_upload").is_some_and(ax_config::pyfmt::py_truthy);
            (if split { "split" } else { "optimize" }).to_string()
        }
        // casefold(), as far as ASCII goes: text beyond it (Python folds "ſ" to "s") is no policy here, and goes to Python below
        Value::String(s) => ax_config::pyfmt::py_strip(s).to_ascii_lowercase(),
        _ => return None,
    };
    if !OVERSIZED_FILE_POLICIES.contains(&policy.as_str()) {
        return None; // Python raises ValueError
    }
    out.insert("split_upload".into(), json!(policy == "split"));
    out.insert("oversized_file_policy".into(), json!(policy));
    for key in ["qbittorrent_auto_start", "qbittorrent_auto_install", "qbittorrent_auto_configure_local_webui"] {
        let b = truthy(&out, key);
        out.insert(key.into(), json!(b));
    }
    out.insert("remove_torrent_after_delivery".into(), json!(true));
    out.insert("delete_local_after_delivery".into(), json!(true));
    // masked: whether each login field is saved, and never the password or key itself
    for key in QBIT_SECRETS {
        let saved = truthy(&out, key);
        out.insert(format!("{key}_saved"), json!(saved));
    }
    for key in ["qbittorrent_password", "qbittorrent_api_key"] {
        if truthy(&out, key) {
            out.insert(key.into(), json!("••••••"));
        }
    }
    Some(Value::Object(out))
}

impl Native {
    /// `automation.DEFAULT_CONFIG`'s two folders, as the backend has them (`None`: an older backend that does not say; Python answers).
    pub(crate) async fn automation_dirs(&self) -> Option<(String, String)> {
        if let Some(d) = self.automation_dirs.lock().unwrap().clone() {
            return Some(d);
        }
        let v = self.proxy.internal_json("/internal/provider-keys").await.ok()?;
        let a = v.get("automation")?;
        let dirs = (a.get("download_path")?.as_str()?.to_string(), a.get("torrent_engine_metadata")?.as_str()?.to_string());
        *self.automation_dirs.lock().unwrap() = Some(dirs.clone());
        Some(dirs)
    }

    /// `GET /api/operations/automation/config` (routes_telegram `automation_config`).
    pub(crate) async fn automation_config(&self, request: &HeaderMap) -> Option<Response<Body>> {
        let stores = self.settings_stores().await?;
        let (download, engine) = self.automation_dirs().await?;
        let read = self
            .db
            .read(move |c| {
                let raw = match ax_db::settings::get_read_only(c, &stores, AUTOMATION_KEY, json!({})) {
                    Ok(Some(raw)) => raw,
                    Ok(None) => return Ok(None),
                    Err(e) => {
                        tracing::warn!("automation config: {e}");
                        return Ok(None); // Python raises the same error, with its own answer
                    }
                };
                let secrets = match stores.secrets.load() {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::warn!("automation config secrets: {e}");
                        return Ok(None); // Python raises the same error, with its own answer
                    }
                };
                Ok(automation_config(&raw, |k| secrets.get(k).filter(|v| !v.is_null()).cloned(), &download, &engine))
            })
            .await;
        match read {
            Ok(Some(v)) => Some(json_response(request, serde_json::to_vec(&v).unwrap_or_default())),
            Ok(None) => None,
            Err(e) => {
                tracing::error!("automation config: {e}");
                Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The automation settings could not be read"))
            }
        }
    }
}
