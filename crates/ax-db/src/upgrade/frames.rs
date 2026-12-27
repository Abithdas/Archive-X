//! The preview frame folders the channel-id repair moves (`preview_prefetch.preview_frames_path`, `frame_quality_sync`), and a journal of
//! those moves.
//!
//! Python moves the folders as it goes and commits the database step by step. Here the database is one transaction, so every move is
//! written down: when the upgrade fails, the moves are undone in reverse order, and what Python deletes (`shutil.rmtree`) is only set aside
//! (renamed next to itself) until the transaction has committed.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::{constant, UpgradeError, R};

fn frames_constant(name: &str) -> i64 {
    constant("preview_prefetch.frames")[name].as_i64().unwrap_or_else(|| panic!("schema/upgrade.json has no preview_prefetch.{name}"))
}

/// `str(int(s))` for a whole number written in ASCII digits (`"0012"` -> `"12"`, `"-0"` -> `"0"`).
pub fn int_text(s: &str) -> R<String> {
    let (sign, digits) = match s.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", s),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(UpgradeError::Data(format!("not a channel or message id: {s:?}")));
    }
    let trimmed = digits.trim_start_matches('0');
    Ok(if trimmed.is_empty() { "0".into() } else { format!("{sign}{trimmed}") })
}

/// `preview_frames_path(channel_id, message_id)`: `<player cache>/preview_frames/<channel>/<message>_v<version>.frames`.
pub fn frames_path(player_cache: &Path, channel: &str, message_id: i64) -> R<PathBuf> {
    Ok(player_cache.join("preview_frames").join(int_text(channel)?).join(format!("{message_id}_v{}.frames", frames_constant("PREVIEW_VERSION"))))
}

/// `representative_frame_path(channel_id, message_id)`.
pub fn representative_path(player_cache: &Path, channel: &str, message_id: i64) -> R<PathBuf> {
    Ok(frames_path(player_cache, channel, message_id)?.join(format!("frame_{:02}.jpg", frames_constant("REPRESENTATIVE_FRAME_INDEX") + 1)))
}

/// `str(path)`.
pub fn path_text(path: &Path) -> R<String> {
    path.to_str().map(str::to_string).ok_or_else(|| UpgradeError::Data(format!("a path that is not UTF-8: {path:?}")))
}

/// What `frame_quality_sync` says of a folder: the number of good frames, and whether the set is complete and varied enough.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quality {
    pub frame_count: i64,
    pub ready: bool,
}

/// `frame_quality_sync(frames_dir)`: frame_01.jpg to frame_36.jpg must each be a picture of at least MIN_FRAME_BYTES, and at least
/// MIN_DISTINCT_FRAMES of them must differ once shrunk to 24x14.
///
/// Python decodes with Pillow (libjpeg) and this with the `image` crate: the shrunk pictures are not the same bytes, so only whether two
/// frames come out the same is compared, which differs only for frames that are not the same but nearly so. A JPEG without its end marker is
/// refused, as Pillow refuses a truncated one.
pub fn quality(dir: &Path) -> Quality {
    let count = frames_constant("FRAME_COUNT");
    let min_bytes = frames_constant("MIN_FRAME_BYTES") as u64;
    let mut valid = 0i64;
    let mut corrupt = false;
    let mut seen: HashSet<[u8; 32]> = HashSet::new();
    for idx in 1..=count {
        let path = dir.join(format!("frame_{idx:02}.jpg"));
        match fingerprint(&path, min_bytes) {
            Some(digest) => {
                valid += 1;
                seen.insert(digest);
            }
            None => corrupt = true,
        }
    }
    let all_present = valid == count && !corrupt;
    Quality { frame_count: valid, ready: all_present && seen.len() as i64 >= frames_constant("MIN_DISTINCT_FRAMES").min(valid) }
}

fn fingerprint(path: &Path, min_bytes: u64) -> Option<[u8; 32]> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() < min_bytes {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let format = image::guess_format(&bytes).ok()?;
    if format == image::ImageFormat::Jpeg && !bytes.ends_with(&[0xFF, 0xD9]) {
        return None;
    }
    let picture = image::load_from_memory_with_format(&bytes, format).ok()?.to_rgb8();
    let sample = shrink(&picture, 24, 14);
    Some(Sha256::digest(&sample).into())
}

/// A bilinear (triangle filter) shrink of an RGB picture, Pillow's way: horizontal pass, then vertical, the filter widened by the scale.
fn shrink(picture: &image::RgbImage, out_w: usize, out_h: usize) -> Vec<u8> {
    let (in_w, in_h) = (picture.width() as usize, picture.height() as usize);
    let weights = |input: usize, output: usize| -> Vec<(usize, Vec<f64>)> {
        let scale = input as f64 / output as f64;
        let filterscale = scale.max(1.0);
        let support = filterscale;
        (0..output)
            .map(|o| {
                let center = (o as f64 + 0.5) * scale;
                let lo = ((center - support + 0.5).floor().max(0.0)) as usize;
                let hi = ((center + support + 0.5).floor() as usize).min(input);
                let mut k: Vec<f64> = (lo..hi).map(|x| (1.0 - ((x as f64 - center + 0.5) / filterscale).abs()).max(0.0)).collect();
                let sum: f64 = k.iter().sum();
                if sum > 0.0 {
                    k.iter_mut().for_each(|w| *w /= sum);
                }
                (lo, k)
            })
            .collect()
    };
    let raw = picture.as_raw();
    let across = weights(in_w, out_w);
    let mut rows = vec![0f64; in_h * out_w * 3];
    for y in 0..in_h {
        for (ox, (lo, k)) in across.iter().enumerate() {
            for c in 0..3 {
                rows[(y * out_w + ox) * 3 + c] = k.iter().enumerate().map(|(i, w)| w * raw[(y * in_w + lo + i) * 3 + c] as f64).sum();
            }
        }
    }
    let down = weights(in_h, out_h);
    let mut out = vec![0u8; out_w * out_h * 3];
    for (oy, (lo, k)) in down.iter().enumerate() {
        for x in 0..out_w {
            for c in 0..3 {
                let v: f64 = k.iter().enumerate().map(|(i, w)| w * rows[((lo + i) * out_w + x) * 3 + c]).sum();
                out[(oy * out_w + x) * 3 + c] = v.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

enum Step {
    Created(PathBuf),
    /// A file or a folder tree written here, deleted again on undo.
    Written(PathBuf),
    Moved {
        from: PathBuf,
        to: PathBuf,
    },
}

/// The moves made so far, to undo them if the upgrade fails, and the folders to delete once it has committed.
#[derive(Default)]
pub struct Files {
    steps: Vec<Step>,
    set_aside: Vec<PathBuf>,
}

impl Files {
    /// `path.mkdir(parents=True, exist_ok=True)`.
    pub fn make_dirs(&mut self, path: &Path) -> io::Result<()> {
        let mut missing = Vec::new();
        let mut at = Some(path);
        while let Some(p) = at {
            if p.as_os_str().is_empty() || p.is_dir() {
                break;
            }
            missing.push(p.to_path_buf());
            at = p.parent();
        }
        for p in missing.into_iter().rev() {
            std::fs::create_dir(&p)?;
            self.steps.push(Step::Created(p));
        }
        Ok(())
    }

    /// `os.replace(from, to)`.
    pub fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)?;
        self.steps.push(Step::Moved { from: from.to_path_buf(), to: to.to_path_buf() });
        Ok(())
    }

    /// `shutil.rmtree(path, ignore_errors=True)` of a folder: it is renamed aside now and deleted after the commit. Not a folder: nothing,
    /// as rmtree fails (silently) on it.
    pub fn remove_dir(&mut self, path: &Path) -> io::Result<()> {
        let is_dir = std::fs::symlink_metadata(path).map(|m| m.is_dir()).unwrap_or(false);
        if !is_dir {
            return Ok(());
        }
        self.set_aside(path)
    }

    /// Set aside whatever is at `path` (file or folder), to delete after the commit.
    fn set_aside(&mut self, path: &Path) -> io::Result<()> {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let aside = path.with_file_name(format!("{name}.ax-upgrade-removed-{}-{}", std::process::id(), self.set_aside.len()));
        self.rename(path, &aside)?;
        self.set_aside.push(aside);
        Ok(())
    }

    /// `thumbnail_cache._write_bytes_atomic(path, data)` (its folder made first): a file already there is set aside, not overwritten.
    pub fn write_file(&mut self, path: &Path, data: &[u8]) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            self.make_dirs(parent)?;
        }
        if std::fs::symlink_metadata(path).is_ok() {
            self.set_aside(path)?;
        }
        self.steps.push(Step::Written(path.to_path_buf()));
        std::fs::write(path, data)
    }

    /// `shutil.copytree(source, target)`: `target` must not exist; links are followed, as copytree does by default.
    pub fn copy_tree(&mut self, source: &Path, target: &Path) -> io::Result<()> {
        std::fs::create_dir(target)?;
        self.steps.push(Step::Written(target.to_path_buf()));
        copy_into(source, target)
    }

    /// The upgrade failed: put every folder and file back where it was.
    pub fn undo(self) -> io::Result<()> {
        let mut first_error = None;
        for step in self.steps.into_iter().rev() {
            let result = match step {
                Step::Moved { from, to } => std::fs::rename(&to, &from),
                Step::Created(p) => std::fs::remove_dir(&p),
                Step::Written(p) if p.is_dir() => std::fs::remove_dir_all(&p),
                Step::Written(p) => std::fs::remove_file(&p),
            };
            if let Err(e) = result {
                first_error.get_or_insert(e);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// The upgrade committed: delete what was set aside (errors ignored, as rmtree's are).
    pub fn finish(self) {
        for p in self.set_aside {
            let _ = if p.is_dir() { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) };
        }
    }
}

fn copy_into(source: &Path, target: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let to = target.join(entry.file_name());
        if entry.path().is_dir() {
            std::fs::create_dir(&to)?;
            copy_into(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jpeg(seed: u8) -> Vec<u8> {
        let img = image::RgbImage::from_fn(96, 54, |x, y| image::Rgb([(x as u8).wrapping_mul(7).wrapping_add(seed), (y as u8).wrapping_mul(13), seed]));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Jpeg).expect("encode");
        out.into_inner()
    }

    #[test]
    fn ids_are_written_as_python_ints() {
        assert_eq!(int_text("0012").unwrap(), "12");
        assert_eq!(int_text("-1001234").unwrap(), "-1001234");
        assert_eq!(int_text("-0").unwrap(), "0");
        assert!(int_text("12a").is_err());
    }

    #[test]
    fn a_full_varied_set_is_ready_and_a_short_or_broken_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        for i in 1..=36u8 {
            std::fs::write(dir.path().join(format!("frame_{i:02}.jpg")), jpeg(i * 7)).unwrap();
        }
        assert_eq!(quality(dir.path()), Quality { frame_count: 36, ready: true });
        let cut = jpeg(1);
        std::fs::write(dir.path().join("frame_05.jpg"), &cut[..cut.len() - 40]).unwrap();
        assert_eq!(quality(dir.path()), Quality { frame_count: 35, ready: false });
        for i in 1..=36u8 {
            std::fs::write(dir.path().join(format!("frame_{i:02}.jpg")), jpeg(3)).unwrap();
        }
        assert_eq!(quality(dir.path()), Quality { frame_count: 36, ready: false }, "36 copies of one frame");
        assert_eq!(quality(&dir.path().join("missing")), Quality { frame_count: 0, ready: false });
    }

    #[test]
    fn undo_puts_moved_folders_back_and_finish_deletes_what_was_set_aside() {
        let root = tempfile::tempdir().unwrap();
        let a = root.path().join("a");
        std::fs::create_dir_all(a.join("inner")).unwrap();
        std::fs::write(a.join("inner/f"), "x").unwrap();
        let mut files = Files::default();
        files.make_dirs(&root.path().join("b/c")).unwrap();
        files.rename(&a, &root.path().join("b/c/a")).unwrap();
        files.remove_dir(&root.path().join("b/c/a/inner")).unwrap();
        files.undo().unwrap();
        assert!(a.join("inner/f").is_file());
        assert!(!root.path().join("b").exists());

        let mut files = Files::default();
        files.remove_dir(&a).unwrap();
        assert!(!a.exists());
        files.finish();
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }
}
