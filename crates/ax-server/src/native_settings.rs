//! Settings pages read by the front door (Phase 2 of docs/rust-migration-plan.md): the four GET routes that only read settings.
//!
//! Python writes the `settings` table from everywhere, so these routes only read. `ax_db::settings::get_read_only` answers `None`
//! whenever Python's `db.setting` would write something on the way (an old secret row moved to the vault, the old provider-keys file
//! moved, a clear-text secrets file sealed); the request then goes to Python, which does that and answers. A value Python would fail
//! on (a provider key that is not text) also goes to Python, so its error is the one shown.
//!
//! The pages and their Python sources:
//! - `GET /api/settings/scan-schedule` (routes_playback_compat.py `get_scan_schedule`)
//! - `GET /api/settings/metadata` (routes_settings.py `get_metadata_settings`)
//! - `GET /api/settings/folder-preference` (routes_telegram.py `get_folder_preference`; an unknown key's 400 stays with Python)
//! - `GET /api/settings/weblogin` (routes_settings.py `get_weblogin`)

use std::path::PathBuf;
use std::sync::Arc;

use ax_config::pyfmt::{py_strip, py_truthy};
use hyper::{HeaderMap, Response, StatusCode};
use serde_json::{json, Value};

use crate::auth::json_error;
use crate::native::Native;
use crate::optimize::json_response;
use crate::proxy::Body;

/// `core/auth.py` `SETUP_COMPLETE_FLAG`.
const SETUP_COMPLETE_FLAG: &str = "web_login_setup_complete_v28_9";

/// The keys `/api/settings/folder-preference` accepts (routes_telegram.py `_folder_preference_keys`).
const FOLDER_PREFERENCE_KEYS: [&str; 1] = ["transfer_source"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Page {
    ScanSchedule,
    Metadata,
    FolderPreference,
    WebLogin,
}

impl Page {
    pub(crate) fn from_route(route: &str) -> Option<Page> {
        Some(match route {
            "settings_scan_schedule" => Page::ScanSchedule,
            "settings_metadata" => Page::Metadata,
            "settings_folder_preference" => Page::FolderPreference,
            "settings_weblogin" => Page::WebLogin,
            _ => return None,
        })
    }
}

/// Python's `str(value or fallback)`.
fn str_or(v: &Value, fallback: &str) -> String {
    if py_truthy(v) {
        ax_db::settings::py_str(v)
    } else {
        fallback.to_string()
    }
}

/// routes_settings.py `mask`: the first and last four characters of a long key, else `set` or nothing.
fn mask(k: &str) -> String {
    let chars: Vec<char> = k.chars().collect();
    if chars.len() > 8 {
        let head: String = chars[..4].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}…{tail}")
    } else if k.is_empty() {
        String::new()
    } else {
        "set".into()
    }
}

/// `setting(key) or ""` for a provider key: `None` when it is not text (Python's `mask` would fail on it) or must go to Python.
fn key_text(v: Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s),
        other if !py_truthy(&other) => Some(String::new()),
        _ => None,
    }
}

/// The page's answer, or `None` for Python. `setting(key, default)` is `db.setting` without writes (`None`: Python must answer).
pub(crate) fn answer(page: Page, query: Option<&str>, mut setting: impl FnMut(&str, Value) -> Option<Value>) -> Option<Value> {
    Some(match page {
        Page::ScanSchedule => json!({
            "enabled": str_or(&setting("metadata_scan_window_enabled", json!("0"))?, "0") == "1",
            "start": str_or(&setting("metadata_scan_window_start", json!("01:00"))?, "01:00"),
            "end": str_or(&setting("metadata_scan_window_end", json!("07:00"))?, "07:00"),
        }),
        Page::Metadata => {
            let stash = key_text(setting("stashdb_api_key", Value::Null)?)?;
            let mut tpdb = key_text(setting("tpdb_api_token", Value::Null)?)?;
            if tpdb.is_empty() {
                tpdb = key_text(setting("tpdb_token", Value::Null)?)?;
            }
            json!({
                "stashdb_api_key": mask(&stash), "stashdb_configured": !stash.is_empty(),
                "tpdb_token": mask(&tpdb), "tpdb_configured": !tpdb.is_empty(),
            })
        }
        Page::FolderPreference => {
            let params = crate::native::query_params(query)?;
            let key = py_strip(params.get("key").map(String::as_str).unwrap_or("")).to_string();
            if !FOLDER_PREFERENCE_KEYS.contains(&key.as_str()) {
                return None; // Python's 400
            }
            let path = str_or(&setting(&format!("ax_folder_pref_{key}"), json!(""))?, "");
            json!({"ok": true, "key": key, "path": path})
        }
        Page::WebLogin => {
            // Python returns the stored value as it is; only text is passed on here, so the JSON is the same.
            let username = match setting("web_username", json!("admin"))? {
                v @ Value::String(_) => v,
                _ => return None,
            };
            let setup = setting(SETUP_COMPLETE_FLAG, Value::Null)?;
            let required = setting("app_login_required", json!("1"))?;
            json!({
                "username": username,
                "default_login": py_strip(&str_or(&setup, "")).is_empty(),
                "login_required": str_or(&required, "1") != "0",
            })
        }
    })
}

impl Native {
    /// Where the sealed settings live, asked of the backend once.
    pub(crate) async fn settings_stores(&self) -> Option<Arc<ax_db::settings::Stores>> {
        if let Some(s) = self.settings_stores.lock().unwrap().clone() {
            return Some(s);
        }
        let v = self.proxy.internal_json("/internal/provider-keys").await.ok()?;
        let vault = v.get("vault")?;
        let path = |k: &str| vault.get(k)?.as_str().filter(|s| !s.is_empty()).map(PathBuf::from);
        let files = vault.get("encrypted_user_files")?.as_array()?.iter().map(|f| f.as_str().map(PathBuf::from)).collect::<Option<Vec<_>>>()?;
        let stores = Arc::new(ax_db::settings::Stores {
            secrets: ax_config::secrets::SecretsStore::new(
                ax_core::vault::Vault { secret: ax_core::vault::secret_from_env(), key_dir: path("key_dir")?, encrypted_user_files: files },
                path("secrets_path")?,
            ),
            provider_keys: path("metadata_keys_path")?,
        });
        *self.settings_stores.lock().unwrap() = Some(stores.clone());
        Some(stores)
    }

    /// `None`: Python answers this request.
    pub(crate) async fn settings_page(&self, page: Page, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        let stores = self.settings_stores().await?;
        let query = query.map(str::to_string);
        let read = self
            .db
            .read(move |c| {
                Ok(answer(page, query.as_deref(), |key, default| match ax_db::settings::get_read_only(c, &stores, key, default) {
                    Ok(v) => v,
                    Err(e) => {
                        // Python raises the same error; let it answer with its page.
                        tracing::warn!("setting {key}: {e}");
                        None
                    }
                }))
            })
            .await;
        match read {
            Ok(Some(v)) => Some(json_response(request, serde_json::to_vec(&v).unwrap_or_default())),
            Ok(None) => None,
            Err(e) => {
                tracing::error!("settings page: {e}");
                Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The settings could not be read"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn run(page: Page, query: Option<&str>, stored: &[(&str, Value)]) -> Option<Value> {
        let map: HashMap<&str, Value> = stored.iter().cloned().collect();
        answer(page, query, |k, default| Some(map.get(k).cloned().unwrap_or(default)))
    }

    #[test]
    fn scan_schedule_follows_python_truthiness() {
        assert_eq!(run(Page::ScanSchedule, None, &[]), Some(json!({"enabled": false, "start": "01:00", "end": "07:00"})));
        let v = run(
            Page::ScanSchedule,
            None,
            &[("metadata_scan_window_enabled", json!(1)), ("metadata_scan_window_start", json!("")), ("metadata_scan_window_end", json!("05:30"))],
        );
        assert_eq!(v, Some(json!({"enabled": true, "start": "01:00", "end": "05:30"})));
        // str(True) is "True", not "1"
        assert_eq!(run(Page::ScanSchedule, None, &[("metadata_scan_window_enabled", json!(true))]).unwrap()["enabled"], json!(false));
    }

    #[test]
    fn metadata_masks_by_characters() {
        let v = run(Page::Metadata, None, &[("stashdb_api_key", json!("abcdéfghijk")), ("tpdb_token", json!("short"))]).unwrap();
        assert_eq!(v, json!({"stashdb_api_key": "abcd…hijk", "stashdb_configured": true, "tpdb_token": "set", "tpdb_configured": true}));
        assert_eq!(
            serde_json::to_string(&run(Page::Metadata, None, &[]).unwrap()).unwrap(),
            r#"{"stashdb_api_key":"","stashdb_configured":false,"tpdb_token":"","tpdb_configured":false}"#
        );
        // the new name wins over the old one
        assert_eq!(run(Page::Metadata, None, &[("tpdb_api_token", json!("123456789")), ("tpdb_token", json!("x"))]).unwrap()["tpdb_token"], json!("1234…6789"));
        // exactly eight characters is not masked
        assert_eq!(run(Page::Metadata, None, &[("stashdb_api_key", json!("12345678"))]).unwrap()["stashdb_api_key"], json!("set"));
        // len() of a number fails in Python: its error page, not ours
        assert_eq!(run(Page::Metadata, None, &[("stashdb_api_key", json!(12345))]), None);
        assert_eq!(run(Page::Metadata, None, &[("stashdb_api_key", json!(0))]).unwrap()["stashdb_configured"], json!(false));
    }

    #[test]
    fn folder_preference_only_known_keys() {
        assert_eq!(
            run(Page::FolderPreference, Some("key=+transfer_source%20"), &[("ax_folder_pref_transfer_source", json!("D:\\in"))]),
            Some(json!({"ok": true, "key": "transfer_source", "path": "D:\\in"}))
        );
        assert_eq!(run(Page::FolderPreference, Some("key=transfer_source"), &[]).unwrap()["path"], json!(""));
        assert_eq!(run(Page::FolderPreference, Some("key=other"), &[]), None);
        assert_eq!(run(Page::FolderPreference, None, &[]), None);
        assert_eq!(run(Page::FolderPreference, Some("key=transfer_source&key=transfer_source"), &[]), None);
    }

    #[test]
    fn weblogin_flags() {
        assert_eq!(run(Page::WebLogin, None, &[]), Some(json!({"username": "admin", "default_login": true, "login_required": true})));
        let v = run(
            Page::WebLogin,
            None,
            &[("web_username", json!("me")), (SETUP_COMPLETE_FLAG, json!("2026-01-01T00:00:00")), ("app_login_required", json!("0"))],
        );
        assert_eq!(v, Some(json!({"username": "me", "default_login": false, "login_required": false})));
        assert_eq!(run(Page::WebLogin, None, &[(SETUP_COMPLETE_FLAG, json!("  "))]).unwrap()["default_login"], json!(true));
        assert_eq!(run(Page::WebLogin, None, &[("app_login_required", json!(0))]).unwrap()["login_required"], json!(true));
        assert_eq!(run(Page::WebLogin, None, &[("web_username", json!(7))]), None);
    }

    #[test]
    fn any_python_only_read_hands_over() {
        for page in [Page::ScanSchedule, Page::Metadata, Page::WebLogin] {
            assert_eq!(answer(page, None, |_, _| None), None);
        }
        assert_eq!(answer(Page::FolderPreference, Some("key=transfer_source"), |_, _| None), None);
    }
}
