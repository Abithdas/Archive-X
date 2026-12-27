//! The names of split volumes, as Python's `core/split_files.py` writes and reads them, and the two path rules they need. Here
//! because both `ax-db` (the split-group registry) and `ax-telegram` (moves and uploads) check them.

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
