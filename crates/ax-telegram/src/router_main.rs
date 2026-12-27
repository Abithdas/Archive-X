//! The smart router's run (`media_manager/mm_smart_router.py`: `choose_router_destinations`, `smart_router_main`).
//!
//! One source and four destinations are chosen (all different), the source is scanned once, a dry run shows what would happen, and
//! after a confirmation each video not yet complete is moved by its classification: natively (vertical, main, missing thumbnail) or
//! converted. A video that needs snapshots is skipped, a timeout or any other failure is recorded and the batch goes on; the source
//! keeps every video that did not verify.

use std::collections::BTreeMap;

use ax_config::pyfmt::py_truthy;
use serde_json::{json, Map, Value};

use crate::duplicate_finder::{channel_display_name, Chan};
use crate::router_delivery::{py_str, CONTACT_SHEET_UNAVAILABLE};
use crate::smart_router::{classification_label, classify_record, load_router_state, print_router_dry_run, RouterScanStats, VideoRecord, DEST_ROLES};
use crate::thumbnail_capture::PyError;

/// What the run asks of the app.
pub trait RouterMainHost {
    /// `print(line)`
    fn print(&self, line: &str);
    /// `input(prompt)`
    fn input(&self, prompt: &str) -> Result<String, PyError>;
    /// `load_json(ROUTER_STATE_FILE, {})` (`None` when there is none).
    fn load_saved_state(&self) -> Option<Value>;
    /// `save_router_state(state)`
    fn save_state(&self, state: &Value) -> Result<(), PyError>;
    /// `ROUTER_STATE_FILE`
    fn state_file(&self) -> String;
    /// `login_and_get_client(load_json(CONFIG_FILE, {}))`
    fn login(&self) -> Result<(), PyError>;
    /// `client.get_me()`: the account's first name and username.
    fn get_me(&self) -> Result<(Option<String>, Option<String>), PyError>;
    /// `choose_channel(client, label, exclude_ids=)`
    fn choose_channel(&self, label: &str, exclude: Option<&[i64]>) -> Result<Chan, PyError>;
    /// `scan_source_router(client, source)`
    fn scan(&self, source: &Chan) -> Result<(Vec<VideoRecord>, RouterScanStats), PyError>;
    /// `time.strftime("%Y-%m-%dT%H:%M:%S")`
    fn now_text(&self) -> String;
    /// `process_native_pair(client, source, destination, record, entry, role, db)`
    fn process_native(&self, source: &Chan, destination: &Chan, record: &Map<String, Value>, entry: &mut Map<String, Value>, role: &str) -> Result<(), PyError>;
    /// `process_converted_or_fallback(client, source, destinations, record, entry, db)`
    fn process_converted(&self, source: &Chan, destinations: &[(String, Chan)], record: &Map<String, Value>, entry: &mut Map<String, Value>) -> Result<(), PyError>;
    /// `client.disconnect()`
    fn disconnect(&self) -> Result<(), PyError>;
}

/// `smart_router_main`'s keywords.
#[derive(Clone, Debug, Default)]
pub struct RouterOptions {
    /// `client_override is not None`: the caller's client, never logged in or disconnected here.
    pub has_client: bool,
    pub source: Option<Chan>,
    /// The destinations by role, in the caller's order.
    pub destinations: Option<Vec<(String, Chan)>>,
    pub auto_confirm: bool,
    pub disconnect_client: bool,
}

/// `DEST_ROLE_NAMES[role]`
fn role_name(role: &str) -> Result<&'static str, PyError> {
    DEST_ROLES.iter().find(|(r, _)| *r == role).map(|(_, n)| *n).ok_or_else(|| ("KeyError".to_string(), format!("'{role}'")))
}

/// `f"{n:,}"`
fn thousands(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 {
        format!("-{out}")
    } else {
        out
    }
}

/// `choose_router_destinations(client, source)`: the four destinations in role order, each different from the source and the ones
/// before it.
pub fn choose_router_destinations<H: RouterMainHost>(host: &H, source: &Chan) -> Result<Vec<(String, Chan)>, PyError> {
    let mut chosen = vec![];
    let mut selected = vec![source.id];
    for (role, name) in DEST_ROLES {
        let mut exclude = selected.clone();
        exclude.sort_unstable();
        exclude.dedup();
        let entity = host.choose_channel(&format!("DESTINATION — {name}"), Some(&exclude))?;
        selected.push(entity.id);
        chosen.push((role.to_string(), entity));
    }
    Ok(chosen)
}

fn banner<H: RouterMainHost>(host: &H, title: &str) {
    host.print(&format!("\n{}", "#".repeat(86)));
    host.print(title);
    host.print(&"#".repeat(86));
}

fn no_attr(v: &Value, attr: &str) -> PyError {
    ("AttributeError".into(), format!("'{}' object has no attribute '{attr}'", ax_config::pyfmt::py_type_name(v)))
}

/// The run once the account is logged in.
fn run<H: RouterMainHost>(host: &H, state: &mut Value, o: &RouterOptions) -> Result<(), PyError> {
    let (first, username) = host.get_me()?;
    let who = first.filter(|s| !s.is_empty()).or(username.filter(|s| !s.is_empty())).unwrap_or_else(|| "account".into());
    host.print(&format!("Logged in as: {who}"));
    banner(host, " STEP 1/5 — SOURCE CHANNEL");
    let source = match &o.source {
        Some(s) => s.clone(),
        None => host.choose_channel("SOURCE", None)?,
    };
    banner(host, " STEP 2/5 — DESTINATION CHANNELS");
    let destinations = match &o.destinations {
        Some(d) => d.clone(),
        None => {
            host.print("You will select four destinations in this order:");
            for (i, (_, name)) in DEST_ROLES.iter().enumerate() {
                host.print(&format!("  {}. {name}", i + 1));
            }
            choose_router_destinations(host, &source)?
        }
    };
    let ids: BTreeMap<&str, i64> = destinations.iter().map(|(r, c)| (r.as_str(), c.id)).collect();
    let mut distinct: Vec<i64> = ids.values().copied().collect();
    distinct.sort_unstable();
    distinct.dedup();
    if distinct.len() != ids.len() {
        return Err(("RuntimeError".into(), "All four destination channels must be different from each other.".into()));
    }
    if ids.values().any(|id| *id == source.id) {
        return Err(("RuntimeError".into(), "Source channel cannot also be a destination channel.".into()));
    }
    let source_title = channel_display_name(&source);
    let mut saved_dests = Map::new();
    for (role, entity) in &destinations {
        saved_dests.insert(role.clone(), json!({"id": entity.id, "title": channel_display_name(entity)}));
    }
    if let Value::Object(m) = state {
        m.insert("source_channel_id".into(), json!(source.id));
        m.insert("source_title".into(), json!(source_title));
        m.insert("destinations".into(), Value::Object(saved_dests));
    }
    host.save_state(state)?;
    host.print(&format!("\n{}", "=".repeat(86)));
    host.print(" CHANNEL CONFIGURATION");
    host.print(&"=".repeat(86));
    host.print(&format!("Source                : {source_title}"));
    for (role, entity) in &destinations {
        host.print(&format!("{:22}: {}", role_name(role)?, channel_display_name(entity)));
    }
    host.print("Mode                  : MOVE");
    host.print("Source deletion       : AFTER destination verification ONLY");
    host.print("Thumbnail requirement : CANONICAL DOCUMENT <video>.jpg");
    banner(host, " STEP 3/5 — SCAN");
    let (records, stats) = host.scan(&source)?;
    if records.is_empty() {
        host.print("\nNo video candidates found in the source channel.");
        return Ok(());
    }
    banner(host, " STEP 4/5 — DRY RUN");
    print_router_dry_run(&|l: &str| host.print(l), &records, state, &destinations, &stats)?;
    let items = |state: &Value| state.get("items").cloned().unwrap_or(Value::Null);
    let mut pending = vec![];
    for rec in &records {
        let entry = match &items(state) {
            Value::Object(m) => m.get(&rec.message_id.to_string()).cloned().unwrap_or_else(|| json!({})),
            other => return Err(no_attr(other, "get")),
        };
        let done = match &entry {
            Value::Object(e) => e.get("status").and_then(Value::as_str) == Some("COMPLETE") && e.get("source_deleted").is_some_and(py_truthy),
            other => return Err(no_attr(other, "get")),
        };
        if !done {
            pending.push(rec);
        }
    }
    if pending.is_empty() {
        host.print("\nEverything scanned is already complete according to the state file.");
        return Ok(());
    }
    banner(host, " STEP 5/5 — EXECUTION");
    let answer = if o.auto_confirm {
        "y".to_string()
    } else {
        let prompt = format!("\nProcess {} pending video(s)? This WILL delete source messages only after verification. [y/N]: ", thousands(pending.len() as i64));
        ax_config::pyfmt::py_strip(&host.input(&prompt)?).to_lowercase()
    };
    if answer != "y" && answer != "yes" {
        host.print("\nCancelled. No Telegram messages were changed.");
        return Ok(());
    }
    let (mut success, mut failed, mut skipped) = (0i64, 0i64, 0i64);
    for (index, rec) in pending.iter().enumerate() {
        let msg_id = rec.message_id;
        let key = msg_id.to_string();
        let Some(Value::Object(items_map)) = state.get_mut("items") else { return Err(no_attr(&items(state), "setdefault")) };
        let entry_value = items_map.entry(key.clone()).or_insert_with(|| json!({}));
        let Value::Object(entry) = entry_value else { return Err(no_attr(entry_value, "update")) };
        let status = entry.get("status").cloned().unwrap_or_else(|| json!("STARTED"));
        entry.insert("source_message_id".into(), json!(msg_id));
        entry.insert("source_filename".into(), json!(rec.filename));
        entry.insert("source_thumbnail_id".into(), json!(rec.thumbnail_id));
        entry.insert("category".into(), json!(classify_record(rec)));
        entry.insert("started_at".into(), json!(host.now_text()));
        entry.insert("status".into(), status);
        host.save_state(state)?;
        host.print(&format!("\n{}", "-".repeat(110)));
        let side = |v: Option<i64>| v.filter(|x| *x != 0).map(|x| x.to_string()).unwrap_or_else(|| "?".into());
        host.print(&format!(
            "PROCESS {}/{} | msg={msg_id} | {}x{} | {} | {}",
            index + 1,
            pending.len(),
            side(rec.width),
            side(rec.height),
            rec.orientation,
            rec.filename
        ));
        host.print(&format!("Classification: {}", classification_label(rec)));
        let record = rec.to_json().as_object().cloned().unwrap_or_default();
        let cat = classify_record(rec);
        let role = match cat {
            "VERTICAL" | "MAIN_STREAMABLE" | "MISSING_THUMBNAIL" => Some(cat),
            _ => None,
        };
        // The entry is the one in the state, as in Python: what a step writes to it is saved with the state.
        let Some(entry) = state["items"][&key].as_object_mut() else { unreachable!("the entry was made an object above") };
        let outcome = match role {
            Some(role) => match destinations.iter().find(|(r, _)| r == role) {
                Some((_, dest)) => host.process_native(&source, dest, &record, entry, role),
                None => Err(("KeyError".to_string(), format!("'{role}'"))),
            },
            None => host.process_converted(&source, &destinations, &record, entry),
        };
        let lines = match outcome {
            Ok(()) => {
                success += 1;
                None
            }
            Err(e) if e.0 == "KeyboardInterrupt" => return Err(e),
            Err((class, text)) if class == CONTACT_SHEET_UNAVAILABLE => {
                skipped += 1;
                entry.insert("status".into(), json!("NEEDS_SNAPSHOTS"));
                entry.insert("error".into(), json!(text));
                entry.insert("needs_snapshots".into(), json!(true));
                Some([format!("\n  SKIPPED — NEEDS SNAPSHOTS: {text}"), "  Source is untouched. The batch will continue with the next video.".into()])
            }
            Err((class, text)) if class == "TimeoutError" => {
                failed += 1;
                entry.insert("status".into(), json!("ERROR_TIMEOUT"));
                entry.insert("error".into(), json!(format!("{class}: {text}")));
                Some([format!("\n  TIMEOUT: {text}"), "  Source is untouched. Moving to next video.".into()])
            }
            Err((class, text)) => {
                failed += 1;
                entry.insert("status".into(), json!("ERROR"));
                entry.insert("error".into(), json!(format!("{class}: {text}")));
                Some([format!("\n  ERROR: {class}: {text}"), "  Source is retained unless the destination was already fully verified.".into()])
            }
        };
        if let Some(lines) = lines {
            host.save_state(state)?;
            for line in lines {
                host.print(&line);
            }
        }
    }
    let all_items: Vec<Value> = state.get("items").and_then(Value::as_object).map(|m| m.values().cloned().collect()).unwrap_or_default();
    let complete = all_items
        .iter()
        .filter(|i| i.get("status").and_then(Value::as_str) == Some("COMPLETE") && i.get("source_deleted").is_some_and(py_truthy))
        .count();
    let errors = all_items.iter().filter(|i| py_str(i.get("status").unwrap_or(&json!(""))).starts_with("ERROR")).count();
    host.print(&format!("\n{}", "=".repeat(86)));
    host.print("SMART ROUTER RUN COMPLETE");
    host.print(&"=".repeat(86));
    host.print(&format!("Messages scanned           : {}", thousands(stats.messages_scanned)));
    host.print(&format!("Videos found               : {}", thousands(stats.videos_found as i64)));
    host.print(&format!("Orphan images left         : {}", thousands(stats.orphan_images)));
    host.print(&format!("Processed successfully     : {}", thousands(success)));
    host.print(&format!("Failed items               : {}", thousands(failed)));
    host.print(&format!("Skipped — needs snapshots  : {}", thousands(skipped)));
    host.print(&format!("All-time source deletions  : {}", thousands(complete as i64)));
    host.print(&format!("State error records        : {}", thousands(errors as i64)));
    host.print(&format!("State file                 : {}", host.state_file()));
    host.print("\nSource deletion rule: destination VIDEO + native Telegram cover must verify first.");
    if failed != 0 {
        host.print("Failed items remain in the source and can be retried on the next run.");
    }
    Ok(())
}

/// `smart_router_main(client_override=, source_override=, destinations_override=, auto_confirm=, disconnect_client=)`. A state file
/// that is not an object fails before anything else, as in Python; every later failure is printed and ends the run.
pub fn smart_router_main<H: RouterMainHost>(host: &H, o: &RouterOptions) -> Result<(), PyError> {
    host.print(&"=".repeat(86));
    host.print(" TELEGRAM SMART VIDEO ROUTER / MIGRATOR");
    host.print(&"=".repeat(86));
    for line in [
        "\nWorkflow:",
        "  1. Scan the source channel once, oldest -> newest.",
        "  2. Detect thumbnails using your existing VIDEO -> THUMBNAIL rules.",
        "  3. Route vertical videos to the vertical destination.",
        "  4. Route normal streamable pairs to the main destination.",
        "  5. Route normal streamable videos with no thumbnail to missing-thumbnail destination and generate one.",
        "  6. Attempt conversion for file/document videos; success -> main/vertical, failure -> file destination.",
        "  7. Verify destination VIDEO + native Telegram cover; no separate thumbnail message is posted.",
        "  8. ONLY after verification, delete source video + source thumbnail.",
        "  9. Failed items stay in source and are retried next run.\n",
    ] {
        host.print(line);
    }
    let mut state = load_router_state(host.load_saved_state())?;
    let mut logged_in = o.has_client;
    let result = (|| {
        if !o.has_client {
            host.login()?;
            logged_in = true;
        }
        run(host, &mut state, o)
    })();
    match result {
        Ok(()) => {}
        Err((class, _)) if class == "KeyboardInterrupt" => host.print("\nStopped by user. State has been saved; verified items remain resumable."),
        Err((class, text)) => host.print(&format!("\nFATAL ERROR: {class}: {text}")),
    }
    if logged_in && o.disconnect_client && !o.has_client {
        let _ = host.disconnect();
    }
    Ok(())
}
