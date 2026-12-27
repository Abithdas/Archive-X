//! Smart Auto and the workflow dispatch (`media_manager/telegram_media_manager.py`: `unified_smart_auto_main`, `run_workflow`,
//! `WORKFLOWS`).
//!
//! Smart Auto logs in once, chooses the source, the four routing destinations, the repair channel and the trash from one catalog (none
//! may repeat an earlier choice), asks once, then runs the router, the organizer and the duplicate finder on that one session, each
//! told not to ask and not to disconnect. The dispatch maps a workflow's mode to its entry, and only the content mover (`1`) moves
//! videos of any orientation.

use std::collections::BTreeSet;

use crate::duplicate_finder::{channel_display_name, Chan};
use crate::thumbnail_capture::PyError;

/// The routing destinations' roles, in the order they are chosen (`DEST_MAIN`, `DEST_MISSING`, `DEST_VERTICAL`, `DEST_FILE`), with the
/// names they are chosen by (`DEST_ROLE_NAMES`).
pub const ROLES: [(&str, &str); 4] =
    [("MAIN_STREAMABLE", "MAIN STREAMABLE"), ("MISSING_THUMBNAIL", "MISSING THUMBNAIL"), ("VERTICAL", "VERTICAL"), ("NON_STREAMABLE_FILE", "NON-STREAMABLE FILE")];

/// The workflows by mode, with their names (`WORKFLOWS`).
pub const WORKFLOWS: [(&str, &str); 9] = [
    ("TRANSFER", "Transfer job"),
    ("DUPLICATE", "Duplicate job"),
    ("CLEANUP", "Channel cleanup"),
    ("AUTO", "Smart Auto — all Telegram workflows"),
    ("1", "Content mover (any orientation)"),
    ("2", "Vertical/mobile mover"),
    ("3", "Channel organizer"),
    ("4", "Duplicate finder"),
    ("5", "Smart router"),
];

/// The channels Smart Auto chose.
#[derive(Clone, Debug, PartialEq)]
pub struct AutoChannels {
    pub source: Chan,
    /// One per role of [`ROLES`], in that order.
    pub destinations: Vec<(&'static str, Chan)>,
    pub repair: Chan,
    pub trash: Chan,
}

/// What Smart Auto asks of the app. The three phases are the entries already ported, run with these channels on the same session.
pub trait SmartAutoHost {
    fn print(&self, line: &str);
    fn login(&self) -> Result<(), PyError>;
    /// `client.get_me()`: the account's first name and username.
    fn get_me(&self) -> Result<(Option<String>, Option<String>), PyError>;
    fn load_catalog(&self) -> Result<(), PyError>;
    /// `choose_channel_from_catalog(client, catalog, label, blocked_ids=, source_id=, show_catalog=)`
    fn choose_channel(&self, label: &str, blocked: &BTreeSet<i64>, source_id: Option<i64>, show_catalog: bool) -> Result<Chan, PyError>;
    fn ask_yes_no(&self, prompt: &str, default: bool) -> Result<bool, PyError>;
    /// `smart_router_main(client_override=, source_override=, destinations_override=, auto_confirm=True, disconnect_client=False)`
    fn smart_router(&self, channels: &AutoChannels) -> Result<(), PyError>;
    /// `telegram_channel_organizer_main(... repair_override=, trash_override=, auto_confirm=True, disconnect_client=False)`
    fn organizer(&self, channels: &AutoChannels) -> Result<(), PyError>;
    /// `duplicate_finder_main(... trash_override=, auto_confirm=True, disconnect_client=False)`
    fn duplicate_finder(&self, channels: &AutoChannels) -> Result<(), PyError>;
    /// `client.disconnect()`; its failure is noted and ignored.
    fn disconnect(&self);
}

fn banner<H: SmartAutoHost>(host: &H, ch: char, title: &str) {
    let rule = ch.to_string().repeat(100);
    host.print(&format!("\n{rule}"));
    host.print(title);
    host.print(&rule);
}

/// `unified_smart_auto_main()`
pub fn unified_smart_auto_main<H: SmartAutoHost>(host: &H) -> Result<(), PyError> {
    let rule = "=".repeat(100);
    host.print(&rule);
    host.print(" TELEGRAM TRANSFER MANAGER — SMART AUTO");
    host.print(&rule);
    host.print("One guided workflow: smart routing + vertical/mobile handling +");
    host.print("missing-thumbnail/orphan repair + duplicate cleanup.");
    host.print("Safety: every destructive action remains COPY -> VERIFY -> DELETE.");
    let mut logged_in = false;
    let result = run(host, &mut logged_in);
    if let Err(e) = &result {
        if e.0 == "KeyboardInterrupt" {
            host.print("\nStopped by user. Verified completed items remain resumable.");
        }
    }
    if logged_in {
        host.disconnect();
    }
    result
}

fn run<H: SmartAutoHost>(host: &H, logged_in: &mut bool) -> Result<(), PyError> {
    host.login()?;
    *logged_in = true;
    let (first, username) = host.get_me()?;
    let who = [first, username].into_iter().flatten().find(|n| !n.is_empty()).unwrap_or_else(|| "account".into());
    host.print(&format!("\nLogged in as: {who}"));
    host.load_catalog()?;
    host.print("\nChannel list loaded ONCE. Channel numbers remain fixed for this run.");

    let source = host.choose_channel("SOURCE", &BTreeSet::new(), None, true)?;
    let mut selected = BTreeSet::from([source.id]);
    host.print("\nSMART ROUTING DESTINATIONS");
    host.print("  MAIN       = normal streamable videos");
    host.print("  MISSING    = streamable videos without thumbnails");
    host.print("  VERTICAL   = portrait / mobile videos");
    host.print("  FILE       = conversion-failed / non-streamable fallback");
    let mut destinations = Vec::new();
    for (role, name) in ROLES {
        let entity = host.choose_channel(&format!("DESTINATION — {name}"), &selected, Some(source.id), false)?;
        selected.insert(entity.id);
        destinations.push((role, entity));
    }
    let repair = host.choose_channel("REPAIR DESTINATION", &selected, Some(source.id), false)?;
    selected.insert(repair.id);
    let trash = host.choose_channel("TRASH DESTINATION", &selected, Some(source.id), false)?;
    let channels = AutoChannels { source, destinations, repair, trash };

    banner(host, '=', " SMART AUTO CONFIGURATION");
    let name = |c: &Chan| channel_display_name(c);
    let d = &channels.destinations;
    host.print(&format!("Source                 : {}", name(&channels.source)));
    host.print(&format!("Main destination      : {}", name(&d[0].1)));
    host.print(&format!("Missing-thumbnail     : {}", name(&d[1].1)));
    host.print(&format!("Vertical/mobile       : {}", name(&d[2].1)));
    host.print(&format!("Non-streamable FILE   : {}", name(&d[3].1)));
    host.print(&format!("Repair destination    : {}", name(&channels.repair)));
    host.print(&format!("Trash destination     : {}", name(&channels.trash)));
    host.print("\nThe single approval below enables all phases. Failed items stay in source.");
    if !host.ask_yes_no("Start Smart Auto? This may delete source messages after verification.", false)? {
        host.print("Cancelled. No Telegram messages were changed.");
        return Ok(());
    }
    banner(host, '#', " PHASE 1/3 — SMART ROUTING / CONTENT MOVES");
    host.smart_router(&channels)?;
    banner(host, '#', " PHASE 2/3 — THUMBNAIL / ORPHAN ORGANIZER");
    host.organizer(&channels)?;
    banner(host, '#', " PHASE 3/3 — DUPLICATE CLEANUP");
    host.duplicate_finder(&channels)?;
    banner(host, '=', " SMART AUTO COMPLETE");
    host.print("All Telegram transfer workflows were processed through one shared session.");
    host.print("Verified failures remain in the source for a later retry.");
    Ok(())
}

/// The entry a workflow runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    TransferJob,
    DuplicateFinder,
    ChannelCleanup,
    SmartAuto,
    VerticalMover,
    ChannelOrganizer,
    SmartRouter,
}

/// What `run_workflow(mode)` runs: the entry, whether the mover takes videos of any orientation (`MOVER_ANY_ORIENTATION`, put back
/// afterwards), and the line printed before it. An unknown mode is Python's ValueError.
pub fn workflow_entry(mode: &str) -> Result<(Entry, bool, Option<&'static str>), PyError> {
    let entry = match mode {
        "TRANSFER" => Entry::TransferJob,
        "DUPLICATE" | "4" => Entry::DuplicateFinder,
        "CLEANUP" => Entry::ChannelCleanup,
        "AUTO" => Entry::SmartAuto,
        "1" | "2" => Entry::VerticalMover,
        "3" => Entry::ChannelOrganizer,
        "5" => Entry::SmartRouter,
        _ => return Err(("ValueError".into(), format!("Unknown workflow {mode}"))),
    };
    let any = mode == "1";
    Ok((entry, any, any.then_some("Content mover: VIDEO/FILE mover for videos of ANY orientation.")))
}
