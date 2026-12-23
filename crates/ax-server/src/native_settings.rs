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
//! - `GET /api/settings/experience` (routes_experience.py `experience_settings`)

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
    Experience,
}

/// routes_experience.py `_AX_THEME_PRESETS` and `_OPTIONAL_PAGES` (the menu's order).
const THEME_PRESETS: [&str; 11] =
    ["nord", "nero-gold", "black-essence", "pastel-lavender", "pastel-mint", "minimal-slate", "minimal-sand", "teal-coral", "neon-lime", "golden-noir", "custom"];
const OPTIONAL_PAGES: [&str; 6] = ["/photos", "/performers", "/studios", "/operations", "/transfers", "/ai"];

/// `value not in {'0', 'false', 'False'}`; `None` for a list or an object, which Python cannot look up in a set (its 500).
fn switched_on(v: &Value) -> Option<bool> {
    match v {
        Value::String(s) => Some(!matches!(s.as_str(), "0" | "false" | "False")),
        Value::Array(_) | Value::Object(_) => None,
        _ => Some(true),
    }
}

/// A stored value returned as it is: only what Python's `json` and serde_json write the same way.
fn as_stored(v: Value) -> Option<Value> {
    match &v {
        Value::Null | Value::Bool(_) | Value::String(_) => Some(v),
        Value::Number(n) if n.is_i64() || n.is_u64() => Some(v),
        _ => None,
    }
}

/// `str(value or fallback).strip().lower()`.
fn folded(v: &Value, fallback: &str) -> String {
    py_strip(&str_or(v, fallback)).to_lowercase()
}

/// `_safe_ui_scale`: `int(value)` from 70 to 130, else 100. `None` for what `int()` reads its own way (underscores, other digits) or
/// raises on without a fallback (an infinite float).
fn ui_scale(v: &Value) -> Option<i64> {
    let scale = match v {
        Value::Bool(b) => Some(*b as i64),
        Value::Number(n) => match n.as_i64() {
            Some(i) => Some(i),
            None if n.is_u64() => None, // too large: 100
            None => Some(n.as_f64()?.trunc().clamp(-1e18, 1e18) as i64),
        },
        Value::String(s) => {
            let t = py_strip(s);
            if !t.is_ascii() || t.contains('_') {
                return None;
            }
            let digits = t.strip_prefix(['+', '-']).unwrap_or(t);
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                None // ValueError
            } else {
                Some(t.parse::<i64>().unwrap_or(i64::MAX)) // a longer number is out of range either way
            }
        }
        _ => None, // TypeError
    };
    Some(scale.filter(|s| (70..=130).contains(s)).unwrap_or(100))
}

impl Page {
    pub(crate) fn from_route(route: &str) -> Option<Page> {
        Some(match route {
            "settings_scan_schedule" => Page::ScanSchedule,
            "settings_metadata" => Page::Metadata,
            "settings_folder_preference" => Page::FolderPreference,
            "settings_weblogin" => Page::WebLogin,
            "settings_experience" => Page::Experience,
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
        Page::Experience => {
            let flag = |setting: &mut dyn FnMut(&str, Value) -> Option<Value>, key: &str, default: &str| switched_on(&setting(key, json!(default))?);
            let theme_mode = setting("ax_theme_mode", json!("system"))?;
            let preset = folded(&setting("ax_theme_preset", json!(""))?, "");
            // the aliases name themes that are not presets any more, so they too become "nord"
            let preset = if THEME_PRESETS.contains(&preset.as_str()) { preset } else { "nord".to_string() };
            let density = folded(&setting("ax_grid_density", json!("default"))?, "default");
            let pages = |v: Value| -> Value {
                let have: Vec<String> = str_or(&v, "").split(',').map(|x| py_strip(x).to_string()).collect();
                json!(OPTIONAL_PAGES.iter().filter(|p| have.iter().any(|h| h == *p)).collect::<Vec<_>>())
            };
            let mut s = |k: &str, d: Value| setting(k, d);
            json!({
                "autoplay": flag(&mut s, "ta_autoplay", "1")?,
                "autonext": flag(&mut s, "ta_autonext", "1")?,
                "autonext_mode": as_stored(s("ta_autonext_mode", json!("context"))?)?,
                "theme_mode": if theme_mode == json!("auto-time") { json!("system") } else { as_stored(theme_mode)? },
                "theme_preset": preset,
                "grid_density": if ["compact", "default", "spacious"].contains(&density.as_str()) { density } else { "default".to_string() },
                "ui_scale": ui_scale(&s("ax_ui_scale", json!("100"))?)?,
                "live_seek_preview": flag(&mut s, "ta_live_seek_preview", "1")?,
                "hover_trailers": flag(&mut s, "ta_hover_trailers", "1")?,
                "pages_sfw": pages(s("ta_pages_sfw", json!(""))?),
                "pages_nsfw": pages(s("ta_pages_nsfw", json!(""))?),
                "resume_prompt": flag(&mut s, "ta_resume_prompt", "1")?,
                "partial_cache_prompt": flag(&mut s, "ta_partial_cache_prompt", "0")?,
            })
        }
    })
}

fn one_of(v: String, allowed: &[&str]) -> Option<String> {
    allowed.contains(&v.as_str()).then_some(v)
}

/// The rows `POST /api/settings/experience` (routes_experience.py `save_experience_settings`) stores, as (key, stored text), when the
/// body is one Rust can save exactly as Python would: a JSON object whose every known key holds a valid value. `None` sends it to Python:
/// a body that is not an object, a value Python reads its own way (`str()` of a number, `int()` of a text or a float) or rejects with a 400.
/// Python writes the keys one by one in its set's order and stops at the first bad one, so a body with a bad value is left to it whole.
pub(crate) fn experience_changes(body: &[u8]) -> Option<Vec<(String, String)>> {
    let data: Value = serde_json::from_slice(body).ok()?;
    let data = data.as_object()?;
    let text = |v: &Value| -> Option<String> {
        // Python's `str(v).strip().lower()` for text. Only ASCII letters are lowered: a value with another letter (some lower-case to
        // ASCII ones in Python, like the Kelvin sign) then matches nothing here and goes to Python.
        Some(py_strip(v.as_str()?).to_ascii_lowercase())
    };
    let mut rows = Vec::new();
    for (k, v) in data {
        let (key, value) = match k.as_str() {
            "autoplay" | "autonext" | "live_seek_preview" | "resume_prompt" | "partial_cache_prompt" | "hover_trailers" => {
                (format!("ta_{k}"), if py_truthy(v) { "1" } else { "0" }.to_string())
            }
            "pages_sfw" | "pages_nsfw" => {
                let joined = match v {
                    Value::Array(items) => items.iter().map(|x| x.as_str()).collect::<Option<Vec<_>>>()?.join(","),
                    _ => String::new(),
                };
                let have: Vec<&str> = joined.split(',').map(py_strip).collect();
                let kept: Vec<&str> = OPTIONAL_PAGES.iter().copied().filter(|p| have.contains(p)).collect();
                (format!("ta_{k}"), kept.join(","))
            }
            "theme_mode" => {
                let mode = text(v)?;
                let mode = if mode == "auto-time" { "system".to_string() } else { mode };
                ("ax_theme_mode".to_string(), one_of(mode, &["dark", "light", "system"])?)
            }
            "theme_preset" => {
                // the aliases (routes_experience.py `_AX_THEME_ALIASES`) name themes that are not presets, so Python's 400 for them stays
                ("ax_theme_preset".to_string(), one_of(text(v)?, &THEME_PRESETS)?)
            }
            "grid_density" => ("ax_grid_density".to_string(), one_of(text(v)?, &["compact", "default", "spacious"])?),
            "ui_scale" => {
                let scale = v.as_i64().filter(|s| (70..=130).contains(s))?;
                ("ax_ui_scale".to_string(), scale.to_string())
            }
            "autonext_mode" => ("ta_autonext_mode".to_string(), one_of(v.as_str()?.to_string(), &["context", "collection", "performer", "studio", "recommended"])?),
            _ => continue, // Python leaves other keys alone
        };
        rows.push((key, ax_core::pyjson::dumps(&Value::String(value), true)));
    }
    Some(rows)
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

    /// `POST /api/settings/experience`: the rows are stored through the table's writer, then the page is answered as the GET does.
    pub(crate) async fn settings_experience_save(&self, body: &[u8], request: &HeaderMap) -> Option<Response<Body>> {
        let rows = experience_changes(body)?;
        for (key, text) in rows {
            if let Err(e) = self.writer.settings_row(ax_db::settings_rows::Change::Put { key, text }).await {
                tracing::error!("experience settings: {e}");
                return Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The settings could not be saved"));
            }
        }
        // `None` here (a stored value the page leaves to Python) sends the save to Python, which writes the same rows again and answers
        self.settings_page(Page::Experience, None, request).await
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
    fn experience_like_python() {
        let defaults = json!({
            "autoplay": true, "autonext": true, "autonext_mode": "context", "theme_mode": "system", "theme_preset": "nord",
            "grid_density": "default", "ui_scale": 100, "live_seek_preview": true, "hover_trailers": true, "pages_sfw": [], "pages_nsfw": [],
            "resume_prompt": true, "partial_cache_prompt": false,
        });
        assert_eq!(run(Page::Experience, None, &[]), Some(defaults));
        let v = run(
            Page::Experience,
            None,
            &[
                ("ta_autoplay", json!("False")),
                ("ta_autonext", json!(0)),
                ("ta_partial_cache_prompt", json!("yes")),
                ("ta_autonext_mode", json!(7)),
                ("ax_theme_mode", json!("auto-time")),
                ("ax_theme_preset", json!(" Golden-NOIR ")),
                ("ax_grid_density", json!("SPACIOUS")),
                ("ax_ui_scale", json!(" +120 ")),
                ("ta_pages_sfw", json!("/ai, /photos,/nope,/ai")),
            ],
        )
        .unwrap();
        // 0 (a number) is not "0", so it is on
        assert_eq!((v["autoplay"].clone(), v["autonext"].clone(), v["partial_cache_prompt"].clone()), (json!(false), json!(true), json!(true)));
        assert_eq!(v["autonext_mode"], json!(7));
        assert_eq!(v["theme_mode"], json!("system"));
        assert_eq!(v["theme_preset"], json!("golden-noir"));
        assert_eq!(v["grid_density"], json!("spacious"));
        assert_eq!(v["ui_scale"], json!(120));
        assert_eq!(v["pages_sfw"], json!(["/photos", "/ai"]), "known pages once, in the menu's order");
        let one = |k: &str, val: Value, field: &str| run(Page::Experience, None, &[(k, val)]).map(|v| v[field].clone());
        assert_eq!(one("ax_theme_preset", json!("nobuf-dark"), "theme_preset"), Some(json!("nord")), "an alias of a theme that is gone");
        assert_eq!(one("ax_theme_mode", json!("dark"), "theme_mode"), Some(json!("dark")));
        assert_eq!(one("ax_ui_scale", json!(129.9), "ui_scale"), Some(json!(129)));
        assert_eq!(one("ax_ui_scale", json!(131), "ui_scale"), Some(json!(100)));
        assert_eq!(one("ax_ui_scale", json!("abc"), "ui_scale"), Some(json!(100)));
        assert_eq!(one("ax_ui_scale", json!(true), "ui_scale"), Some(json!(100)));
        assert_eq!(one("ax_ui_scale", json!(null), "ui_scale"), Some(json!(100)));
        assert_eq!(one("ax_ui_scale", json!("99999999999999999999999"), "ui_scale"), Some(json!(100)));
        // what Python reads its own way, or fails on, goes to Python
        assert_eq!(one("ax_ui_scale", json!("1_00"), "ui_scale"), None);
        assert_eq!(one("ax_ui_scale", json!("１００"), "ui_scale"), None);
        assert_eq!(one("ta_autoplay", json!(["0"]), "autoplay"), None);
        assert_eq!(one("ta_autonext_mode", json!(1.5), "autonext_mode"), None);
        assert_eq!(one("ax_theme_mode", json!({"a": 1}), "theme_mode"), None);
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

    #[test]
    fn experience_saves_only_what_python_would_save_the_same_way() {
        let rows = |b: &str| experience_changes(b.as_bytes());
        assert_eq!(rows("{}"), Some(vec![]));
        assert_eq!(rows(r#"{"other": 1}"#), Some(vec![]));
        assert_eq!(rows(r#"{"theme_mode": "auto-time"}"#), Some(vec![("ax_theme_mode".into(), "\"system\"".into())]));
        assert_eq!(rows(r#"{"ui_scale": 70}"#), Some(vec![("ax_ui_scale".into(), "\"70\"".into())]));
        assert_eq!(rows(r#"{"ui_scale": 130}"#), Some(vec![("ax_ui_scale".into(), "\"130\"".into())]));
        assert_eq!(rows(r#"{"autoplay": "0"}"#), Some(vec![("ta_autoplay".into(), "\"1\"".into())]), "bool('0') is True");
        assert_eq!(rows(r#"{"pages_sfw": []}"#), Some(vec![("ta_pages_sfw".into(), "\"\"".into())]));
        assert_eq!(rows(r#"{"pages_sfw": ["/aix", "/photos/x", "x/ai"]}"#), Some(vec![("ta_pages_sfw".into(), "\"\"".into())]), "whole names only");
        for bad in [
            r#"{"ui_scale": 69}"#,
            r#"{"ui_scale": 131}"#,
            r#"{"ui_scale": true}"#,
            r#"{"theme_preset": "solarized-light"}"#,
            r#"{"theme_preset": "blac\u212a-essence"}"#, // the Kelvin sign lower-cases to k in Python
            r#"{"grid_density": null}"#,
            r#"{"autonext_mode": " studio"}"#,
            "[]",
            "",
        ] {
            assert_eq!(rows(bad), None, "{bad}");
        }
    }
}
