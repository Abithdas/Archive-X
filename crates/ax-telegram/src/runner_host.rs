//! The Media Manager runner's view of the app (`core/media_deps.py`: `summary_lines`; `media_manager/runner.py`: what
//! `_load_module` gives the manager, and `_diagnose_source`).
//!
//! The preflight is the dependency check as JSON (`media_deps.preflight()`): `python`, `telethon`/`av`/`pillow`/`cryptg`
//! (`ok`, `error`, `version`), `ffmpeg`/`ffprobe` (`ok`, `path`), `thumbnails_ok`, `install_command`.

use ax_config::pyfmt::py_truthy;
use serde_json::{json, Value};

use crate::mover_scan::{thousands, PyFault};
use crate::router_delivery::py_str;

fn ok(item: &Value) -> bool {
    py_truthy(&item["ok"])
}

fn text(v: &Value) -> String {
    py_str(v)
}

/// `summary_lines(preflight)`: the dependency check as the manager prints it.
pub fn summary_lines(p: &Value) -> Vec<String> {
    let row = |label: &str, item: &Value| {
        let state = if ok(item) {
            let detail = [&item["version"], &item["path"]].into_iter().find(|v| py_truthy(v)).map(text).unwrap_or_default();
            format!("OK {detail}").trim().to_string()
        } else {
            "MISSING".into()
        };
        format!("  {label:<9} {state}")
    };
    let missing = json!({"ok": false});
    let cryptg = p.get("cryptg").unwrap_or(&missing);
    let mut lines = vec![
        format!("Dependency check (Python: {})", text(&p["python"])),
        row("Telethon", &p["telethon"]),
        row("PyAV", &p["av"]),
        row("Pillow", &p["pillow"]),
        row("cryptg", cryptg),
        row("FFmpeg", &p["ffmpeg"]),
        row("FFprobe", &p["ffprobe"]),
    ];
    for (key, label) in [("telethon", "Telethon"), ("av", "PyAV"), ("pillow", "Pillow")] {
        if !ok(&p[key]) {
            lines.push(format!("  {label} import error: {}", text(&p[key]["error"])));
        }
    }
    if p.get("cryptg").and_then(|c| c.get("ok")) == Some(&Value::Bool(false)) {
        lines.push("  cryptg is optional; installing it can reduce Telethon crypto CPU overhead during heavy media transfers.".into());
    }
    if !(ok(&p["telethon"]) && ok(&p["av"]) && ok(&p["pillow"])) {
        lines.push("  Fix: close the app and run Setup-And-Run.ps1; it installs only missing packages and does not reinstall healthy PyAV.".into());
    }
    if !ok(&p["av"]) {
        lines.push("  PyAV is unavailable; internal media features will use external FFmpeg only for operations PyAV cannot perform.".into());
    }
    if !ok(&p["ffmpeg"]) {
        lines.push("  External FFmpeg fallback is unavailable; core PyAV media operations remain available when PyAV is healthy.".into());
    }
    lines
}

/// Why thumbnails cannot be made, when the preflight says so (`thumbnails_unavailable_reason`).
pub fn thumbnails_unavailable_reason(p: &Value) -> Option<String> {
    if py_truthy(&p["thumbnails_ok"]) {
        return None;
    }
    let parts: Vec<(&str, &str)> = [("PyAV", "av"), ("Pillow", "pillow")].into_iter().filter(|(_, k)| !ok(&p[*k])).collect();
    let missing: Vec<&str> = parts.iter().map(|(name, _)| *name).collect();
    let errors: Vec<String> = parts.iter().map(|(_, k)| text(&p[*k]["error"])).collect();
    Some(format!(
        "thumbnail generation unavailable: {} not available/healthy in this Python ({}). Fix: {}",
        missing.join(" and "),
        errors.join("; "),
        text(&p["install_command"])
    ))
}

/// The errors the manager stops on at start (`startup_errors`): Telethon that cannot be imported.
pub fn startup_errors(p: &Value) -> Vec<String> {
    if ok(&p["telethon"]) {
        return vec![];
    }
    vec![format!("Telethon cannot be imported: {}. Fix: {}", text(&p["telethon"]["error"]), text(&p["install_command"]))]
}

/// `os.path.dirname` (POSIX).
pub fn posix_dirname(path: &str) -> &str {
    let head = &path[..path.rfind('/').map(|i| i + 1).unwrap_or(0)];
    if !head.is_empty() && head.chars().any(|c| c != '/') {
        head.trim_end_matches('/')
    } else {
        head
    }
}

/// `PATH` with the folders of the FFmpeg and FFprobe the app found put first, each when it is not on it already. `dirname` is the
/// platform's `os.path.dirname`; `sep` is `os.pathsep`.
pub fn path_with_tools(p: &Value, path: &str, sep: &str, dirname: impl Fn(&str) -> &str) -> String {
    let mut path = path.to_string();
    for tool in ["ffmpeg", "ffprobe"] {
        let tool_path = text(&p[tool]["path"]);
        if !py_truthy(&p[tool]["path"]) {
            continue;
        }
        let folder = dirname(&tool_path);
        if !folder.is_empty() && !path.split(sep).any(|part| part == folder) {
            path = format!("{folder}{sep}{path}");
        }
    }
    path
}

/// A message as the source diagnostics see it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiagMessage {
    /// `message.video`: a native video.
    pub video: bool,
    /// `is_video_message(message)`
    pub is_video: bool,
    /// `is_image_message(message)`
    pub is_image: bool,
    /// `message.media`
    pub media: bool,
    /// `get_video_dimensions(message)`
    pub width: i64,
    pub height: i64,
}

/// Where the diagnostics log their finding (`db.log(text, level)`).
pub type DbLog<'a> = &'a mut dyn FnMut(&str, &str);

/// The most messages the diagnostics read.
pub const DIAGNOSE_LIMIT: usize = 50_000;

/// `_diagnose_source(client, source, source_mode, any_orientation)`: why a scan selected nothing, from the source's first
/// [`DIAGNOSE_LIMIT`] messages (the caller asks for no more). A channel that cannot be read is said so, and nothing is logged.
pub fn diagnose_source(
    print: &mut dyn FnMut(&str),
    db_log: Option<DbLog<'_>>,
    title: &str,
    id: Option<&str>,
    messages: impl IntoIterator<Item = Result<DiagMessage, PyFault>>,
    source_mode: &str,
    any_orientation: bool,
) {
    print("");
    print("SOURCE DIAGNOSTICS (why nothing was selected)");
    print(&format!("  Channel            : {title} (id {})", id.unwrap_or("?")));
    let (mut read, mut native, mut files, mut images, mut other, mut no_dims, mut portrait) = (0, 0, 0, 0, 0, 0, 0);
    for m in messages.into_iter().take(DIAGNOSE_LIMIT) {
        let m = match m {
            Ok(m) => m,
            Err(e) => {
                print(&format!("  Could not read the channel: {}: {}", e.class, e.text));
                return;
            }
        };
        read += 1;
        if m.video {
            native += 1;
        } else if m.is_video {
            files += 1;
        } else if m.is_image {
            images += 1;
        } else if m.media {
            other += 1;
        }
        if m.video || m.is_video {
            if m.width == 0 || m.height == 0 {
                no_dims += 1;
            } else if m.height > m.width {
                portrait += 1;
            }
        }
    }
    let more = if read >= DIAGNOSE_LIMIT as i64 { " (first 50,000 messages)" } else { "" };
    print(&format!("  Messages read      : {}{more}", thousands(read)));
    print(&format!("  Native videos      : {}", thousands(native)));
    print(&format!("  Videos sent as file: {}", thousands(files)));
    print(&format!("  Images             : {}", thousands(images)));
    print(&format!("  Other media        : {}", thousands(other)));
    print(&format!("  Videos without width/height: {}   portrait: {}", thousands(no_dims), thousands(portrait)));
    let result = if read == 0 {
        "  RESULT: Telegram returned 0 messages - the channel is empty or this account cannot read it."
    } else if native + files == 0 {
        "  RESULT: the channel has messages but 0 videos."
    } else if source_mode == "VIDEO" && native == 0 {
        "  RESULT: all videos are sent as FILES. Start again and choose SOURCE type 2 (FILE)."
    } else if source_mode == "FILE" && files == 0 {
        "  RESULT: all videos are native Telegram videos. Start again and choose SOURCE type 1 (VIDEO)."
    } else if !any_orientation {
        "  RESULT: videos exist, but none is portrait (or their size is unknown). Use the Content mover for videos of any orientation."
    } else {
        "  RESULT: videos exist but none matched the selected source type; check the choice above."
    };
    print(result);
    if let Some(log) = db_log {
        log(&format!("Telegram Media Manager: source {title}: {native} native videos, {files} videos as files, 0 selected ({source_mode})"), "WARN");
    }
}
