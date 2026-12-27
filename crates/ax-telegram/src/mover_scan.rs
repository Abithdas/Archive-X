//! The vertical mover's source scan (`media_manager/mm_vertical_mover.py`: `vertical_mobile_is_candidate`, `is_document_video_message`,
//! `vertical_mobile_scan`, `_vertical_mobile_scan_impl`; `telegram_media_manager.py`: `is_transient_telegram_connection_error`;
//! `engines/media_utils.py`: `is_video_message`).
//!
//! The source is read oldest first in windows of 200 messages, so a dropped connection resumes above the last message read and a
//! FloodWait waits and resumes. Only video bytes' metadata is read; nothing is downloaded.

use ax_config::pyfmt::py_strip;

use crate::media_manager::{path_name, VIDEO_EXTENSIONS};
use crate::send_retry::{flood_wait_seconds, Fault};
use crate::smart_router::{effective_orientation, RouterMsg};
use crate::thumbnail_capture::PyError;
use crate::vertical_archiver::get_video_dimensions;

/// Messages read per window.
pub const SCAN_BATCH_SIZE: i64 = 200;

/// A Python exception as the scan sees it: its class, its text, and the FloodWait seconds it carries (`exc.seconds`).
#[derive(Clone, Debug, PartialEq)]
pub struct PyFault {
    pub class: String,
    pub text: String,
    pub seconds: i64,
}

impl std::fmt::Display for PyFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl Fault for PyFault {
    fn seconds(&self) -> i64 {
        self.seconds
    }
}

impl From<PyError> for PyFault {
    fn from((class, text): PyError) -> Self {
        PyFault { class, text, seconds: 0 }
    }
}

/// The classes Python's `isinstance(exc, (ConnectionError, TimeoutError, asyncio.TimeoutError, OSError))` takes.
const CONNECTION_CLASSES: [&str; 16] = [
    "ConnectionError",
    "TimeoutError",
    "OSError",
    "BrokenPipeError",
    "ConnectionAbortedError",
    "ConnectionRefusedError",
    "ConnectionResetError",
    "FileNotFoundError",
    "FileExistsError",
    "PermissionError",
    "BlockingIOError",
    "ChildProcessError",
    "InterruptedError",
    "IsADirectoryError",
    "NotADirectoryError",
    "ProcessLookupError",
];

/// `is_transient_telegram_connection_error(exc)`: a socket failure that is safe to retry, by its class or its text.
pub fn is_transient_connection_error(class: &str, text: &str) -> bool {
    if CONNECTION_CLASSES.contains(&class) || class == "IOError" || class == "socket.timeout" {
        return true;
    }
    let text = text.to_lowercase();
    [
        "server closed the connection",
        "semaphore timeout",
        "winerror 121",
        "winerror 64",
        "connection reset",
        "connection aborted",
        "connection lost",
        "timed out",
        "timeout",
        "broken pipe",
        "cannot connect",
    ]
    .iter()
    .any(|m| text.contains(m))
}

fn video_suffix(name: &str) -> bool {
    let (_, suffix) = ax_core::split_names::stem_suffix(path_name(name));
    VIDEO_EXTENSIONS.contains(&suffix.to_lowercase().as_str())
}

/// The document's attribute type names: the message's document, else its media's (the scan reads them from the same place).
fn document_classes(m: &RouterMsg) -> Option<Vec<String>> {
    m.msg
        .document
        .clone()
        .or_else(|| (!m.dims.media_document.is_empty()).then(|| m.dims.media_document.iter().map(|a| a.class.clone()).collect()))
}

/// `media_utils.is_video_message(message)`: a video; or a document with Telegram's video attribute, a video type, or a video's name.
/// The document's type is the file's.
pub fn is_video_message(m: &RouterMsg) -> bool {
    if m.msg.video {
        return true;
    }
    let Some(classes) = document_classes(m) else { return false };
    if classes.iter().any(|c| c == "DocumentAttributeVideo") {
        return true;
    }
    let file = m.msg.file.as_ref();
    let mime = file.and_then(|f| f.mime.as_deref()).filter(|s| !s.is_empty()).unwrap_or("");
    if py_strip(mime).to_lowercase().starts_with("video/") {
        return true;
    }
    let name = py_strip(file.and_then(|f| f.name.as_deref()).unwrap_or(""));
    !name.is_empty() && video_suffix(name)
}

/// `is_document_video_message(message)`: a document that is a video by its type, its name or Telegram's video attribute.
pub fn is_document_video_message(m: &RouterMsg) -> bool {
    let Some(classes) = &m.msg.document else { return false };
    let file = m.msg.file.as_ref();
    let mime = file.and_then(|f| f.mime.as_deref()).unwrap_or("").to_lowercase();
    let name = file.and_then(|f| f.name.as_deref()).unwrap_or("").to_lowercase();
    if mime.starts_with("video/") || video_suffix(&name) {
        return true;
    }
    classes.iter().any(|c| c == "DocumentAttributeVideo")
}

/// `vertical_mobile_is_candidate(message, source_mode, orientation)`: the representation asked for (`FILE`: a document video that is
/// not a native one; `VIDEO`: a native video; anything else: any video) in the orientation asked for (`VERTICAL` by default,
/// `HORIZONTAL`, or `BOTH`).
pub fn vertical_mobile_is_candidate(m: &RouterMsg, source_mode: Option<&str>, orientation: Option<&str>) -> bool {
    let representation = match source_mode {
        Some("FILE") => is_document_video_message(m) && !m.msg.video,
        Some("VIDEO") => m.msg.video,
        _ => is_video_message(m),
    };
    if !representation {
        return false;
    }
    let orientation = orientation.filter(|o| !o.is_empty()).unwrap_or("VERTICAL").to_uppercase();
    if orientation == "BOTH" {
        return true;
    }
    let (actual, ..) = effective_orientation(m);
    actual != "UNKNOWN" && actual == orientation
}

/// What the scan asks of the app.
pub trait MoverScanHost {
    /// `print(line, end=end)`
    fn print(&self, line: &str, end: &str);
    /// `time.monotonic()`
    fn monotonic(&self) -> f64;
    /// `client.is_connected()`
    fn is_connected(&self) -> bool;
    /// `connect_with_retry(client, label=label)`
    fn connect_with_retry(&self, label: &str) -> Result<(), PyFault>;
    /// `client.iter_messages(source, reverse=True, min_id=, limit=)`: the messages it gave (`None` for an empty one), then the error
    /// that stopped it, if one did.
    fn iter_messages(&self, min_id: i64, limit: i64) -> (Vec<Option<RouterMsg>>, Option<PyFault>);
    /// `client.disconnect()`
    fn disconnect(&self) -> Result<(), PyFault>;
    /// `asyncio.sleep(seconds)`
    fn sleep(&self, seconds: f64);
    /// `_transfer_timing.TIMER.flood(seconds)`
    fn flood(&self, seconds: i64);
    /// `ON_EMPTY_SCAN(client, source, source_mode, MOVER_ANY_ORIENTATION)`, when the app set one.
    fn on_empty_scan(&self) -> Option<Result<(), PyFault>>;
}

/// `f"{n:,}"`
pub fn thousands(n: i64) -> String {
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

/// `f"{x:,.0f}"`: rounded half to even, as Python formats it.
fn thousands_f0(x: f64) -> String {
    let rounded = format!("{x:.0}");
    match rounded.parse::<i64>() {
        Ok(n) if rounded != "-0" => thousands(n),
        _ => rounded,
    }
}

/// `vertical_mobile_scan(client, source, source_mode)`: the source's videos of the mode asked for that are portrait, oldest first; when
/// none is found, the app's empty-scan diagnostics run (a failure there is only printed).
pub fn vertical_mobile_scan<H: MoverScanHost>(host: &H, source_mode: &str, any_orientation: bool) -> Result<Vec<RouterMsg>, PyFault> {
    let found = scan(host, source_mode, any_orientation)?;
    if found.is_empty() {
        if let Some(Err(e)) = host.on_empty_scan() {
            host.print(&format!("[SCAN] diagnostics failed: {}: {}", e.class, e.text), "\n");
        }
    }
    Ok(found)
}

fn scan<H: MoverScanHost>(host: &H, source_mode: &str, any_orientation: bool) -> Result<Vec<RouterMsg>, PyFault> {
    let p = |line: &str| host.print(line, "\n");
    p(&format!("\n{}", "=".repeat(90)));
    p(" SOURCE SCAN — VERTICAL / MOBILE-RECORDED VIDEOS ONLY");
    p(&"=".repeat(90));
    p("Order              : OLDEST -> NEWEST");
    p(&format!("Source media       : {source_mode}"));
    p("Selection          : PORTRAIT / VERTICAL only (rotation-aware)");
    p("Full video download : NO during scan");
    p("Connection mode    : RESUMABLE — socket errors resume from last message");
    p("");
    let started = host.monotonic();
    let mut last_print = started;
    let (mut scanned, mut videos, mut candidates_found, mut unknown, mut reconnects) = (0i64, 0i64, 0i64, 0i64, 0i64);
    let mut candidates = vec![];
    let mut last_id = 0i64;
    loop {
        let mut received = 0i64;
        let failure = (|| -> Result<(), PyFault> {
            if !host.is_connected() {
                reconnects += 1;
                host.connect_with_retry(&format!("scan reconnect #{reconnects}"))?;
            }
            let (messages, error) = host.iter_messages(last_id, SCAN_BATCH_SIZE);
            for message in messages {
                received += 1;
                scanned += 1;
                let Some(message) = message else { continue };
                last_id = message.msg.id;
                let is_source_video = if source_mode == "VIDEO" { message.msg.video } else { is_document_video_message(&message) && !message.msg.video };
                if is_source_video {
                    videos += 1;
                    let d = get_video_dimensions(&message.dims);
                    let known = d.width.is_some_and(|w| w != 0) && d.height.is_some_and(|h| h != 0);
                    if !known && !any_orientation {
                        unknown += 1;
                    } else if vertical_mobile_is_candidate(&message, Some(source_mode), None) {
                        candidates_found += 1;
                        candidates.push(message);
                    }
                }
                let now = host.monotonic();
                if now - last_print >= 1.0 {
                    let elapsed = (now - started).max(0.001);
                    let speed = scanned as f64 / elapsed;
                    host.print(
                        &format!(
                            "\r[SCAN] Messages: {} | Videos: {} | Vertical/mobile: {} | Unknown dimensions: {} | Last msg: {last_id} | Speed: {} msg/s",
                            thousands(scanned),
                            thousands(videos),
                            thousands(candidates_found),
                            thousands(unknown),
                            thousands_f0(speed)
                        ),
                        "",
                    );
                    last_print = now;
                }
            }
            match error {
                Some(e) => Err(e),
                None => Ok(()),
            }
        })();
        match failure {
            Ok(()) => {
                if received < SCAN_BATCH_SIZE {
                    break;
                }
            }
            Err(e) => {
                let wait = flood_wait_seconds(&e);
                if wait != 0 {
                    host.flood(wait);
                    let wait = wait.saturating_add(2);
                    p(&format!("\n[SCAN] Telegram rate limit. Waiting {wait}s and resuming from msg {last_id}..."));
                    host.sleep(wait as f64);
                    continue;
                }
                if !is_transient_connection_error(&e.class, &e.text) {
                    return Err(e);
                }
                reconnects += 1;
                p(&format!("\n[SCAN] Telegram connection dropped at msg {last_id}: {}: {}", e.class, e.text));
                p("[SCAN] No scan data is discarded. Reconnecting and resuming...");
                let _ = host.disconnect();
                host.sleep(10.min(2 + reconnects) as f64);
                host.connect_with_retry(&format!("scan reconnect #{reconnects}"))?;
            }
        }
    }
    let elapsed = (host.monotonic() - started).max(0.001) as i64;
    p(&format!(
        "\r[SCAN COMPLETE] Messages: {} | Videos: {} | Vertical/mobile: {} | Unknown dimensions: {} | Elapsed: {:02}:{:02} | Reconnects: {}",
        thousands(scanned),
        thousands(videos),
        thousands(candidates_found),
        thousands(unknown),
        elapsed / 60,
        elapsed % 60,
        thousands(reconnects)
    ));
    Ok(candidates)
}
