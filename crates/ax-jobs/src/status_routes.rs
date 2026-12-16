//! `GET /api/status` (`status_payload` in `web/routes.py`): the one status body the dashboard polls, with the jobs of the open content
//! mode only, and in SFW none of the free text that can carry an adult file or channel name. Like the rest of Phase 3 this is a library
//! the app does not serve yet; what it reads from the database, the job manager and Telegram is behind [`StatusHost`].
//!
//! Recorded from the real route over a real database by `tools/parity/gen_status_vectors.py` and replayed by `tests/status.rs`: the exact
//! body text, and the calls made in order.

use crate::job_mode::{modes_of, other_summary, split_by_mode, Jobs};
use crate::job_routes::{py_float, stage_view};
use crate::manager_policy::{py_int, py_json_dumps_sorted_compact, py_str, truthy};
use crate::recovery::JOB_NAMES;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// What the status needs. Each method is one Python call, made in the order Python makes them.
pub trait StatusHost {
    /// `content_mode.get_mode(db)`.
    fn content_mode(&mut self) -> String;
    /// `COALESCE(content_rating, 'nsfw')` of the channels among these ids.
    fn channel_ratings(&mut self, ids: &[String]) -> HashMap<String, String>;
    /// `db.job_dashboard_snapshot()`: the active jobs by `created_at`, and the last finished job of each type.
    fn job_dashboard_snapshot(&mut self) -> (Jobs, Value);
    /// `jobs.watchdogs.snapshot()`; `None` when the manager has no watchdogs.
    fn watchdogs(&mut self) -> Option<Value>;
    /// `governor.status()`; `Err` when it raises.
    fn governor_status(&mut self) -> Result<Value, String>;
    /// `telegram_registry.recent_channel_scan_diagnostics(db, limit=12)`.
    fn channel_scans(&mut self) -> Vec<Value>;
    fn dashboard_stats(&mut self) -> Value;
    /// `telegram.performance_status()`; `None` when the client has none.
    fn telegram_performance(&mut self) -> Option<Value>;
    fn job_dependencies(&mut self, job_id: &Value) -> Value;
    /// The playback row the Active Jobs list starts with while a video is open, `None` otherwise. The host builds it from the playback
    /// engine, and in SFW leaves its title blank: switching to SFW does not close an open video.
    fn playback_row(&mut self, sfw: bool) -> Option<Value>;
    /// `diagnostics.recent_structured_events(150)`.
    fn recent_structured_events(&mut self) -> Vec<Value>;
    /// `change_tracking.versions(db)`, after `ensure`.
    fn data_versions(&mut self) -> Value;
    /// `content_automation.list_status(db, active_jobs=...)`.
    fn content_automation(&mut self, active_jobs: &[Map<String, Value>]) -> Value;
    fn resource_registry(&mut self) -> Value;
    /// `jobs.orchestration_snapshot()`; `None` when the manager has none.
    fn orchestration(&mut self) -> Option<Value>;
    fn resource_lease_snapshot(&mut self) -> Value;
    /// `jobs.execution_lane_capacities()`; `None` when the manager has none.
    fn execution_lane_capacities(&mut self) -> Option<Value>;
    /// `jobs.background_priority.status()`; `None` when the manager has no background lane.
    fn background_priority(&mut self) -> Option<Value>;
    /// The page enricher's queue lengths and `snapshot_pending()`: (catalogue, snapshot, metadata); `None` when it is not running.
    fn enricher(&mut self) -> Option<(usize, Value, usize)>;
    fn telethon_available(&mut self) -> bool;
    fn telegram_connected(&mut self) -> Value;
    fn telegram_status_text(&mut self) -> Value;
    fn paused(&mut self) -> bool;
    fn app_version(&mut self) -> String;
}

/// The text of a job that can name a file or a channel; blanked in SFW.
const JOB_TEXT: [&str; 6] = ["current_item", "current_operation", "error", "detail", "source_channel", "destination_channel"];

/// The statuses of a job that counts as the one going now.
const CURRENT: [&str; 4] = ["RUNNING", "PAUSING", "PAUSED", "CANCEL_REQUESTED"];

/// Python raised: the route answers 500.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerError;

pub(crate) type R<T> = Result<T, ServerError>;

/// `GET /api/status`: the body text, `json.dumps(..., sort_keys=True, separators=(",", ":"))` as Python sends it.
pub fn status(host: &mut dyn StatusHost) -> R<String> {
    status_payload(host).map(|out| py_json_dumps_sorted_compact(&out))
}

/// `status_payload`: the status, keys in Python's order, with the free text blanked in SFW.
pub fn status_payload(host: &mut dyn StatusHost) -> R<Value> {
    let mut out = status_raw(host)?;
    if host.content_mode() != "sfw" {
        return Ok(out);
    }
    let blank =
        |o: &Map<String, Value>| -> Value { Value::Object(o.iter().map(|(k, v)| (k.clone(), if JOB_TEXT.contains(&k.as_str()) { json!("") } else { v.clone() })).collect()) };
    if let Some(Value::Object(current)) = out.get("current_job") {
        out["current_job"] = blank(current);
    }
    if let Some(Value::Object(last)) = out.get("last_jobs") {
        let last: Map<String, Value> = last.iter().map(|(k, v)| (k.clone(), if let Value::Object(o) = v { blank(o) } else { v.clone() })).collect();
        out["last_jobs"] = Value::Object(last);
    }
    // the other mode's rows are already gone; the operations a task's children report can name a file
    if let Some(rows) = out.get_mut("watchdogs").and_then(|w| w.get_mut("jobs")).and_then(Value::as_array_mut) {
        for meta in rows.iter_mut().filter_map(|r| r.get_mut("metadata")).filter_map(Value::as_object_mut) {
            if let Some(ops) = meta.get_mut("active_child_operations") {
                *ops = json!([]);
            }
        }
    }
    out["events"] = json!([]);
    out["channel_scans"] = json!([]);
    if let Some(ca) = out.get_mut("content_automation").and_then(Value::as_object_mut) {
        ca.insert("items".into(), json!([]));
    }
    Ok(out)
}

/// `_jobs_of_this_mode`: (the jobs of the open mode, the other mode's).
pub(crate) fn jobs_of_this_mode(host: &mut dyn StatusHost, rows: Jobs) -> (Jobs, Jobs) {
    let mode = host.content_mode();
    let modes = modes_of(&rows, |ids| host.channel_ratings(ids));
    split_by_mode(rows, &modes, &mode)
}

fn object(v: Option<Value>) -> Value {
    v.unwrap_or_else(|| json!({}))
}

/// `x.get(key)` on what Python requires to be a dict: anything else raises.
fn get<'a>(v: &'a Value, key: &str) -> R<Option<&'a Value>> {
    v.as_object().map(|o| o.get(key)).ok_or(ServerError)
}

fn status_raw(host: &mut dyn StatusHost) -> R<Value> {
    let (active, last_jobs) = host.job_dashboard_snapshot();
    let (active, other_mode) = jobs_of_this_mode(host, active);
    let mut watchdogs = object(host.watchdogs());
    if !other_mode.is_empty() {
        if let Some(Value::Array(rows)) = watchdogs.get("jobs") {
            let hidden: Vec<String> = other_mode.iter().map(|j| py_str(j.get("id").unwrap_or(&Value::Null))).collect();
            let mut kept = Vec::new();
            for w in rows {
                if !hidden.contains(&py_str(get(w, "name")?.unwrap_or(&Value::Null))) {
                    kept.push(w.clone());
                }
            }
            watchdogs["jobs"] = Value::Array(kept);
        }
    }
    let current_job = active.iter().find(|j| matches!(j.get("status"), Some(Value::String(s)) if CURRENT.contains(&s.as_str()))).cloned();
    let governor = host.governor_status().map_err(|_| ServerError)?;
    let mut channel_scans = host.channel_scans();
    let flood_by_channel = match &governor {
        Value::Object(g) => g.get("download_floodwaits_by_channel").cloned().unwrap_or_else(|| json!({})),
        _ => json!({}),
    };
    for scan in &mut channel_scans {
        let channel = get(scan, "channel_id")?.filter(|v| truthy(v)).map(py_str).unwrap_or_default();
        // `int()` raising TypeError or ValueError leaves the scan's own count as it was; the governor's count is not looked up then
        let Ok(ours) = py_int(&get(scan, "floodwaits")?.filter(|v| truthy(v)).cloned().unwrap_or(json!(0))) else { continue };
        let theirs = get(&flood_by_channel, &channel)?.filter(|v| truthy(v)).cloned().unwrap_or(json!(0));
        if let Ok(theirs) = py_int(&theirs) {
            scan["floodwaits"] = json!(ours.max(theirs));
        }
    }
    let stats = host.dashboard_stats();
    let performance = object(host.telegram_performance());
    let jobs_view = active_jobs_view(host, &active, &watchdogs)?;
    let events: Vec<Value> = host
        .recent_structured_events()
        .into_iter()
        .map(|e| -> R<Value> {
            let mut row = e.as_object().cloned().ok_or(ServerError)?;
            let at = |k: &str| row.get(k).cloned().unwrap_or(Value::Null);
            let or_blank = |v: Value| if truthy(&v) { v } else { json!("") };
            let message = if truthy(&at("message")) { at("message") } else { or_blank(at("event")) };
            let (created, module, event, outcome, severity) = (at("ts"), or_blank(at("component")), at("event"), at("outcome"), at("severity"));
            for (k, v) in [("created_at", created), ("message", message), ("module", module), ("event", event), ("outcome", outcome), ("severity", severity)] {
                row.insert(k.into(), v);
            }
            Ok(Value::Object(row))
        })
        .collect::<R<_>>()?;
    let paused = host.paused();
    let version = host.app_version();
    let data_versions = host.data_versions();
    let content_automation = host.content_automation(&active);
    let resource_registry = host.resource_registry();
    let orchestration = object(host.orchestration());
    let leases = host.resource_lease_snapshot();
    let lanes = object(host.execution_lane_capacities());
    let mut background = match host.background_priority() {
        Some(Value::Object(o)) => o,
        Some(_) => return Err(ServerError),
        None => json!({"active_stage": null, "queued_stages": [], "stage_order": {}}).as_object().cloned().unwrap_or_default(),
    };
    let (catalogue, snapshot, metadata) = host.enricher().unwrap_or((0, json!(0), 0));
    for (k, v) in [
        ("catalogue_pending", json!(catalogue)),
        ("snapshot_pending", snapshot),
        ("metadata_pending", json!(metadata)),
        ("automatic_lane", json!("shared")),
        ("interactive_lanes", json!(["authentication", "playback", "telegram_transfer"])),
    ] {
        background.insert(k.into(), v);
    }
    let (available, connected, status_text) = (host.telethon_available(), host.telegram_connected(), host.telegram_status_text());
    Ok(json!({
        "telegram": {"available": available, "connected": connected, "status": status_text},
        "telegram_connected": connected, "telegram_status": status_text,
        "stats": stats, "governor": governor, "channel_scans": channel_scans, "telegram_performance": performance,
        "current_job": current_job, "jobs": jobs_view, "other_mode_jobs": other_summary(&other_mode), "events": events,
        "paused": paused, "version": version, "data_versions": data_versions, "last_jobs": last_jobs,
        "content_automation": content_automation, "watchdogs": watchdogs, "resource_registry": resource_registry,
        "job_orchestration": orchestration, "resource_leases": leases, "execution_lanes": lanes, "background_pipeline": background,
    }))
}

/// `value or fallback`.
fn or(v: Option<&Value>, fallback: Value) -> Value {
    v.filter(|x| truthy(x)).cloned().unwrap_or(fallback)
}

/// `total - (done or 0)` on the numbers a job row holds (SQLite gives no booleans).
fn pending(total: &Value, done: &Value) -> R<Value> {
    let done = if truthy(done) { done.clone() } else { json!(0) };
    match (total, &done) {
        (Value::Number(t), Value::Number(d)) => Ok(match (t.as_i64(), d.as_i64()) {
            (Some(t), Some(d)) => json!(t - d),
            _ => json!(t.as_f64().unwrap_or(0.0) - d.as_f64().unwrap_or(0.0)),
        }),
        _ => Err(ServerError),
    }
}

/// `_active_jobs_view`: the active jobs as the dashboard lists them, with names, watchdog state and dependencies, after the playback row.
pub(crate) fn active_jobs_view(host: &mut dyn StatusHost, active: &[Map<String, Value>], watchdogs: &Value) -> R<Vec<Value>> {
    // a governor that cannot be read means no wait to show
    let (wait_remaining, wait_message) = match host.governor_status() {
        Ok(Value::Object(g)) => {
            let remaining = or(g.get("download_flood_wait_remaining"), json!(0));
            match py_float(&remaining) {
                Some(r) => (r, py_str(&or(g.get("download_flood_wait_message"), json!("")))),
                None => (0.0, String::new()),
            }
        }
        _ => (0.0, String::new()),
    };
    // `{str(x.get("name")): x for x in watchdogs.get("jobs", [])}`, or nothing when any of it is not what that needs
    let watched: HashMap<String, Map<String, Value>> = match watchdogs.get("jobs") {
        Some(Value::Array(rows)) if rows.iter().all(Value::is_object) => {
            rows.iter().filter_map(Value::as_object).map(|x| (py_str(x.get("name").unwrap_or(&Value::Null)), x.clone())).collect()
        }
        _ => HashMap::new(),
    };
    let sfw = host.content_mode() == "sfw";
    let mut out = Vec::new();
    for j in active {
        let at = |k: &str| j.get(k).cloned().unwrap_or(Value::Null);
        let job_type = at("job_type");
        let detail = match j.get("detail").filter(|d| truthy(d)) {
            None => Map::new(),
            Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
                Ok(Value::Object(o)) => o,
                Ok(_) => return Err(ServerError), // `detail.get` on a list or a number raises
                Err(_) => Map::new(),
            },
            Some(_) => Map::new(), // `json.loads` of what is not text raises, and is caught
        };
        let (mut done, mut total) = (at("completed"), at("total"));
        let by_stage = stage_view(&py_str(&job_type), &detail).map_err(|_| ServerError)?;
        let stage = if by_stage.is_some() { json!({"completed": done, "total": total}) } else { Value::Null };
        let progress = match by_stage {
            Some((d, t, p)) => {
                (done, total) = (json!(d), json!(t));
                json!(p)
            }
            None => or(j.get("progress"), json!(0)),
        };
        let pending = if truthy(&total) { pending(&total, &done)? } else { Value::Null };
        let hidden = |k: &str| if sfw { json!("") } else { or(j.get(k), json!("")) };
        // `str(status or "").upper()`; the snapshot only holds upper-case statuses
        let running = py_str(&or(j.get("status"), json!(""))).to_uppercase() == "RUNNING";
        let id = at("id");
        let wd = watched.get(&py_str(&id)).cloned().unwrap_or_default();
        let watch = |k: &str, default: Value| wd.get(k).cloned().unwrap_or(default);
        let name = JOB_NAMES.iter().find(|(t, _)| job_type.as_str() == Some(*t)).map(|(_, n)| json!(n)).unwrap_or_else(|| job_type.clone());
        let mut row = json!({
            "id": id, "type": job_type, "name": name, "status": at("status"), "progress": progress,
            "completed": done, "total": total, "stage": stage, "pending": pending,
            "operation": hidden("current_operation"), "item": hidden("current_item"), "error": hidden("error"),
            "rate_limit_message": if running && wait_remaining > 0.0 { wait_message.clone() } else { String::new() },
            "parent_job_id": py_str(&or(detail.get("parent_job_id"), json!(""))),
            "parent_automation_item": py_str(&or(detail.get("parent_automation_item"), or(detail.get("automation_item"), json!("")))),
            "started": or(j.get("created_at"), json!("")), "updated_at": or(j.get("updated_at"), json!("")),
            "watchdog_state": watch("state", json!("UNKNOWN")), "watchdog_reason": watch("reason", json!("")),
            "watchdog_heartbeat_age": watch("heartbeat_age", Value::Null), "watchdog_progress_age": watch("progress_age", Value::Null),
            "watchdog_activity_age": watch("activity_age", Value::Null), "watchdog_recovery_generation": watch("recovery_generation", Value::Null),
            "admission_state": or(j.get("admission_state"), json!("READY")), "admission_reason": or(j.get("admission_reason"), json!("")),
            "next_run_at": at("next_run_at"),
            "priority": j.get("priority").cloned().unwrap_or(json!(50)), "attempt": j.get("attempt").cloned().unwrap_or(json!(0)),
            "execution_id": at("execution_id"), "worker_id": at("worker_id"), "lease_id": at("lease_id"),
            "lease_expires_at": at("lease_expires_at"), "last_heartbeat_at": at("last_heartbeat_at"),
            "worker_state": or(j.get("worker_state"), json!("IDLE")),
            "retry_count": j.get("retry_count").cloned().unwrap_or(json!(0)), "max_retries": j.get("max_retries").cloned().unwrap_or(json!(3)),
            "failure_class": or(j.get("failure_class"), json!("")), "deadline_at": at("deadline_at"),
        });
        row["dependencies"] = host.job_dependencies(&at("id"));
        out.push(row);
    }
    if let Some(playback) = host.playback_row(sfw) {
        out.insert(0, playback);
    }
    Ok(out)
}

/// What `GET /api/bootstrap` needs besides the status.
pub trait BootstrapHost: StatusHost {
    /// The channels with videos in the library and their `video_count`, by title.
    fn library_channels(&mut self) -> Vec<Value>;
    /// `media_deps.preflight()`.
    fn media_preflight(&mut self) -> Value;
    /// `telegram.config()`.
    fn telegram_config(&mut self) -> Value;
    /// Whether `telegram.client` is set.
    fn telegram_has_client(&mut self) -> bool;
    /// `db.setting(key, default)`: the saved value, decoded from its JSON, or `default`.
    fn setting(&mut self, key: &str, default: Value) -> Value;
    /// `telegram_sender.settings(db)`.
    fn send_settings(&mut self) -> Value;
    /// `auth.is_default_login(db)`.
    fn is_default_login(&mut self) -> Value;
    /// `content_automation.get_config(db, masked=True)`.
    fn automation_config_masked(&mut self) -> Value;
}

/// The theme presets the app has.
const THEME_PRESETS: [&str; 11] =
    ["nord", "nero-gold", "black-essence", "pastel-lavender", "pastel-mint", "minimal-slate", "minimal-sand", "teal-coral", "neon-lime", "golden-noir", "custom"];

/// The pages a mode can hide.
const PAGES: [&str; 6] = ["/photos", "/performers", "/studios", "/operations", "/transfers", "/ai"];

/// `(v[:4] + "…" + v[-4:]) if len(v) > 8 else ("set" if v else "")`.
fn mask(v: &Value) -> R<Value> {
    let len = match v {
        Value::String(s) => s.chars().count(),
        Value::Array(a) => a.len(),
        Value::Object(o) => o.len(),
        _ => return Err(ServerError), // `len()` of a number raises
    };
    match v {
        Value::String(s) if len > 8 => {
            let chars: Vec<char> = s.chars().collect();
            Ok(json!(format!("{}…{}", chars[..4].iter().collect::<String>(), chars[len - 4..].iter().collect::<String>())))
        }
        _ if len > 8 => Err(ServerError), // a list's slice plus text raises
        _ => Ok(json!(if truthy(v) { "set" } else { "" })),
    }
}

/// `x in {...}` over text: a list or an object cannot be looked up in a set.
fn one_of(v: &Value, options: &[&str]) -> R<bool> {
    match v {
        Value::Array(_) | Value::Object(_) => Err(ServerError),
        Value::String(s) => Ok(options.contains(&s.as_str())),
        _ => Ok(false),
    }
}

/// `db.setting(key, default) not in {"0", "false", "False"}`.
fn flag(host: &mut dyn BootstrapHost, key: &str, default: &str) -> R<bool> {
    let v = host.setting(key, json!(default));
    one_of(&v, &["0", "false", "False"]).map(|off| !off)
}

/// `db.setting(key, default)` when it is one of `options`, else `default`.
fn choice(host: &mut dyn BootstrapHost, key: &str, default: &str, options: &[&str]) -> R<Value> {
    let v = host.setting(key, json!(default));
    Ok(if one_of(&v, options)? { v } else { json!(default) })
}

/// The pages listed in a setting, those the app knows only, in the saved order.
fn pages(host: &mut dyn BootstrapHost, key: &str) -> Value {
    let v = host.setting(key, json!(""));
    // `str(value or "")`: what a falsy value turns into never names a page, so `str()` alone gives the same list
    json!(py_str(&v).split(',').filter(|x| PAGES.contains(x)).collect::<Vec<_>>())
}

/// `GET /api/bootstrap`: the status, the library's channels, the media tool check and the settings the app starts with, as one body
/// (FastAPI's compact JSON in the keys' own order, which is what `serde_json` writes).
pub fn bootstrap(host: &mut dyn BootstrapHost) -> R<String> {
    let status = status_payload(host)?;
    let channels = host.library_channels();
    let preflight = host.media_preflight();
    let cfg = host.telegram_config();
    let cfg = cfg.as_object().ok_or(ServerError)?;
    let at = |k: &str| cfg.get(k).cloned().unwrap_or(Value::Null);
    let api_hash = if truthy(&at("api_hash")) { py_str(&at("api_hash")) } else { String::new() };
    let configured = truthy(&at("api_id")) && !api_hash.is_empty();
    let status_text = host.telegram_status_text();
    let api_verified = configured && host.telegram_has_client() && !(if truthy(&status_text) { py_str(&status_text) } else { String::new() }).starts_with("ERROR");
    let telegram = json!({
        "configured": configured, "api_verified": api_verified, "api_id": or(cfg.get("api_id"), json!("")),
        "api_hash_masked": mask(&json!(api_hash))?, "phone": or(cfg.get("phone"), json!("")),
        "connected": host.telegram_connected(), "status": status_text,
    });
    let stash = or(Some(&host.setting("stashdb_api_key", Value::Null)), json!(""));
    let mut tpdb = host.setting("tpdb_api_token", Value::Null);
    if !truthy(&tpdb) {
        tpdb = or(Some(&host.setting("tpdb_token", Value::Null)), json!(""));
    }
    let metadata = json!({"stashdb_api_key": mask(&stash)?, "stashdb_configured": truthy(&stash), "tpdb_token": mask(&tpdb)?, "tpdb_configured": truthy(&tpdb)});
    let send = host.send_settings();
    // each in Python's order: the first that raises ends the reading
    let autoplay = flag(host, "ta_autoplay", "1")?;
    let autonext = flag(host, "ta_autonext", "1")?;
    let autonext_mode = host.setting("ta_autonext_mode", json!("context"));
    let theme_mode = match host.setting("ax_theme_mode", json!("system")) {
        Value::String(s) if s == "auto-time" => json!("system"),
        other => other,
    };
    let experience = json!({
        "autoplay": autoplay, "autonext": autonext, "autonext_mode": autonext_mode, "theme_mode": theme_mode,
        "theme_preset": choice(host, "ax_theme_preset", "nord", &THEME_PRESETS)?,
        "grid_density": choice(host, "ax_grid_density", "default", &["compact", "default", "spacious"])?,
        "live_seek_preview": flag(host, "ta_live_seek_preview", "1")?, "hover_trailers": flag(host, "ta_hover_trailers", "1")?,
        "pages_sfw": pages(host, "ta_pages_sfw"), "pages_nsfw": pages(host, "ta_pages_nsfw"),
        "resume_prompt": flag(host, "ta_resume_prompt", "1")?, "partial_cache_prompt": flag(host, "ta_partial_cache_prompt", "0")?,
    });
    let weblogin = json!({"username": host.setting("web_username", json!("admin")), "default_login": host.is_default_login()});
    let automation = host.automation_config_masked();
    let body = json!({
        "status": status, "channels": channels, "preflight": preflight,
        "settings": {"telegram": telegram, "metadata": metadata, "send": send, "experience": experience, "weblogin": weblogin},
        "automation": automation,
    });
    Ok(body.to_string())
}
