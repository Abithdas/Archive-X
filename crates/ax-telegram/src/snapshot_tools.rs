//! The thumbnail engine's image checks and FFmpeg runner (`media_manager/mm_thumbnail_engine.py`: `_validate_snapshot_jpeg`,
//! `_count_distinct_jpegs`, `_snapshot_frame_diversity`, `_run_snapshot_ffmpeg`).
//!
//! A frame counts as distinct by its look, not its bytes. It is decoded, made RGB, shrunk to 24×14 with a bilinear filter and
//! hashed, so the same picture saved twice counts once. The shrink is `image`'s, not Pillow's, so the hash itself differs from Python's.
//! What is kept is which frames match: a re-saved or slightly re-encoded frame and an exact copy match, different pictures do not.

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ax_config::pyfmt::py_repr_str;
use image::imageops::FilterType;
use image::{ImageFormat, ImageReader};
use sha2::{Digest, Sha256};

use crate::thumbnail_capture::{timeout_text, PyError};

fn runtime(text: impl Into<String>) -> PyError {
    ("RuntimeError".into(), text.into())
}

/// Decodes the image at `path` as Pillow's `Image.open` and a full read would: an unrecognised file is Pillow's
/// `UnidentifiedImageError`, a PNG with a broken chunk its `SyntaxError`, any other failure an `OSError`.
fn decode(path: &Path) -> Result<image::DynamicImage, PyError> {
    let unidentified = || ("UnidentifiedImageError".to_string(), format!("cannot identify image file {}", py_repr_str(&path.to_string_lossy())));
    let os = |e: std::io::Error| ("OSError".to_string(), e.to_string());
    // by the content alone, as Pillow does (`with_guessed_format` falls back to the file's extension)
    let mut head = Vec::with_capacity(64);
    fs::File::open(path).map_err(os)?.take(64).read_to_end(&mut head).map_err(os)?;
    let Ok(format) = image::guess_format(&head) else { return Err(unidentified()) };
    let mut reader = ImageReader::open(path).map_err(os)?;
    reader.set_format(format);
    reader.decode().map_err(|e| match (format, e) {
        (_, image::ImageError::Unsupported(_)) => unidentified(),
        (ImageFormat::Png, e) => ("SyntaxError".into(), format!("broken PNG file ({e})")),
        (_, e) => ("OSError".into(), e.to_string()),
    })
}

/// `_validate_snapshot_jpeg(path)`: a file of at least 256 bytes that decodes as an image.
pub fn validate_snapshot_jpeg(path: &Path) -> Result<(), PyError> {
    match fs::metadata(path) {
        Ok(m) if m.is_file() && m.len() >= 256 => decode(path).map(|_| ()),
        _ => Err(runtime("snapshot JPEG is missing or too small")),
    }
}

/// The `frame_*.jpg` files directly in `dir`, by name (none for a missing folder).
pub fn frame_files(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    name.starts_with("frame_") && name.ends_with(".jpg") && name.len() >= 10
                })
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// A frame's look: its 24×14 RGB shrink, hashed.
fn fingerprint(path: &Path) -> Result<[u8; 32], PyError> {
    let rgb = decode(path)?.to_rgb8();
    let small = image::imageops::resize(&rgb, 24, 14, FilterType::Triangle);
    Ok(Sha256::digest(small.as_raw()).into())
}

/// `_count_distinct_jpegs(frames_dir)`: how many of the folder's frames look different (a frame that does not decode is left out).
pub fn count_distinct_jpegs(frames_dir: &Path) -> usize {
    frame_files(frames_dir).iter().filter_map(|p| fingerprint(p).ok()).collect::<HashSet<_>>().len()
}

/// `_snapshot_frame_diversity(frames_dir)`: the folder's frames and how many look different (none of either when one does not
/// decode).
pub fn snapshot_frame_diversity(frames_dir: &Path) -> (usize, usize) {
    let paths = frame_files(frames_dir);
    let mut seen = HashSet::new();
    for p in &paths {
        match fingerprint(p) {
            Ok(f) => {
                seen.insert(f);
            }
            Err(_) => return (0, 0),
        }
    }
    (paths.len(), seen.len())
}

/// A finished snapshot FFmpeg: its exit code (minus the signal for one a signal ended), stdout and stderr.
pub type Completed = (i32, Vec<u8>, Vec<u8>);

/// `_run_snapshot_ffmpeg(cmd, timeout=, control=)`: runs the program to the end, killing it at the time limit (Python's
/// `TimeoutExpired`) or, with `cancelled`, when that says the per-video watchdog wants it stopped (checked every quarter second).
pub fn run_snapshot_ffmpeg(cmd: &[String], timeout: u64, cancelled: Option<&dyn Fn() -> bool>) -> Result<Completed, PyError> {
    let mut child = Command::new(&cmd[0]).args(&cmd[1..]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => ("FileNotFoundError".to_string(), format!("[Errno 2] No such file or directory: {}", py_repr_str(&cmd[0]))),
        std::io::ErrorKind::PermissionDenied => ("PermissionError".to_string(), format!("[Errno 13] Permission denied: {}", py_repr_str(&cmd[0]))),
        _ => ("OSError".to_string(), e.to_string()),
    })?;
    let pipe = |mut r: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            buf
        })
    };
    let out = pipe(Box::new(child.stdout.take().expect("piped")));
    let err = pipe(Box::new(child.stderr.take().expect("piped")));
    // without a watchdog Python's `subprocess.run` keeps the limit as given; with one, never under a tenth of a second
    let limit = Duration::from_secs(timeout).max(if cancelled.is_some() { Duration::from_millis(100) } else { Duration::ZERO });
    let deadline = Instant::now() + limit;
    let stop = |child: &mut std::process::Child| {
        let _ = child.kill();
        let _ = child.wait();
    };
    loop {
        if cancelled.is_some_and(|c| c()) {
            stop(&mut child);
            return Err(runtime("Snapshot FFmpeg stopped by the per-video watchdog"));
        }
        let now = Instant::now();
        if now >= deadline {
            stop(&mut child);
            return Err(("TimeoutExpired".into(), timeout_text(cmd, timeout)));
        }
        if let Some(status) = child.try_wait().map_err(|e| ("OSError".to_string(), e.to_string()))? {
            let code = status.code().unwrap_or_else(|| {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    -status.signal().unwrap_or(0)
                }
                #[cfg(not(unix))]
                {
                    -1
                }
            });
            return Ok((code, out.join().unwrap_or_default(), err.join().unwrap_or_default()));
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(if cancelled.is_some() { 250 } else { 20 })));
    }
}
