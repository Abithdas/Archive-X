//! File names of videos, their contact sheets and their split volumes, as Python reads them (`engines/media_utils.py`,
//! `core/split_files.py`).

/// The video containers the app knows (`media_utils.VIDEO_EXTENSIONS`), without their dots.
pub const VIDEO_EXTENSIONS: [&str; 38] = [
    "mp4", "m4v", "m4p", "mov", "qt", "mkv", "mk3d", "avi", "divx", "wmv", "asf", "flv", "f4v", "f4p", "mpg", "mpeg", "mpe", "mpv", "m2v", "mpeg1", "mpeg2", "webm", "ts", "mts",
    "m2ts", "m2t", "3gp", "3g2", "vob", "ogv", "ogx", "rm", "rmvb", "amv", "mxf", "roq", "nsv", "yuv",
];

/// The picture types of a contact sheet (`media_utils.IMAGE_EXTENSIONS`).
pub const IMAGE_EXTENSIONS: [&str; 4] = [".jpg", ".jpeg", ".png", ".webp"];

/// `PurePosixPath(text).name`: the last part of a path (trailing slashes left out; `.` is no name).
pub fn path_name(text: &str) -> &str {
    let trimmed = text.trim_end_matches('/');
    let name = trimmed.rsplit('/').next().unwrap_or("");
    if name == "." {
        ""
    } else {
        name
    }
}

/// `(PurePath(name).stem, PurePath(name).suffix)`: the suffix is from the last dot, when that dot is neither first nor last.
pub fn stem_suffix(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 && i < name.len() - 1 => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

/// `canonical_media_key`: a video's or contact sheet's name reduced to its words (lower case letters and digits), without a picture
/// type or a final video type, so `B Movie.mp4` and `b-movie.JPG` are the same.
pub fn canonical_media_key(name: &str) -> String {
    let lowered = name.trim().to_lowercase();
    if lowered.is_empty() {
        return String::new();
    }
    let replaced = lowered.replace('\\', "/");
    let mut value = replaced.rsplit('/').next().unwrap_or("").to_string();
    for ext in IMAGE_EXTENSIONS {
        if let Some(stem) = value.strip_suffix(ext) {
            value = stem.to_string();
            break;
        }
    }
    let mut words: Vec<&str> = value.split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit())).filter(|w| !w.is_empty()).collect();
    if words.len() > 1 && words.last().is_some_and(|w| VIDEO_EXTENSIONS.contains(w)) {
        words.pop();
    }
    words.join(" ")
}

/// `legacy_volume_name`: a raw byte volume of older builds, `Movie.mkv.001`.
pub fn legacy_volume_name(logical: &str, index: i64) -> String {
    format!("{}.{index:03}", path_name(logical))
}

/// The playable part of current builds, `Movie.part01.mp4` (an MP4 family source stays MP4, any other becomes Matroska).
pub fn playable_part_name(logical: &str, index: i64) -> String {
    let (stem, suffix) = stem_suffix(path_name(logical));
    let ext = if [".mp4", ".m4v", ".mov"].contains(&suffix.to_lowercase().as_str()) { ".mp4" } else { ".mkv" };
    format!("{stem}.part{index:02}{ext}")
}

/// A letter or digit of `[A-Za-z0-9]` as Python's case-blind `re` reads it: also `ſ`, `K` (Kelvin), `İ` and `ı`, whose case
/// partners are ASCII letters.
fn is_ext_alnum(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, 'ſ' | '\u{212a}' | 'İ' | 'ı')
}

/// `[A-Za-z0-9][A-Za-z0-9_-]{0,31}` with `re.IGNORECASE`: the extension of a volume's name (1 to 32 characters).
pub fn is_volume_extension(ext: &str) -> bool {
    let n = ext.chars().count();
    (1..=32).contains(&n) && ext.chars().next().is_some_and(is_ext_alnum) && ext.chars().all(|c| is_ext_alnum(c) || c == '_' || c == '-')
}

/// `_PLAYABLE_PART_RE`: `<stem>.part<2 or more digits>.<extension>`, `part` in any letter case.
pub fn is_playable_part_name(name: &str) -> bool {
    if name.contains('\n') {
        return false;
    }
    let Some((rest, ext)) = name.rsplit_once('.') else { return false };
    let ext_ok = is_volume_extension(ext);
    let digits = rest.len() - rest.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    let before = &rest[..rest.len() - digits];
    ext_ok && digits >= 2 && before.len() > 5 && before.is_char_boundary(before.len() - 5) && before[before.len() - 5..].eq_ignore_ascii_case(".part")
}

/// `split_part_expected_name`: the Telegram name of volume `index` of a group. The name recorded for it decides the scheme: a
/// playable part, or an older raw byte volume.
pub fn split_part_expected_name(logical: &str, index: i64, recorded: &str) -> String {
    let name = path_name(recorded);
    let playable = playable_part_name(logical, index);
    let legacy = legacy_volume_name(logical, index);
    if name == playable || name == legacy {
        return name.to_string();
    }
    if is_playable_part_name(name) {
        playable
    } else {
        legacy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_read_as_python_reads_them() {
        assert_eq!(canonical_media_key("B Movie.mp4"), "b movie");
        assert_eq!(canonical_media_key("b-movie.JPG"), "b movie");
        assert_eq!(canonical_media_key("Clip.mkv.webp"), "clip");
        assert_eq!(canonical_media_key("dir\\Sub/Name.MPEG2"), "name");
        assert_eq!(canonical_media_key("mp4"), "mp4");
        assert_eq!(canonical_media_key("  "), "");
        assert_eq!(canonical_media_key("Ünï.mp4"), "n");
        assert_eq!(split_part_expected_name("Big.mp4", 2, "Big.part02.mp4"), "Big.part02.mp4");
        assert_eq!(split_part_expected_name("Big.mp4", 2, "Big.part02.mkv"), "Big.part02.mp4");
        assert_eq!(split_part_expected_name("Old.mkv", 1, "Old.mkv.001"), "Old.mkv.001");
        assert_eq!(split_part_expected_name("Old.avi", 3, "whatever"), "Old.avi.003");
        assert_eq!(split_part_expected_name("Old.avi", 3, "x.PART7.avi"), "Old.avi.003");
        assert_eq!(split_part_expected_name("Old.avi", 3, "x.PART77.avi"), "Old.part03.mkv");
        assert!(!is_playable_part_name(".part01.mp4"));
        assert!(is_playable_part_name("a.part01.mp4"));
        assert_eq!(stem_suffix(".bashrc"), (".bashrc", ""));
        assert_eq!(stem_suffix("a."), ("a.", ""));
        assert_eq!(path_name("a/b/"), "b");
    }
}
