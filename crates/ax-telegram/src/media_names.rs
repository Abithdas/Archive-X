//! File names of videos, their contact sheets and their split volumes, as Python reads them (`engines/media_utils.py`,
//! `core/split_files.py`). The split volume names are `ax_core::split_names`, re-exported here.

pub use ax_core::split_names::{is_playable_part_name, is_volume_extension, legacy_volume_name, path_name, playable_part_name, split_part_expected_name, stem_suffix};

/// The video containers the app knows (`media_utils.VIDEO_EXTENSIONS`), without their dots.
pub const VIDEO_EXTENSIONS: [&str; 38] = [
    "mp4", "m4v", "m4p", "mov", "qt", "mkv", "mk3d", "avi", "divx", "wmv", "asf", "flv", "f4v", "f4p", "mpg", "mpeg", "mpe", "mpv", "m2v", "mpeg1", "mpeg2", "webm", "ts", "mts",
    "m2ts", "m2t", "3gp", "3g2", "vob", "ogv", "ogx", "rm", "rmvb", "amv", "mxf", "roq", "nsv", "yuv",
];

/// The picture types of a contact sheet (`media_utils.IMAGE_EXTENSIONS`).
pub const IMAGE_EXTENSIONS: [&str; 4] = [".jpg", ".jpeg", ".png", ".webp"];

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
