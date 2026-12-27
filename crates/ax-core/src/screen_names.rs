//! `metadata/screen_ids.py` `parse_name`: what a movie or episode file's name (and its folders) say, for Movies & Shows.
//!
//! Python's `re` and `str` rules are kept as `scene_parser` keeps them: `\s` also takes U+001C to U+001F, `\b` is between Python word
//! characters, `re.I` lets U+0130, U+0131, U+017F and U+212A stand for `i`, `s` and `k`, `\d` is any decimal digit and `int()` reads its
//! value. A name with a line break is not read here (`None`): Python's `$` also matches before a final one.

use crate::scene_parser::{boundary, ci, digit_value, py_strip, words, ALNUM_CI, S};
use fancy_regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;

macro_rules! regex {
    ($name:ident, $pat:expr) => {
        fn $name() -> &'static Regex {
            static R: OnceLock<Regex> = OnceLock::new();
            R.get_or_init(|| Regex::new(&$pat).expect("pattern"))
        }
    };
}

/// `_JUNK`'s words, in Python's order (an alternation takes the first that matches).
const JUNK: &[&str] = &[
    "2160p",
    "1080p",
    "1080i",
    "720p",
    "576p",
    "480p",
    "4k",
    "uhd",
    "hdr10?",
    "hdr",
    "dv",
    "dolby",
    "vision",
    "bluray",
    "blu-ray",
    "bdrip",
    "brrip",
    "dvdrip",
    "dvd",
    "webrip",
    "web-dl",
    "web",
    "hdtv",
    "hdrip",
    "remux",
    "x264",
    "x265",
    "h264",
    "h265",
    "hevc",
    "avc",
    "xvid",
    "divx",
    "aac",
    "ac3",
    "eac3",
    "dts",
    "dd5",
    "dd2",
    "ddp5",
    "ddp",
    "atmos",
    "truehd",
    "flac",
    "mp3",
    "10bit",
    "8bit",
    "proper",
    "repack",
    "extended",
    "unrated",
    "directors",
    "cut",
    "imax",
    "internal",
    "multi",
    "dual",
    "audio",
    "subbed",
    "dubbed",
    "nf",
    "amzn",
    "hmax",
    "dsnp",
    "atvp",
    "yify",
    "yts",
    "rarbg",
    "ettv",
    "eztv",
    "galaxyrg",
    "sparks",
    "fgt",
];

regex!(junk, format!(r"(?i){b}({w}){b}", b = boundary(), w = words(JUNK)));
regex!(sxxeyy, format!(r"(?i)(?<!{a}){s}(\d{{1,2}})[ ._-]?e(\d{{1,3}})(?:[ ._-]?e?(\d{{1,3}}))?(?!{a})", a = ALNUM_CI, s = ci("s")));
regex!(nxmm, format!(r"(?i)(?<!{a})(\d{{1,2}})x(\d{{2,3}})(?!{a})", a = ALNUM_CI));
regex!(year_re, r"(?<![0-9])((?:19|20)\d{2})(?![0-9])");
regex!(season_dir, format!(r"(?i)^(?:{w})[ ._-]?(\d{{1,2}})$", w = words(&["season", "series", "s"])));
regex!(id_tmdb, format!(r"(?i)[\[{{(]?{S}*{t}(?:{id})?[-=_ ]?(\d{{1,8}}){S}*[\]}})]?", t = ci("tmdb"), id = ci("id")));
regex!(id_imdb, format!(r"(?i)[\[{{(]?{S}*(?:{m}(?:{id})?[-=_ ]?)?(tt\d{{6,9}}){S}*[\]}})]?", m = ci("imdb"), id = ci("id")));
regex!(group_tag, r"\[[^\]]*\]");
regex!(dots, r"[._]+");
regex!(edge_dash, format!(r"{S}+-{S}*$|^{S}*-{S}+"));
regex!(spaces, format!("{S}+"));
regex!(year_paren, r"\(?(?:19|20)\d{2}\)?");
regex!(open_bracket_end, format!(r"[\(\[]{S}*$"));
regex!(bare_episode, format!(r"(?i)^(?:{w})?[ ._-]?(\d{{1,3}})$", w = words(&["e", "ep", "episode"])));

/// `int()` of a run of decimal digits of any script.
fn int(digits: &str) -> i64 {
    digits.chars().fold(0i64, |n, c| n.saturating_mul(10).saturating_add(digit_value(c).unwrap_or(0) as i64))
}

fn sub(re: &Regex, text: &str, with: &str) -> String {
    re.replace_all(text, with).into_owned()
}

/// `str.strip(chars)`.
fn strip_chars<'a>(s: &'a str, chars: &[char]) -> &'a str {
    s.trim_matches(|c| chars.contains(&c))
}

/// `_clean`: group tags and release words out, dots and underscores to spaces, a dangling dash and doubled spaces gone.
fn clean(text: &str) -> String {
    let text = sub(group_tag(), text, " ");
    let text = sub(junk(), &text, " ");
    let text = sub(dots(), &text, " ");
    let text = sub(edge_dash(), &text, " ");
    strip_chars(&sub(spaces(), &text, " "), &[' ', '-', '.']).to_string()
}

/// `os.path.splitext(name)[0]`: the name without its last extension; a name that is only dots before its last dot keeps it.
fn stem_of(name: &str) -> &str {
    if let Some(dot) = name.rfind('.') {
        if name[..dot].chars().any(|c| c != '.') {
            return &name[..dot];
        }
    }
    name
}

fn char_index(s: &str, byte: usize) -> usize {
    s[..byte].chars().count()
}

/// `parse_name(path)`: `{kind, title, year, season, episode, ids: {tmdb, imdb}}`, or `None` for a name Python reads its own way.
pub fn parse_name(path: &str) -> Option<Value> {
    if path.contains('\n') {
        return None;
    }
    let mut path = path.replace('\\', "/");
    let found_tmdb = id_tmdb().captures(&path).ok()?.map(|c| (c[0].to_string(), int(&c[1])));
    let found_imdb = id_imdb().captures(&path).ok()?.map(|c| (c[0].to_string(), c[1].to_lowercase()));
    let (mut tmdb, mut imdb) = (Value::Null, Value::Null);
    if let Some((whole, id)) = found_tmdb {
        tmdb = json!(id);
        path = path.replace(&whole, " ");
    }
    if let Some((whole, id)) = found_imdb {
        imdb = json!(id);
        path = path.replace(&whole, " ");
    }
    let parts: Vec<&str> = path.split('/').collect();
    let folders: Vec<&str> = parts[..parts.len() - 1].iter().copied().filter(|p| !p.is_empty()).collect();
    let stem = stem_of(path.rsplit('/').next().unwrap_or(""));
    let (mut season, mut episode): (Option<i64>, Option<i64>) = (None, None);
    let m = match sxxeyy().captures(stem).ok()? {
        Some(c) => Some(c),
        None => nxmm().captures(stem).ok()?,
    };
    let mut head = stem.to_string();
    let mut title;
    let mut year: Option<i64> = None;
    if let Some(c) = &m {
        season = Some(int(&c[1]));
        episode = Some(int(&c[2]));
        head = stem[..c.get(0)?.start()].to_string();
        title = clean(&sub(year_paren(), &head, " "));
        year = year_re().captures(&head).ok()?.map(|y| int(&y[1]));
    } else {
        let years: Vec<_> = year_re().captures_iter(stem).collect::<Result<_, _>>().ok()?;
        if let Some(y) = years.last() {
            // the last year is the release year ("2001 A Space Odyssey 1968")
            year = Some(int(&y[1]));
            let start = y.get(0)?.start();
            head = if char_index(stem, start) > 2 { stem[..start].to_string() } else { stem.to_string() };
        }
        title = clean(&sub(open_bracket_end(), &head, ""));
    }
    if m.is_some() && title.is_empty() {
        // "S01E02.mkv" inside "Show Name/Season 1/"
        for folder in folders.iter().rev() {
            if let Some(sm) = season_dir().captures(py_strip(folder)).ok()? {
                season = season.or(Some(int(&sm[1])));
                continue;
            }
            title = clean(folder);
            break;
        }
    }
    if m.is_none() {
        let sm = match folders.last() {
            Some(last) => season_dir().captures(py_strip(last)).ok()?,
            None => None,
        };
        if let Some(sm) = sm {
            if bare_episode().is_match(stem).ok()? {
                // "Show/Season 2/07.mkv"
                let digits: String = stem.chars().filter(|c| digit_value(*c).is_some()).collect();
                episode = Some(int(&digits));
                season = Some(int(&sm[1]));
                for folder in folders.iter().rev() {
                    if !season_dir().is_match(py_strip(folder)).ok()? {
                        title = clean(folder);
                        break;
                    }
                }
            }
        }
    }
    let kind = if season.is_some() && episode.is_some() { "episode" } else { "movie" };
    let title = if title.is_empty() { clean(stem) } else { title };
    Some(json!({"kind": kind, "title": title, "year": year, "season": season, "episode": episode, "ids": {"tmdb": tmdb, "imdb": imdb}}))
}
