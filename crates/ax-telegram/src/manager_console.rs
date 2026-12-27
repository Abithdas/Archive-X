//! The media manager's console and state files (`media_manager/telegram_media_manager.py`: `load_json`, `save_json`, `ask_yes_no`,
//! `load_channel_catalog`, `print_channel_catalog`, `choose_channel_from_catalog`, `choose_channel`, `print_main_menu`, `main`,
//! `candidate_session_paths`, `is_photo_message`, `source_thumbnail_name`).
//!
//! A state file is written to a temporary file and moved into place, six tries with a growing pause; when the file stays locked the
//! newest state goes to a `.latest` file beside it, which the next read prefers while it is the newer of the two. The settings file
//! is the vault's, encrypted, and the app reads and writes it. The channels are listed once per run, sorted and numbered, and every
//! choice uses those numbers.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use ax_config::pyfmt::{dumps_indent2, py_strip};
use ax_config::ConfigError;
use ax_core::text::casefold;
use serde_json::Value;

use crate::thumbnail_capture::PyError;

/// What the console asks of the app.
pub trait ConsoleHost {
    fn print(&self, line: &str);
    fn input(&self, prompt: &str) -> Result<String, PyError>;
    /// `time.sleep(seconds)`
    fn sleep(&self, seconds: f64);
    /// `MEDIA_MANAGER_DB.log(text, level)` when there is a database.
    fn db_log(&self, text: &str, level: &str);
    /// `encrypted_files.read_json(path, "archive-x-media-manager-v1", default)`
    fn read_config(&self, path: &Path, default: &Value) -> Value;
    /// `encrypted_files.write_json(path, data, "archive-x-media-manager-v1")`
    fn write_config(&self, path: &Path, data: &Value) -> Result<(), PyError>;
}

/// `path` with `extra` added to its name (`path.with_suffix(path.suffix + extra)`).
pub fn beside(path: &Path, extra: &str) -> PathBuf {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(extra);
    path.with_file_name(name)
}

fn mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn py_os(err: &std::io::Error, path: &Path) -> PyError {
    let e = ConfigError::os(err, path);
    (e.kind.to_string(), e.message)
}

/// `load_json(path, default)`: the newer of the file and its `.latest` that reads as JSON; a failed read is logged and the default
/// returned. `config` is whether this is the settings file.
pub fn load_json<H: ConsoleHost>(host: &H, path: &Path, default: Value, config: bool) -> Value {
    let sidecar = beside(path, ".latest");
    if config {
        let candidates: Vec<&Path> = [path, sidecar.as_path()].into_iter().filter(|p| p.exists()).collect();
        // max() keeps the first of equal times
        let Some(newest) = candidates.iter().copied().reduce(|best, c| if mtime(c) > mtime(best) { c } else { best }) else { return default };
        return host.read_config(newest, &default);
    }
    let mut candidates = vec![path.to_path_buf()];
    if sidecar.exists() {
        candidates.push(sidecar);
    }
    candidates.sort_by_key(|p| std::cmp::Reverse(mtime(p).unwrap_or(SystemTime::UNIX_EPOCH)));
    let mut last_error: Option<(String, String)> = None;
    for candidate in &candidates {
        if !candidate.exists() {
            continue;
        }
        match std::fs::read(candidate) {
            Err(e) => last_error = Some(py_os(&e, candidate)),
            Ok(bytes) => match String::from_utf8(bytes) {
                Err(e) => last_error = Some(("UnicodeDecodeError".into(), utf8_error_text(e.as_bytes(), e.utf8_error()))),
                Ok(text) => match serde_json::from_str(&text) {
                    Ok(v) => return v,
                    Err(e) => last_error = Some(("JSONDecodeError".into(), e.to_string())),
                },
            },
        }
    }
    if let Some((class, text)) = last_error {
        host.db_log(&format!("Telegram Media Manager state read failed for {}: {class}: {text}", path.display()), "WARN");
    }
    default
}

/// Python's words for bytes that are not UTF-8 (`'utf-8' codec can't decode byte 0xff in position 0: invalid start byte`).
fn utf8_error_text(bytes: &[u8], e: std::str::Utf8Error) -> String {
    let at = e.valid_up_to();
    let first = bytes[at];
    let head = "'utf-8' codec can't decode";
    match e.error_len() {
        None if bytes.len() - at > 1 => format!("{head} bytes in position {at}-{}: unexpected end of data", bytes.len() - 1),
        None => format!("{head} byte 0x{first:02x} in position {at}: unexpected end of data"),
        Some(_) if (0x80..0xc2).contains(&first) || first >= 0xf5 => format!("{head} byte 0x{first:02x} in position {at}: invalid start byte"),
        Some(_) => format!("{head} byte 0x{first:02x} in position {at}: invalid continuation byte"),
    }
}

/// `save_json(path, data)`
pub fn save_json<H: ConsoleHost>(host: &H, path: &Path, data: &Value, config: bool) -> Result<(), PyError> {
    if config {
        return host.write_config(path, data);
    }
    let payload = dumps_indent2(data, false);
    let tmp = beside(path, ".tmp");
    let sidecar = beside(path, ".latest");
    for attempt in 1..=6 {
        let tried = std::fs::write(&tmp, &payload).map_err(|e| (e, tmp.clone())).and_then(|_| std::fs::rename(&tmp, path).map_err(|e| (e, tmp.clone())));
        match tried {
            Ok(()) => {
                if sidecar.exists() {
                    let _ = std::fs::remove_file(&sidecar);
                }
                return Ok(());
            }
            Err((e, _)) if e.kind() == std::io::ErrorKind::PermissionDenied => host.sleep(0.25 * attempt as f64),
            Err(_) => host.sleep(0.15 * attempt as f64),
        }
    }
    // Antivirus or indexing can hold the main file a while: keep the newest state beside it instead of stopping the move.
    match std::fs::write(&sidecar, &payload) {
        Ok(()) => {
            host.print(&format!("  WARNING: state file is locked; saved latest state to {}", sidecar.display()));
            Ok(())
        }
        Err(e) => {
            let (class, text) = py_os(&e, &sidecar);
            host.db_log(&format!("Telegram Media Manager state sidecar save failed for {}: {class}: {text}", sidecar.display()), "WARN");
            Err((class, text))
        }
    }
}

/// `ask_yes_no(prompt, default)`: asks until the answer is empty (the default), yes or no.
pub fn ask_yes_no<H: ConsoleHost>(host: &H, prompt: &str, default: bool) -> Result<bool, PyError> {
    let suffix = if default { " [Y/n]: " } else { " [y/N]: " };
    loop {
        let answer = host.input(&format!("{prompt}{suffix}"))?;
        match py_strip(&answer).to_lowercase().as_str() {
            "" => return Ok(default),
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => host.print("Please enter Y or N."),
        }
    }
}

/// A channel of the account, as the dialog list gives it.
#[derive(Clone, Debug, PartialEq)]
pub struct DialogChannel {
    pub id: i64,
    /// A broadcast channel (not a group or a chat).
    pub broadcast: bool,
    pub title: Option<String>,
    pub username: Option<String>,
    /// The dialog's own name.
    pub dialog_name: Option<String>,
}

/// One numbered channel of the run's list.
#[derive(Clone, Debug, PartialEq)]
pub struct CatalogEntry {
    pub number: i64,
    pub id: i64,
    pub title: String,
    pub username: Option<String>,
}

/// `load_channel_catalog(client)` over the account's dialogs (`get_dialogs`; `None` for a dialog without an entity): the broadcast
/// channels, once each, sorted by folded title and id, numbered from 1.
pub fn load_channel_catalog<H: ConsoleHost>(host: &H, get_dialogs: impl FnOnce() -> Result<Vec<Option<DialogChannel>>, PyError>) -> Result<Vec<CatalogEntry>, PyError> {
    host.print("\nLoading Telegram channel list once...");
    let dialogs = get_dialogs()?;
    let mut seen = BTreeSet::new();
    let mut channels = Vec::new();
    for d in dialogs.iter().flatten() {
        if !d.broadcast || d.id == 0 || !seen.insert(d.id) {
            continue;
        }
        let title = [&d.title, &d.dialog_name].into_iter().flatten().find(|t| !t.is_empty()).cloned().unwrap_or_else(|| d.id.to_string());
        channels.push(CatalogEntry { number: 0, id: d.id, title, username: d.username.clone() });
    }
    if channels.is_empty() {
        return Err(("RuntimeError".into(), "No Telegram channels are available for selection.".into()));
    }
    channels.sort_by_key(|a| (casefold(&a.title), a.id));
    for (n, item) in channels.iter_mut().enumerate() {
        item.number = n as i64 + 1;
    }
    Ok(channels)
}

/// `print_channel_catalog(catalog, blocked_ids, source_id)`
pub fn print_channel_catalog<H: ConsoleHost>(host: &H, catalog: &[CatalogEntry], blocked: &BTreeSet<i64>, source_id: Option<i64>) {
    host.print("\nAVAILABLE CHANNELS");
    host.print("------------------");
    for item in catalog {
        let marker = match (blocked.contains(&item.id), source_id == Some(item.id)) {
            (true, true) => "  [SOURCE - DO NOT SELECT]",
            (true, false) => "  [ALREADY SELECTED - DO NOT SELECT]",
            _ => "",
        };
        let suffix = item.username.as_deref().filter(|u| !u.is_empty()).map(|u| format!("  @{u}")).unwrap_or_default();
        host.print(&format!(" {:3}. {}{suffix}{marker}", item.number, item.title));
    }
}

/// A channel opened by name or link (`client.get_entity(text)`).
#[derive(Clone, Debug, PartialEq)]
pub struct OpenedChannel {
    pub id: i64,
    pub title: Option<String>,
    pub username: Option<String>,
}

/// What was chosen: a channel of the list (its index) or one opened by name.
#[derive(Clone, Debug, PartialEq)]
pub enum Chosen {
    Listed(usize),
    Opened(OpenedChannel),
}

const STOPPING: [&str; 4] = ["CancelledError", "KeyboardInterrupt", "SystemExit", "GeneratorExit"];

/// `choose_channel_from_catalog(client, catalog, role, blocked_ids=, source_id=, show_catalog=)`. A number picks from the list; any
/// other answer is opened by `get_entity`, whose failure asks again. A blocked channel asks again.
pub fn choose_channel_from_catalog<H: ConsoleHost>(
    host: &H,
    get_entity: impl Fn(&str) -> Result<OpenedChannel, PyError>,
    catalog: &[CatalogEntry],
    role: &str,
    blocked: &BTreeSet<i64>,
    source_id: Option<i64>,
    show_catalog: bool,
) -> Result<Chosen, PyError> {
    let rule = "=".repeat(82);
    host.print(&format!("\n{rule}"));
    host.print(&format!(" {} CHANNEL SELECTION", role.to_uppercase()));
    host.print(&rule);
    host.print("Channel numbers are FIXED for this run.");
    if show_catalog {
        print_channel_catalog(host, catalog, blocked, source_id);
    } else {
        host.print("Use the SAME fixed channel numbers shown above.");
    }
    host.print("\nEnter the channel NUMBER, or type @username/channel link.");
    loop {
        let answer = crate::manager_progress::ask_nonempty(|p| host.input(p), &format!("{role} channel > "))?;
        let blocked_line = |id: i64, other: &str| {
            if source_id == Some(id) {
                format!("That is the SOURCE channel. Choose {other}.")
            } else {
                format!("That channel is already selected. Choose {other}.")
            }
        };
        if answer.chars().all(|c| c.is_ascii_digit()) {
            let number: i64 = answer.parse().unwrap_or(i64::MAX);
            let Some(index) = catalog.iter().position(|x| x.number == number) else {
                host.print(&format!("Enter a number from 1 to {}.", catalog.len()));
                continue;
            };
            let item = &catalog[index];
            if blocked.contains(&item.id) {
                host.print(&blocked_line(item.id, "a different number"));
                continue;
            }
            host.print(&format!("\nSelected {} channel: {} (number {number}, id {})", role.to_lowercase(), item.title, item.id));
            return Ok(Chosen::Listed(index));
        }
        match get_entity(&answer) {
            Ok(entity) => {
                if blocked.contains(&entity.id) {
                    host.print(&blocked_line(entity.id, "another channel"));
                    continue;
                }
                let name = [&entity.title, &entity.username].into_iter().flatten().find(|t| !t.is_empty()).cloned().unwrap_or_else(|| entity.id.to_string());
                host.print(&format!("\nSelected {} channel: {name} (id {})", role.to_lowercase(), entity.id));
                return Ok(Chosen::Opened(entity));
            }
            Err(e) if STOPPING.contains(&e.0.as_str()) => return Err(e),
            Err((class, text)) => host.print(&format!("Could not open channel: {class}: {text}")),
        }
    }
}

/// `choose_channel(client, role, exclude_id=, exclude_ids=)`: the older router's choice, from a list loaded for it.
pub fn choose_channel<H: ConsoleHost>(
    host: &H,
    get_entity: impl Fn(&str) -> Result<OpenedChannel, PyError>,
    get_dialogs: impl FnOnce() -> Result<Vec<Option<DialogChannel>>, PyError>,
    role: &str,
    exclude_id: Option<i64>,
    exclude_ids: &[i64],
) -> Result<(Vec<CatalogEntry>, Chosen), PyError> {
    let catalog = load_channel_catalog(host, get_dialogs)?;
    let mut blocked: BTreeSet<i64> = exclude_ids.iter().copied().collect();
    blocked.extend(exclude_id);
    let chosen = choose_channel_from_catalog(host, get_entity, &catalog, role, &blocked, exclude_id, true)?;
    Ok((catalog, chosen))
}

/// The jobs of the menu (`MODE_DESCRIPTIONS`).
pub const MODE_DESCRIPTIONS: [(&str, &str); 3] = [
    ("1", "Transfer job — VIDEO/FILE source to VIDEO/FILE destination with orientation, duplicate policy and multi-source channel processing"),
    ("2", "Duplicate job — scan source channels for duplicate pairs/items and move older copies to the selected trash channel"),
    ("3", "Channel cleanup — repair missing thumbnail/metadata captions and remove orphaned thumbnail/image messages"),
];

/// `print_main_menu()`
pub fn print_main_menu<H: ConsoleHost>(host: &H, version: &str) {
    let rule = "=".repeat(94);
    host.print(&format!("\n{rule}"));
    host.print(" TELEGRAM JOB MANAGER");
    host.print(&format!(" VERSION {version}"));
    host.print(&rule);
    host.print("Start by choosing the type of job. The transfer workflow then asks for media type,\norientation, source-channel count, and destination before any scan/download work begins.\n");
    for (k, v) in MODE_DESCRIPTIONS {
        host.print(&format!("  {k}. {v}"));
    }
    host.print("  0. Exit");
}

/// The job the menu chose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuJob {
    Transfer,
    Duplicate,
    Cleanup,
}

/// `main()`'s menu: the job to run, or none for Exit.
pub fn main_menu<H: ConsoleHost>(host: &H, version: &str) -> Result<Option<MenuJob>, PyError> {
    print_main_menu(host, version);
    loop {
        let choice = host.input("\nSelect module > ")?;
        match py_strip(&choice) {
            "0" => return Ok(None),
            "1" | "transfer" | "t" => return Ok(Some(MenuJob::Transfer)),
            "2" | "duplicate" | "d" => return Ok(Some(MenuJob::Duplicate)),
            "3" | "cleanup" | "c" => return Ok(Some(MenuJob::Cleanup)),
            _ => host.print("Invalid selection. Choose 0-3."),
        }
    }
}

/// `candidate_session_paths()`: the session file and the legacy one, once each by their resolved, lower-cased path.
pub fn candidate_session_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for p in paths {
        let abs = std::path::absolute(p).unwrap_or_else(|_| p.clone());
        let key = ax_config::pyfmt::resolve_path(&abs).unwrap_or(abs).to_string_lossy().to_lowercase();
        if seen.insert(key) {
            out.push(p.clone());
        }
    }
    out
}

/// `is_photo_message(message)`
pub fn is_photo_message(has_photo: bool) -> bool {
    has_photo
}

/// `source_thumbnail_name(message)`: the file's name, or nothing (no file, or no name).
pub fn source_thumbnail_name(file_name: Option<&str>) -> String {
    file_name.unwrap_or("").to_string()
}
