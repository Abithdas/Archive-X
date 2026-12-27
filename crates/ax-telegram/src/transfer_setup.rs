//! A transfer job's setup (`media_manager/mm_vertical_mover.py`: `telegram_transfer_job_main`, up to its first preparation child).
//!
//! The job's rules come from one of three places. A job the Transfer Manager configured carries them in its detail. An explicit
//! resume restores the saved configuration and reuses its scan manifest. A terminal run asks for each rule, then for the channels.
//! Every channel is then put under its marked peer id: rows of the record book still under a raw id are rekeyed (when there is a
//! database), state keys saved under raw ids are promoted, and a preparation child that ran over other channels is dropped so it is
//! queued again. Last, the configuration is printed and, outside the app, confirmed at the terminal.

use ax_config::pyfmt::{py_int_str, py_truthy, py_type_name};
use ax_core::duration_filter::normalize_max_minutes;
use ax_core::resolution_filter::normalize_resolution_filter;
use serde_json::{json, Map, Value};

use crate::mover_scan::PyFault;
use crate::router_delivery::py_str;
use crate::router_native::int_value;
use crate::transfer_rules::{keeps_source, transfer_requires_cli_confirmation};

/// A resolved Telegram channel.
#[derive(Clone, Debug, PartialEq)]
pub struct TransferChannel {
    /// `int(entity.id)`: positive for a channel.
    pub raw_id: i64,
    /// `canonical_peer_id(entity)`: the marked peer id (`-100…` for a channel).
    pub marked: String,
    /// `channel_display_name(entity)`
    pub title: String,
}

/// What the job was started with.
pub struct SetupRequest<'a> {
    pub job_id: &'a Value,
    pub resume_job_id: &'a Value,
    pub job_detail: &'a Value,
    /// `STARTUP_IMPORT_ERRORS`
    pub startup_errors: &'a [String],
}

/// The job's rules and channels, once set up.
#[derive(Clone, Debug, PartialEq)]
pub struct TransferSetup {
    pub source_mode: String,
    pub destination_mode: String,
    pub orientation: String,
    pub resolution_filter: String,
    pub max_minutes: Option<f64>,
    pub source_count: i64,
    pub duplicate_policy: String,
    pub cover_policy: String,
    pub sources: Vec<TransferChannel>,
    pub destination: TransferChannel,
    /// The channels under their marked ids, each once (sources first, then the destination).
    pub identity: Vec<TransferChannel>,
    pub can_resume: bool,
    pub app_managed: bool,
}

/// What setting up asks of the app.
pub trait SetupHost {
    fn print(&self, line: &str);
    /// `input(prompt)`
    fn input(&self, prompt: &str) -> String;
    /// `ask_yes_no(prompt, default=default)`
    fn ask_yes_no(&self, prompt: &str, default: bool) -> bool;
    /// `transfer_job_state_load(job_id, resume=resume)`
    fn state_load(&self, resume: bool) -> Result<Value, PyFault>;
    /// `transfer_job_state_save(state)`
    fn state_save(&self, state: &Value) -> Result<(), PyFault>;
    /// `load_json(CONFIG_FILE, {})`
    fn load_config(&self) -> Value;
    /// `login_and_get_client(config)`: the host keeps the client.
    fn login(&self, config: &Value) -> Result<(), PyFault>;
    /// `resolve_saved_entity(client, id)`
    fn resolve_saved_entity(&self, id: i64) -> Result<TransferChannel, PyFault>;
    /// `load_channel_catalog(client)`: the host keeps the catalogue.
    fn load_channel_catalog(&self) -> Result<(), PyFault>;
    /// `choose_channel_from_catalog(client, catalog, label, blocked_ids=blocked, show_catalog=show)`
    fn choose_channel(&self, label: &str, blocked: &[i64], show_catalog: bool) -> Result<TransferChannel, PyFault>;
    /// Whether there is a database (`MEDIA_MANAGER_DB`).
    fn has_db(&self) -> bool;
    /// `rekey_legacy_channel_rows(db, raw, marked, roots)`: how many of each kind of row moved, in order.
    fn rekey(&self, raw: &str, marked: &str) -> Result<Vec<(String, Value)>, PyFault>;
    /// `db.log(text, level)`
    fn log(&self, text: &str, level: &str);
    /// `db.get_job(id)`
    fn get_job(&self, id: &str) -> Result<Option<Value>, PyFault>;
}

/// Python's `TRANSFER_DUPLICATE_POLICIES`.
const DUPLICATE_POLICIES: [(&str, &str); 3] = [("1", "NONE"), ("2", "SKIP"), ("3", "ASK")];

fn fault((class, text): (String, String)) -> PyFault {
    PyFault { class, text, seconds: 0 }
}

fn err(class: &str, text: impl Into<String>) -> PyFault {
    PyFault { class: class.into(), text: text.into(), seconds: 0 }
}

/// `str(value or default)`
fn str_or(v: Option<&Value>, default: &str) -> String {
    v.filter(|v| py_truthy(v)).map(py_str).unwrap_or_else(|| default.to_string())
}

/// `normalize_resolution_filter(value)`
fn resolution(v: Option<&Value>) -> Result<String, PyFault> {
    normalize_resolution_filter(v.filter(|v| py_truthy(v)).map(py_str).as_deref()).map_err(|e| err("ValueError", e))
}

/// `duration_filter.normalize_max_minutes(value)`: `None` and booleans mean no limit.
fn max_minutes(v: Option<&Value>) -> Result<Option<f64>, PyFault> {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(_)) => Ok(None),
        Some(v) => normalize_max_minutes(Some(&py_str(v))).map_err(|e| err("ValueError", e)),
    }
}

/// The items of `for x in value` over a JSON value.
fn py_iter(v: &Value) -> Result<Vec<Value>, PyFault> {
    match v {
        Value::Array(a) => Ok(a.clone()),
        Value::String(s) => Ok(s.chars().map(|c| json!(c.to_string())).collect()),
        Value::Object(o) => Ok(o.keys().map(|k| json!(k)).collect()),
        other => Err(err("TypeError", format!("'{}' object is not iterable", py_type_name(other)))),
    }
}

/// `len(value)`
fn py_len(v: &Value) -> Result<i64, PyFault> {
    match v {
        Value::Array(a) => Ok(a.len() as i64),
        Value::String(s) => Ok(s.chars().count() as i64),
        Value::Object(o) => Ok(o.len() as i64),
        other => Err(err("TypeError", format!("object of type '{}' has no len()", py_type_name(other)))),
    }
}

/// `value.get(key)` on what must be a dict.
fn get<'v>(v: &'v Value, key: &str) -> Result<Option<&'v Value>, PyFault> {
    match v {
        Value::Object(o) => Ok(o.get(key)),
        other => Err(err("AttributeError", format!("'{}' object has no attribute 'get'", py_type_name(other)))),
    }
}

fn int(v: &Value) -> Result<i64, PyFault> {
    int_value(v).map_err(fault)
}

/// `{"id": raw id, "title": name}`, as the saved configuration lists a channel.
fn channel_record(c: &TransferChannel) -> Value {
    json!({"id": c.raw_id, "title": c.title})
}

fn config_mut(state: &mut Value) -> Result<&mut Map<String, Value>, PyFault> {
    let Value::Object(state) = state else { return Err(err("TypeError", "the job state is not an object")) };
    let config = state.entry("config").or_insert_with(|| json!({}));
    match config {
        Value::Object(c) => Ok(c),
        other => Err(err("TypeError", format!("'{}' object does not support item assignment", py_type_name(other)))),
    }
}

/// `setup_telegram_transfer`: the job's rules and channels, or `None` when the job stops before it starts (prerequisites missing, a
/// rule answered wrongly at the terminal, the confirmation refused). The job state is saved under the marked channel ids.
pub fn setup_transfer<H: SetupHost>(host: &H, r: &SetupRequest<'_>) -> Result<Option<(TransferSetup, Value)>, PyFault> {
    if !r.startup_errors.is_empty() {
        host.print("\nStartup prerequisites are not ready:");
        for problem in r.startup_errors {
            host.print(&format!("- {problem}"));
        }
        return Ok(None);
    }
    host.print(&format!("\n{}", "=".repeat(90)));
    host.print(" TELEGRAM TRANSFER JOB");
    host.print(&"=".repeat(90));
    let resume_state = host.state_load(py_truthy(r.resume_job_id))?;
    let resume_config = match resume_state.get("config") {
        Some(Value::Object(c)) => Value::Object(c.clone()),
        _ => json!({}),
    };
    let has = |k: &str| resume_config.get(k).is_some_and(py_truthy);
    let can_resume = py_truthy(r.resume_job_id) && has("source_channels") && has("destination_channel") && has("source_mode") && has("destination_mode");
    let detail = r.job_detail.as_object();
    let preconfigured = detail.is_some_and(|d| str_or(d.get("workflow"), "").to_uppercase() == "PROCESS" && d.get("source_channels").is_some_and(py_truthy));
    let auto_confirm = detail.is_none_or(|d| d.get("auto_confirm").is_none_or(py_truthy));
    let app_managed = !transfer_requires_cli_confirmation(preconfigured, can_resume, auto_confirm);

    let (source_mode, destination_mode, orientation, resolution_filter, max_minutes, source_count, duplicate_policy, cover_policy, sources, destination, mut state);
    if preconfigured && !can_resume {
        let d = detail.unwrap();
        source_mode = str_or(d.get("source_mode"), "VIDEO").to_uppercase();
        destination_mode = str_or(d.get("destination_mode"), "VIDEO").to_uppercase();
        orientation = str_or(d.get("orientation"), "BOTH").to_uppercase();
        resolution_filter = resolution(d.get("resolution_filter"))?;
        max_minutes = self::max_minutes(d.get("max_duration_minutes"))?;
        let ids = match d.get("source_channels").filter(|v| py_truthy(v)) {
            Some(v) => py_iter(v)?.iter().map(int).collect::<Result<Vec<_>, _>>()?,
            None => vec![],
        };
        let destination_text = str_or(d.get("destination_channel"), "0");
        let destination_id = py_int_str(&destination_text)
            .map_err(|_| err("ValueError", format!("invalid literal for int() with base 10: {}", ax_config::pyfmt::py_repr_str(&destination_text))))?;
        if ids.is_empty() || destination_id == 0 {
            return Err(err("RuntimeError", "Telegram Transfer Manager job is missing source/destination channels"));
        }
        host.login(&host.load_config())?;
        sources = ids.iter().map(|id| host.resolve_saved_entity(*id)).collect::<Result<Vec<_>, _>>()?;
        destination = host.resolve_saved_entity(destination_id)?;
        let duplicate_check = match d.get("duplicate_check") {
            Some(Value::Object(c)) => Value::Object(c.clone()),
            _ => json!({}),
        };
        duplicate_policy = if duplicate_check.get("destination").is_none_or(py_truthy) { "SKIP" } else { "NONE" }.to_string();
        cover_policy = if str_or(d.get("snapshot_policy"), "existing").to_lowercase() == "existing" { "EXISTING" } else { "AUTOMATIC" }.to_string();
        source_count = sources.len() as i64;
        state = host.state_load(false)?;
        let prepare = d.get("prepare_metadata").is_some_and(py_truthy);
        let config = json!({
            "source_mode": source_mode, "destination_mode": destination_mode, "orientation": orientation,
            "resolution_filter": resolution_filter, "max_duration_minutes": max_minutes, "source_count": source_count,
            "source_channels": sources.iter().map(channel_record).collect::<Vec<_>>(),
            "destination_channel": channel_record(&destination),
            "job_id": if py_truthy(r.job_id) { py_str(r.job_id) } else { String::new() },
            "duplicate_policy": duplicate_policy, "cover_policy": cover_policy, "duplicate_check": duplicate_check,
            "cleanup": d.get("cleanup").filter(|v| py_truthy(v)).cloned().unwrap_or(json!({})),
            "prepare_metadata": prepare,
            "delete_source": d.get("delete_source").is_none_or(py_truthy),
            "processing_policy": if prepare { "INVENTORY_THEN_METADATA_ASSETS_THEN_TRANSFER" } else { "INVENTORY_THEN_TRANSFER" },
        });
        *config_mut(&mut state)? = config.as_object().unwrap().clone();
        host.state_save(&state)?;
        host.print("Configured by Telegram Transfer Manager module; no interactive mode selection is required.");
    } else if can_resume {
        let rc = &resume_config;
        source_mode = str_or(rc.get("source_mode"), "VIDEO");
        destination_mode = str_or(rc.get("destination_mode"), "VIDEO");
        orientation = str_or(rc.get("orientation"), "BOTH");
        resolution_filter = resolution(rc.get("resolution_filter"))?;
        max_minutes = self::max_minutes(rc.get("max_duration_minutes"))?;
        source_count = match rc.get("source_count").filter(|v| py_truthy(v)) {
            Some(v) => int(v)?,
            None => match rc.get("source_channels").filter(|v| py_truthy(v)) {
                Some(v) => py_len(v)?,
                None => 0,
            },
        };
        duplicate_policy = str_or(rc.get("duplicate_policy"), "NONE");
        cover_policy = str_or(rc.get("cover_policy"), "AUTOMATIC");
        host.print("Explicit resume: restoring the saved Telegram transfer configuration.");
        host.print("Saved scan manifest and metadata are reused; no full source scan/prefetch is repeated.");
        host.login(rc)?;
        let mut found = vec![];
        for item in py_iter(&rc["source_channels"])? {
            let id = int(get(&item, "id")?.unwrap_or(&Value::Null))?;
            found.push(host.resolve_saved_entity(id)?);
        }
        sources = found;
        let dest = rc.get("destination_channel").filter(|v| py_truthy(v)).cloned().unwrap_or(json!({}));
        destination = host.resolve_saved_entity(int(get(&dest, "id")?.unwrap_or(&Value::Null))?)?;
        state = resume_state;
        let job = [r.job_id, r.resume_job_id].into_iter().find(|v| py_truthy(v)).map(py_str).unwrap_or_default();
        config_mut(&mut state)?.insert("job_id".into(), json!(job));
        host.state_save(&state)?;
    } else {
        host.print("Configure the complete job first. Channel scanning starts only after the rules are fixed.");
        resolution_filter = "ANY".into();
        max_minutes = None;
        let pick = |prompt: &str, options: &[(&str, &str)]| {
            let answer = host.input(prompt);
            let answer = answer.trim();
            options.iter().find(|(k, _)| *k == answer).map(|(_, v)| v.to_string())
        };
        let Some(sm) = pick("\nSource media [1=VIDEO, 2=FILE]: ", &[("1", "VIDEO"), ("2", "FILE")]) else {
            host.print("Invalid source media selection.");
            return Ok(None);
        };
        source_mode = sm;
        let Some(dm) = pick("Destination media [1=VIDEO, 2=FILE]: ", &[("1", "VIDEO"), ("2", "FILE")]) else {
            host.print("Invalid destination media selection.");
            return Ok(None);
        };
        destination_mode = dm;
        if source_mode == "VIDEO" || destination_mode == "VIDEO" {
            let Some(o) = pick("Orientation [1=HORIZONTAL, 2=VERTICAL, 3=BOTH]: ", &[("1", "HORIZONTAL"), ("2", "VERTICAL"), ("3", "BOTH")]) else {
                host.print("Invalid orientation selection.");
                return Ok(None);
            };
            orientation = o;
        } else {
            orientation = "BOTH".into();
            host.print("Orientation: not applicable for FILE -> FILE");
        }
        let Some(dp) = pick("Destination duplicate check [1=NO CHECK, 2=SKIP DUPLICATES, 3=ASK]: ", &DUPLICATE_POLICIES) else {
            host.print("Invalid duplicate-check selection.");
            return Ok(None);
        };
        duplicate_policy = dp;
        // Both modes are VIDEO or FILE here, so only the destination decides.
        if destination_mode == "VIDEO" {
            let prompt = "Video cover [1=AUTOMATIC - reuse valid existing, 2=ALWAYS USE EXISTING, 3=ALWAYS GENERATE NEW]: ";
            let Some(c) = pick(prompt, &[("1", "AUTOMATIC"), ("2", "EXISTING"), ("3", "GENERATE")]) else {
                host.print("Invalid video-cover selection.");
                return Ok(None);
            };
            cover_policy = c;
        } else {
            cover_policy = "AUTOMATIC".into();
        }
        source_count = py_int_str(&host.input("How many source channels? ")).unwrap_or(0);
        if source_count < 1 {
            host.print("Source channel count must be at least 1.");
            return Ok(None);
        }
        host.login(&host.load_config())?;
        host.load_channel_catalog()?;
        let mut blocked: Vec<i64> = vec![];
        let mut chosen = vec![];
        host.print("\nSOURCE CHANNELS");
        for idx in 0..source_count {
            let source = host.choose_channel(&format!("SOURCE CHANNEL {}", idx + 1), &blocked, idx == 0)?;
            if !blocked.contains(&source.raw_id) {
                blocked.push(source.raw_id);
                blocked.sort_unstable();
            }
            chosen.push(source);
        }
        sources = chosen;
        destination = host.choose_channel("DESTINATION CHANNEL", &[], false)?;
        state = host.state_load(false)?;
        let config = json!({
            "source_mode": source_mode, "destination_mode": destination_mode, "orientation": orientation,
            "resolution_filter": resolution_filter, "max_duration_minutes": max_minutes, "source_count": source_count,
            "source_channels": sources.iter().map(channel_record).collect::<Vec<_>>(),
            "destination_channel": channel_record(&destination),
            "job_id": if py_truthy(r.job_id) { py_str(r.job_id) } else { String::new() },
            "duplicate_policy": duplicate_policy, "cover_policy": cover_policy, "processing_policy": "ONE_SOURCE_CHANNEL_AT_A_TIME",
        });
        *config_mut(&mut state)? = config.as_object().unwrap().clone();
        host.state_save(&state)?;
    }

    let identity = normalize_identities(host, &mut state, &sources, &destination)?;
    let setup = TransferSetup {
        source_mode,
        destination_mode,
        orientation,
        resolution_filter,
        max_minutes,
        source_count,
        duplicate_policy,
        cover_policy,
        sources,
        destination,
        identity,
        can_resume,
        app_managed,
    };
    if !announce(host, &setup, &state) {
        return Ok(None);
    }
    // The job reads its preparation children next (`child_jobs.get("inventory")`), which must be an object.
    match state.as_object_mut().unwrap().entry("preparation_jobs").or_insert_with(|| json!({})) {
        Value::Object(_) => Ok(Some((setup, state))),
        other => Err(err("AttributeError", format!("'{}' object has no attribute 'get'", py_type_name(other)))),
    }
}

/// Every channel under its marked peer id: the record book rekeyed, the saved state's raw keys promoted, a stale preparation child
/// dropped. Returns the channels, each once.
fn normalize_identities<H: SetupHost>(host: &H, state: &mut Value, sources: &[TransferChannel], destination: &TransferChannel) -> Result<Vec<TransferChannel>, PyFault> {
    let mut identity: Vec<TransferChannel> = vec![];
    for entity in sources.iter().chain([destination]) {
        if entity.marked.is_empty() || identity.iter().any(|e| e.marked == entity.marked) {
            continue;
        }
        identity.push(entity.clone());
        let raw = entity.raw_id.to_string();
        if entity.marked != raw && host.has_db() {
            match host.rekey(&raw, &entity.marked) {
                Ok(migration) => {
                    let mut changed = 0;
                    for (_, v) in &migration {
                        changed += if py_truthy(v) { int(v)? } else { 0 };
                    }
                    if changed != 0 {
                        let moved: Vec<String> = migration.iter().filter(|(_, v)| py_truthy(v)).map(|(k, v)| format!("{k}={}", py_str(v))).collect();
                        host.log(&format!("Transfer channel identity repaired raw={raw} canonical={}: {}", entity.marked, moved.join(", ")), "INFO");
                    }
                }
                Err(e) => {
                    host.log(
                        &format!("Transfer channel identity repair failed channel={} raw={raw} canonical={}: {}: {}", entity.title, entity.marked, e.class, e.text),
                        "ERROR",
                    );
                    return Err(e);
                }
            }
        }
    }
    let marked_record = |c: &TransferChannel| -> Result<Value, PyFault> { Ok(json!({"id": int(&json!(c.marked))?, "title": c.title})) };
    let normalized = sources.iter().map(marked_record).collect::<Result<Vec<_>, _>>()?;
    let dest_record = marked_record(destination)?;
    let config = config_mut(state)?;
    config.insert("source_channels".into(), json!(normalized));
    config.insert("destination_channel".into(), dest_record);
    let map = state.as_object_mut().unwrap();
    // Promote state saved under raw ids once, so a resume uses the canonical record book.
    for source in sources {
        let (raw, marked) = (source.raw_id.to_string(), source.marked.clone());
        if raw == marked {
            continue;
        }
        for field in ["scan_manifest", "scan_progress", "database_inventory", "duplicate_analysis"] {
            if let Some(Value::Object(table)) = map.get_mut(field) {
                if let Some(v) = table.get(&raw).cloned() {
                    table.entry(marked.clone()).or_insert(v);
                    table.shift_remove(&raw);
                }
            }
        }
        if let Some(Value::Object(meta)) = map.get_mut("metadata_prefetch") {
            let prefix = format!("{raw}:");
            for key in meta.keys().cloned().collect::<Vec<_>>() {
                if let Some(rest) = key.strip_prefix(&prefix) {
                    let v = meta[&key].clone();
                    meta.entry(format!("{marked}:{rest}")).or_insert(v);
                    meta.shift_remove(&key);
                }
            }
        }
        if let Some(Value::Object(items)) = map.get_mut("items") {
            let prefix = format!("{raw}:{}:", destination.raw_id);
            for key in items.keys().cloned().collect::<Vec<_>>() {
                if let Some(rest) = key.strip_prefix(&prefix) {
                    let v = items[&key].clone();
                    items.entry(format!("{marked}:{}:{rest}", destination.marked)).or_insert(v);
                    items.shift_remove(&key);
                }
            }
        }
    }
    // A preparation child that ran over other channels (raw ids, say) is queued again; the rekeyed record book keeps it incremental.
    let children = map.entry("preparation_jobs").or_insert_with(|| json!({}));
    if host.has_db() {
        let Value::Object(children) = children else {
            return Err(err("AttributeError", format!("'{}' object has no attribute 'get'", py_type_name(children))));
        };
        let sorted = |it: &mut dyn Iterator<Item = String>| {
            let mut v: Vec<String> = it.collect();
            v.sort();
            v
        };
        let expected_sources = sorted(&mut sources.iter().map(|s| s.marked.clone()));
        let expected_inventory = sorted(&mut identity.iter().map(|s| s.marked.clone()));
        for name in ["inventory", "metadata_assets"] {
            let Some(child) = children.get(name).filter(|c| py_truthy(c)).cloned() else { continue };
            let stale = (|| -> Option<bool> {
                let row = host.get_job(&py_str(&child)).ok()?.filter(py_truthy).unwrap_or(json!({}));
                let detail: Value = match row.get("detail").filter(|d| py_truthy(d)) {
                    None => json!({}),
                    Some(Value::String(s)) => serde_json::from_str(s).ok()?,
                    Some(_) => return None,
                };
                let ids = match detail.as_object()?.get("channel_ids").filter(|v| py_truthy(v)) {
                    Some(v) => py_iter(v).ok()?,
                    None => vec![],
                };
                let prior = sorted(&mut ids.iter().map(py_str));
                let expected = if name == "inventory" { &expected_inventory } else { &expected_sources };
                Some(!prior.is_empty() && &prior != expected)
            })();
            if stale != Some(false) {
                children.insert(name.into(), Value::Null);
            }
        }
    }
    host.state_save(state)?;
    Ok(identity)
}

/// The configuration printed, and confirmed at the terminal when the app did not start the job. `false` when refused.
fn announce<H: SetupHost>(host: &H, s: &TransferSetup, state: &Value) -> bool {
    let rule = "=".repeat(90);
    host.print(&format!("\n{rule}"));
    host.print(" TRANSFER JOB CONFIGURATION");
    host.print(&rule);
    host.print(&format!("Source media       : {}", s.source_mode));
    host.print(&format!("Destination media  : {}", s.destination_mode));
    host.print(&format!("Orientation        : {}", s.orientation));
    host.print(&format!("Source channels    : {}", s.sources.len()));
    for (n, source) in s.sources.iter().enumerate() {
        host.print(&format!("  {}. {}", n + 1, source.title));
    }
    host.print(&format!("Destination        : {}", s.destination.title));
    host.print(&format!("Destination duplicate check: {}", s.duplicate_policy));
    if s.destination_mode == "VIDEO" {
        let how = if s.cover_policy == "EXISTING" {
            "saved Archive X snapshots only; a video without them is skipped and stays in the source)"
        } else {
            "saved Archive X snapshot reused; a missing set is made from Telegram first)"
        };
        host.print(&format!("Video cover         : {} ({how}", s.cover_policy));
    }
    host.print("Processing          : ONE SOURCE CHANNEL AT A TIME");
    host.print("Workspace           : only the current transfer item may use disk");
    host.print("Metadata            : persisted Archive X catalogue; no provider refresh during transfer");
    host.print("Thumbnail           : Archive X playback snapshot (representative frame from retained 36-frame set)");
    host.print("Caption             : title / studio / performers / date only; tags excluded");
    host.print(&format!(
        "Source deletion     : {}",
        if keeps_source(state) { "NO: the source is kept (a copy)" } else { "ONLY after destination verification" }
    ));
    host.print("Duplicate cleanup   : separate job; not mixed into this transfer");
    if s.source_mode == "FILE" && s.destination_mode == "VIDEO" {
        host.print("FILE -> VIDEO       : temporary download + conversion/upload required");
    } else {
        host.print("Transfer            : Telegram-side copy where supported");
    }
    if !s.app_managed {
        if !host.ask_yes_no("Proceed with this transfer job?", false) {
            host.print("Cancelled. No Telegram messages were changed.");
            return false;
        }
    } else {
        host.print("Transfer confirmation: accepted from Archive X; continuing without a CLI prompt.");
    }
    true
}
