//! The vertical mobile mover's entry (`media_manager/mm_vertical_mover.py`: `vertical_mobile_mover_main`, `vertical_mobile_load_state`).
//!
//! The source and destination media types are asked first, then the account is logged in to and the two channels are chosen from one
//! catalog (they may be the same channel: the destination gets new messages). The source is scanned for vertical videos
//! (`mover_scan`), the plan is shown with each item's saved status, and each item not already moved and deleted is moved on its own
//! (`transfer_job::media_process_one`). A failed item stays in the source and the next goes on.

use ax_config::pyfmt::{py_strip, py_truthy, py_type_name};
use serde_json::{json, Map, Value};

use crate::mover_scan::{thousands, PyFault};
use crate::smart_router::RouterMsg;
use crate::transfer_rules::media_mode_key;
use crate::transfer_setup::TransferChannel;

/// What the mover asks of the app.
pub trait VerticalMoverHost {
    fn print(&self, line: &str);
    fn input(&self, prompt: &str) -> Result<String, PyFault>;
    /// `load_json(VERTICAL_MOBILE_STATE_FILE, {})`
    fn load_state(&self) -> Value;
    /// `vertical_mobile_save_state(state)`
    fn save_state(&self, state: &Value);
    /// `VERTICAL_MOBILE_STATE_FILE`
    fn state_file(&self) -> String;
    /// `login_and_get_client(config)`
    fn login(&self) -> Result<(), PyFault>;
    /// `client.get_me()`: the account's first name and username.
    fn get_me(&self) -> Result<(Option<String>, Option<String>), PyFault>;
    /// `load_channel_catalog(client)`
    fn load_catalog(&self) -> Result<(), PyFault>;
    /// `choose_channel_from_catalog(client, catalog, label, show_catalog=)`
    fn choose_channel(&self, label: &str, show_catalog: bool) -> Result<TransferChannel, PyFault>;
    /// `ask_yes_no(prompt, default=False)`
    fn ask_yes_no(&self, prompt: &str, default: bool) -> Result<bool, PyFault>;
    /// `scan_source_mode(client, source, source_mode)`
    fn scan(&self, source: &TransferChannel, source_mode: &str) -> Result<Vec<RouterMsg>, PyFault>;
    /// `media_process_one(client, source, destination, message, state, source_mode, destination_mode, db)`
    fn process_one(&self, source: &TransferChannel, destination: &TransferChannel, message: &RouterMsg, state: &mut Value) -> Result<bool, PyFault>;
    /// `client.disconnect()` (best effort).
    fn disconnect(&self);
}

fn err(class: &str, text: impl Into<String>) -> PyFault {
    PyFault { class: class.into(), text: text.into(), seconds: 0 }
}

fn no_attr(v: &Value, attr: &str) -> PyFault {
    err("AttributeError", format!("'{}' object has no attribute '{attr}'", py_type_name(v)))
}

/// `vertical_mobile_load_state()`: the saved state with what every run needs (a saved state that is not an object fails, as there).
pub fn vertical_state_load(saved: Value) -> Result<Value, PyFault> {
    let Value::Object(mut state) = saved else { return Err(no_attr(&saved, "setdefault")) };
    state.entry("version").or_insert(json!(3));
    state.entry("source_channel_id").or_insert(Value::Null);
    state.entry("destination_channel_id").or_insert(Value::Null);
    state.entry("source_title").or_insert(json!(""));
    state.entry("destination_title").or_insert(json!(""));
    state.entry("items").or_insert(json!({}));
    Ok(Value::Object(state))
}

fn mode(answer: &str) -> &'static str {
    match py_strip(answer) {
        "1" => "VIDEO",
        "2" => "FILE",
        _ => "",
    }
}

/// `state["items"].get(key, {})`
fn saved_entry(state: &Value, key: &str) -> Result<Map<String, Value>, PyFault> {
    let items = &state["items"];
    let Some(items) = items.as_object() else { return Err(no_attr(items, "get")) };
    match items.get(key) {
        None => Ok(Map::new()),
        Some(Value::Object(e)) => Ok(e.clone()),
        Some(other) => Err(no_attr(other, "get")),
    }
}

/// `state["items"].setdefault(key, {})`
fn entry<'s>(state: &'s mut Value, key: &str) -> Result<&'s mut Map<String, Value>, PyFault> {
    let items = &mut state["items"];
    let Value::Object(items) = items else { return Err(no_attr(items, "setdefault")) };
    match items.entry(key).or_insert_with(|| json!({})) {
        Value::Object(e) => Ok(e),
        other => Err(err("TypeError", format!("'{}' object does not support item assignment", py_type_name(other)))),
    }
}

/// `vertical_mobile_mover_main()`, with the app's name and version for its banner.
pub fn vertical_mobile_mover_main<H: VerticalMoverHost>(host: &H, startup_errors: &[String], app: (&str, &str)) -> Result<(), PyFault> {
    let rule = "=".repeat(90);
    if !startup_errors.is_empty() {
        host.print(&rule);
        host.print(" TELEGRAM MEDIA MOVER — STARTUP ERROR");
        host.print(&rule);
        for problem in startup_errors {
            host.print(&format!("\n{problem}"));
        }
        host.input("\nPress Enter to close...")?;
        return Ok(());
    }
    host.print(&rule);
    host.print(&format!(" {} v{}", app.0, app.1));
    host.print(&rule);
    for line in [
        "\nThis mover ONLY processes vertical / portrait-style mobile videos.",
        "Horizontal / landscape videos are ignored.",
        "Orientation is checked after applying Telegram's rotation metadata.",
        "VIDEO -> VIDEO : Telegram-side copy, no full video download",
        "VIDEO -> FILE  : Telegram-side copy, no full video download",
        "FILE  -> FILE  : Telegram-side copy, no full video download",
        "FILE  -> VIDEO : temporary full download + re-upload is required",
    ] {
        host.print(line);
    }
    let source_mode = mode(&host.input("\nSOURCE type [1=VIDEO, 2=FILE]: ")?);
    if source_mode.is_empty() {
        host.print("Invalid source selection.");
        return Ok(());
    }
    let destination_mode = mode(&host.input("DESTINATION type [1=VIDEO, 2=FILE]: ")?);
    if destination_mode.is_empty() {
        host.print("Invalid destination selection.");
        return Ok(());
    }
    host.print("\nSelected:");
    host.print(&format!("  Source      : {source_mode} (vertical/mobile videos only)"));
    host.print(&format!("  Destination : {destination_mode}"));
    if source_mode == "FILE" && destination_mode == "VIDEO" {
        host.print("  NOTE        : FILE -> VIDEO requires downloading the source file temporarily and uploading it as VIDEO.");
    }
    let mut state = vertical_state_load(host.load_state())?;
    let mut logged_in = false;
    let result = run(host, &mut state, source_mode, destination_mode, &mut logged_in);
    let result = match result {
        Ok(()) => Ok(()),
        Err(e) if e.class == "KeyboardInterrupt" => {
            host.print("\nStopped by user. State has been saved where applicable.");
            Ok(())
        }
        Err(e) if ["CancelledError", "SystemExit", "GeneratorExit"].contains(&e.class.as_str()) => Err(e),
        // Python's handler reads the crash log's folder from `config`, which is the settings dict loaded above: the handler itself fails
        // there, before its FATAL ERROR lines (kept as Python has it).
        Err(_) => Err(no_attr(&json!({}), "MEDIA_MANAGER_STATE_DIR")),
    };
    if logged_in {
        host.disconnect();
    }
    result
}

fn run<H: VerticalMoverHost>(host: &H, state: &mut Value, source_mode: &str, destination_mode: &str, logged_in: &mut bool) -> Result<(), PyFault> {
    host.login()?;
    *logged_in = true;
    let (first, username) = host.get_me()?;
    let who = [first, username].into_iter().flatten().find(|n| !n.is_empty()).unwrap_or_else(|| "account".into());
    host.print(&format!("Logged in as: {who}"));
    // One catalog for the whole run: the destination is chosen by the same numbers, and may be the source itself.
    host.load_catalog()?;
    let source = host.choose_channel("SOURCE", true)?;
    let destination = host.choose_channel("DESTINATION", false)?;
    state["source_channel_id"] = json!(source.raw_id);
    state["destination_channel_id"] = json!(destination.raw_id);
    state["source_title"] = json!(source.title);
    state["destination_title"] = json!(destination.title);
    state["source_mode"] = json!(source_mode);
    state["destination_mode"] = json!(destination_mode);
    host.save_state(state);

    let rule = "=".repeat(90);
    host.print(&format!("\n{rule}"));
    host.print(" CONFIGURATION");
    host.print(&rule);
    host.print(&format!("Source             : {}", source.title));
    host.print(&format!("Destination        : {}", destination.title));
    host.print(&format!("Source media       : {source_mode}"));
    host.print(&format!("Destination media  : {destination_mode}"));
    host.print("Orientation filter : vertical / portrait only (rotation-aware)");
    host.print("Thumbnail          : Archive X playback snapshot");
    if source_mode == "VIDEO" && destination_mode == "VIDEO" {
        host.print("Video cover        : SAME Archive X playback snapshot");
    }
    host.print("Thumbnail position : immediately after destination media");
    host.print("Source deletion    : only after destination media + thumbnail verification");
    host.print("Same source/dest    : ALLOWED (destination is created as new messages)");
    if destination_mode == "VIDEO" {
        host.print("Metadata           : REUSE persisted Archive X catalogue; no Metadata & Assets rerun");
        host.print("Caption            : BUILT from persisted catalogue metadata");
    } else {
        host.print("Caption/text/link  : NOT copied");
    }
    if source_mode == "FILE" && destination_mode == "VIDEO" {
        host.print("Transfer method    : FULL TEMPORARY DOWNLOAD + VIDEO UPLOAD");
    } else {
        host.print("Transfer method    : TELEGRAM-SIDE MEDIA COPY + persisted metadata/caption + Archive X snapshot");
    }
    if !host.ask_yes_no("Proceed?", false)? {
        host.print("Cancelled. No Telegram messages were changed.");
        return Ok(());
    }

    let candidates = host.scan(&source, source_mode)?;
    if candidates.is_empty() {
        host.print("No matching source media found.");
        return Ok(());
    }
    let key_of = |m: &RouterMsg| media_mode_key(&source.marked, &destination.marked, &json!(m.msg.id), source_mode, destination_mode).map_err(|(class, text)| err(&class, text));
    host.print(&format!("\n{rule}"));
    host.print(" PROCESSING PLAN — VERTICAL / MOBILE-RECORDED VIDEOS");
    host.print(&rule);
    for (i, m) in candidates.iter().enumerate() {
        let saved = saved_entry(state, &key_of(m)?)?;
        let status = match saved.get("status") {
            None => "PENDING".to_string(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => return Err(err("ValueError", format!("Unknown format code 's' for object of type '{}'", py_type_name(other)))),
        };
        host.print(&format!("{:5}. msg={:<8} | {status:<20} | {}", i + 1, m.msg.id, m.msg.safe_video_name()));
    }
    if !host.ask_yes_no(&format!("Process {} item(s) now?", thousands(candidates.len() as i64)), false)? {
        host.print("Cancelled. Scan completed, but no Telegram messages were changed.");
        return Ok(());
    }

    let (mut moved, mut skipped, mut failed) = (0i64, 0i64, 0i64);
    let total = candidates.len();
    for (i, m) in candidates.iter().enumerate() {
        let index = i + 1;
        let key = key_of(m)?;
        let saved = saved_entry(state, &key)?;
        if saved.get("status") == Some(&json!("COMPLETE")) && saved.get("source_deleted").is_some_and(py_truthy) {
            skipped += 1;
            host.print(&format!("[{index}/{total}] msg={} already COMPLETE; skipping.", m.msg.id));
            continue;
        }
        host.print(&format!("\n{}", "-".repeat(112)));
        host.print(&format!("PROCESS {index}/{total} | source msg={} | {}", m.msg.id, m.msg.safe_video_name()));
        match host.process_one(&source, &destination, m, state) {
            Ok(true) => moved += 1,
            Ok(false) => {}
            Err(e) if ["KeyboardInterrupt", "CancelledError", "SystemExit", "GeneratorExit"].contains(&e.class.as_str()) => return Err(e),
            Err(e) => {
                let snapshots = e.class == "ContactSheetUnavailable";
                let entry = entry(state, &key)?;
                if snapshots {
                    skipped += 1;
                    entry.insert("status".into(), json!("NEEDS_SNAPSHOTS"));
                    entry.insert("needs_snapshots".into(), json!(true));
                    entry.insert("error".into(), json!(e.text));
                } else {
                    failed += 1;
                    entry.insert("status".into(), json!("ERROR"));
                    entry.insert("error".into(), json!(format!("{}: {}", e.class, e.text)));
                }
                host.save_state(state);
                host.print(&if snapshots { format!("  SKIPPED — NEEDS SNAPSHOTS: {}", e.text) } else { format!("  ERROR: {}: {}", e.class, e.text) });
                host.print("  Source retained. Continuing to next item.");
            }
        }
    }
    host.print(&format!("\n{rule}"));
    host.print(" MEDIA MOVER COMPLETE");
    host.print(&rule);
    host.print(&format!("Candidates found       : {}", thousands(total as i64)));
    host.print(&format!("Moved + source deleted : {}", thousands(moved)));
    host.print(&format!("Already complete       : {}", thousands(skipped)));
    host.print(&format!("Failed                 : {}", thousands(failed)));
    host.print(&format!("State file             : {}", host.state_file()));
    Ok(())
}
