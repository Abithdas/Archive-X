//! Telethon's `extensions.html.parse` (1.45): a caption written in HTML becomes the text Telegram keeps and its entities (bold, links,
//! …), with offsets and lengths in UTF-16 units, as Telegram counts them.
//!
//! Python reads the HTML with `html.parser.HTMLParser`, fed once and never closed, which decides a few odd cases kept here: text after a
//! tag that is never finished is dropped, and so is text at the end that holds an `&` no white space or `;` follows (within its last 34
//! characters); a `<` that opens no tag is text; comments, `<!…>` and `<?…>` are skipped. Character references are read as
//! `html.unescape` reads them for numbers and for the names the app's captions use (`&amp;`, `&lt;`, `&gt;`, `&quot;`, `&#x27;`,
//! `&apos;`, `&nbsp;` and a few typographic ones); other HTML5 names are left as written. `<script>` and `<style>` content is read as
//! markup, not as raw text.

use ax_config::pyfmt::is_py_space;

/// The kind of a message entity, with what it carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntityKind {
    Bold,
    Italic,
    Underline,
    Strike,
    Blockquote { collapsed: bool },
    Code,
    Pre { language: String },
    Url,
    TextUrl { url: String },
    Email,
    CustomEmoji { document_id: i64 },
}

impl EntityKind {
    /// Telethon's class name (`MessageEntityBold`, …).
    pub fn class(&self) -> &'static str {
        match self {
            Self::Bold => "MessageEntityBold",
            Self::Italic => "MessageEntityItalic",
            Self::Underline => "MessageEntityUnderline",
            Self::Strike => "MessageEntityStrike",
            Self::Blockquote { .. } => "MessageEntityBlockquote",
            Self::Code => "MessageEntityCode",
            Self::Pre { .. } => "MessageEntityPre",
            Self::Url => "MessageEntityUrl",
            Self::TextUrl { .. } => "MessageEntityTextUrl",
            Self::Email => "MessageEntityEmail",
            Self::CustomEmoji { .. } => "MessageEntityCustomEmoji",
        }
    }
}

/// A message entity: `length` UTF-16 units from `offset`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entity {
    pub kind: EntityKind,
    pub offset: i64,
    pub length: i64,
}

/// A caption as Telegram takes it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Caption {
    pub text: String,
    pub entities: Vec<Entity>,
}

/// `html.parse(html)`.
pub fn parse(html: &str) -> Caption {
    if html.is_empty() {
        return Caption::default();
    }
    let mut p = Parser::default();
    p.feed(&html.chars().collect::<Vec<char>>());
    let text = strip_text(&p.text, &mut p.entities);
    p.entities.reverse();
    p.entities.sort_by_key(|e| e.offset);
    Caption { text: String::from_utf16_lossy(&text), entities: p.entities }
}

#[derive(Default)]
struct Parser {
    /// The text so far, in UTF-16 units.
    text: Vec<u16>,
    entities: Vec<Entity>,
    /// The entities being built, by tag, in the order they were opened (a Python dict).
    building: Vec<(String, Entity)>,
    /// The open tags, the newest first, each with the URL an `<a>` shows in place of its text.
    open: Vec<(String, Option<String>)>,
}

const SPACE: [char; 5] = ['\t', '\n', '\r', '\x0c', ' '];

fn space(c: char) -> bool {
    SPACE.contains(&c)
}

impl Parser {
    fn handle_starttag(&mut self, tag: &str, attrs: &[(String, Option<String>)], starttag_text: &str) {
        self.open.insert(0, (tag.to_string(), None));
        let attr = |name: &str| attrs.iter().rev().find(|(n, _)| n == name).map(|(_, v)| v.clone());
        let kind = match tag {
            "strong" | "b" => Some(EntityKind::Bold),
            "em" | "i" => Some(EntityKind::Italic),
            "u" => Some(EntityKind::Underline),
            "del" | "s" => Some(EntityKind::Strike),
            "blockquote" => Some(EntityKind::Blockquote { collapsed: attr("expandable").is_some() }),
            "code" => {
                if let Some((_, pre)) = self.building.iter_mut().find(|(t, _)| t == "pre") {
                    if let Some(class) = attr("class") {
                        let class = class.unwrap_or_default();
                        let language: String = class.chars().skip("language-".len()).collect();
                        pre.kind = EntityKind::Pre { language };
                    }
                    None
                } else {
                    Some(EntityKind::Code)
                }
            }
            "pre" => Some(EntityKind::Pre { language: String::new() }),
            "a" => {
                let Some(url) = attr("href") else { return };
                let url = url.unwrap_or_default();
                let (kind, shown) = if let Some(address) = url.strip_prefix("mailto:") {
                    (EntityKind::Email, Some(address.to_string()))
                } else if starttag_text == url {
                    (EntityKind::Url, Some(url.clone()))
                } else {
                    (EntityKind::TextUrl { url }, None)
                };
                self.open[0].1 = shown;
                Some(kind)
            }
            "tg-emoji" => match attr("emoji-id").flatten().and_then(|v| py_int(&v)) {
                Some(document_id) => Some(EntityKind::CustomEmoji { document_id }),
                None => return,
            },
            _ => None,
        };
        if let Some(kind) = kind {
            if !self.building.iter().any(|(t, _)| t == tag) {
                self.building.push((tag.to_string(), Entity { kind, offset: self.text.len() as i64, length: 0 }));
            }
        }
    }

    fn handle_data(&mut self, data: &str) {
        let shown = match self.open.first() {
            Some((tag, Some(url))) if tag == "a" && !url.is_empty() => url.clone(),
            _ => data.to_string(),
        };
        let units: Vec<u16> = shown.encode_utf16().collect();
        for (_, e) in &mut self.building {
            e.length += units.len() as i64;
        }
        self.text.extend(units);
    }

    fn handle_endtag(&mut self, tag: &str) {
        if !self.open.is_empty() {
            self.open.remove(0);
        }
        if let Some(i) = self.building.iter().position(|(t, _)| t == tag) {
            let (_, e) = self.building.remove(i);
            self.entities.push(e);
        }
    }

    /// `HTMLParser.feed` then nothing more (`goahead(0)` with `convert_charrefs`).
    fn feed(&mut self, raw: &[char]) {
        let n = raw.len();
        let mut i = 0;
        while i < n {
            let j = match raw[i..].iter().position(|&c| c == '<') {
                Some(k) => i + k,
                None => {
                    let from = i.max(n.saturating_sub(34));
                    if let Some(amp) = raw[from..].iter().rposition(|&c| c == '&').map(|k| from + k) {
                        if !raw[amp..].iter().any(|&c| space(c) || c == ';') {
                            return;
                        }
                    }
                    n
                }
            };
            if i < j {
                self.handle_data(&unescape(&raw[i..j]));
            }
            i = j;
            if i == n {
                return;
            }
            let at = |k: usize| raw.get(k).copied();
            let next = at(i + 1);
            let k = if next.is_some_and(|c| c.is_ascii_alphabetic()) {
                self.parse_starttag(raw, i)
            } else if next == Some('/') {
                self.parse_endtag(raw, i)
            } else if raw[i..].starts_with(&['<', '!', '-', '-']) {
                [find(raw, i + 4, &['-', '-', '>']), find(raw, i + 4, &['-', '-', '!', '>'])].into_iter().flatten().min().map(|e| e as isize).unwrap_or(-1)
            } else if next == Some('?') || next == Some('!') {
                raw[i + 2..].iter().position(|&c| c == '>').map(|e| (i + 2 + e + 1) as isize).unwrap_or(-1)
            } else if i + 1 < n {
                self.handle_data("<");
                (i + 1) as isize
            } else {
                return;
            };
            if k < 0 {
                return;
            }
            i = k as usize;
        }
    }

    /// The end of a whole tag at `i` (after its `>`), as `locatetagend` finds it; `None` when the tag is not finished.
    fn tag_end(raw: &[char], from: usize) -> Option<usize> {
        let n = raw.len();
        let mut k = from;
        // tag name
        k += 1;
        while k < n && !(space(raw[k]) || raw[k] == '/' || raw[k] == '>') {
            k += 1;
        }
        while k < n && (space(raw[k]) || raw[k] == '/') {
            k += 1;
        }
        loop {
            if k >= n || raw[k] == '>' {
                break;
            }
            // attribute name (after a quote, a space or a slash)
            while k < n && !(space(raw[k]) || raw[k] == '/' || raw[k] == '=' || raw[k] == '>') {
                k += 1;
            }
            let mut v = k;
            while v < n && space(raw[v]) {
                v += 1;
            }
            if v < n && raw[v] == '=' {
                v += 1;
                while v < n && space(raw[v]) {
                    v += 1;
                }
                match raw.get(v) {
                    Some(&q) if q == '\'' || q == '"' => {
                        // An unclosed quote leaves the tag unfinished.
                        let e = raw[v + 1..].iter().position(|&c| c == q)?;
                        k = v + 1 + e + 1;
                    }
                    _ => {
                        while v < n && !(raw[v] == '>' || space(raw[v])) {
                            v += 1;
                        }
                        k = v;
                    }
                }
            }
            while k < n && (space(raw[k]) || raw[k] == '/') {
                k += 1;
            }
            if k < n && raw[k] != '>' && !(k > 0 && (space(raw[k - 1]) || matches!(raw[k - 1], '/' | '\'' | '"'))) {
                break;
            }
        }
        (k < n && raw[k] == '>').then_some(k + 1)
    }

    fn parse_starttag(&mut self, raw: &[char], i: usize) -> isize {
        let Some(endpos) = Self::tag_end(raw, i + 1) else { return -1 };
        let starttag_text: String = raw[i..endpos].iter().collect();
        let mut k = i + 1;
        while k < endpos && !(space(raw[k]) || raw[k] == '/' || raw[k] == '>') {
            k += 1;
        }
        let tag: String = raw[i + 1..k].iter().collect::<String>().to_lowercase();
        k = skip_tag_space(raw, k, endpos);
        let mut attrs = Vec::new();
        while k < endpos {
            if !(k > 0 && (space(raw[k - 1]) || matches!(raw[k - 1], '/' | '\'' | '"'))) || matches!(raw[k], '/' | '>') || space(raw[k]) {
                break;
            }
            let start = k;
            k += 1;
            while k < endpos && !(space(raw[k]) || matches!(raw[k], '/' | '=' | '>')) {
                k += 1;
            }
            let name: String = raw[start..k].iter().collect::<String>().to_lowercase();
            let mut v = k;
            while v < endpos && space(raw[v]) {
                v += 1;
            }
            let mut value = None;
            if v < endpos && raw[v] == '=' {
                v += 1;
                while v < endpos && space(raw[v]) {
                    v += 1;
                }
                let vs = v;
                match raw.get(v) {
                    Some(&q) if q == '\'' || q == '"' => {
                        let e = raw[v + 1..].iter().position(|&c| c == q).map(|e| v + 1 + e + 1).unwrap_or(endpos);
                        v = e;
                    }
                    _ => {
                        while v < endpos && !(raw[v] == '>' || space(raw[v])) {
                            v += 1;
                        }
                    }
                }
                let mut text: String = raw[vs..v].iter().collect();
                let quoted = text.len() >= 2 && ((text.starts_with('\'') && text.ends_with('\'')) || (text.starts_with('"') && text.ends_with('"')));
                if quoted {
                    text = text[1..text.len() - 1].to_string();
                }
                if !text.is_empty() {
                    text = unescape(&text.chars().collect::<Vec<char>>());
                }
                value = Some(text);
                k = v;
            }
            attrs.push((name, value));
            k = skip_tag_space(raw, k, endpos);
        }
        let end: String = raw[k..endpos].iter().collect();
        let end = end.trim_matches(is_py_space);
        if end != ">" && end != "/>" {
            self.handle_data(&starttag_text);
            return endpos as isize;
        }
        self.handle_starttag(&tag, &attrs, &starttag_text);
        if end.ends_with("/>") {
            self.handle_endtag(&tag);
        }
        endpos as isize
    }

    fn parse_endtag(&mut self, raw: &[char], i: usize) -> isize {
        if !raw[i + 2..].contains(&'>') {
            return -1;
        }
        match raw.get(i + 2) {
            Some(c) if c.is_ascii_alphabetic() => {}
            Some('>') => return (i + 3) as isize,
            // A bogus comment, up to its `>`.
            _ => return raw[i + 2..].iter().position(|&c| c == '>').map(|e| (i + 2 + e + 1) as isize).unwrap_or(-1),
        }
        let Some(j) = Self::tag_end(raw, i + 2) else { return -1 };
        let mut k = i + 2;
        while k < j && !(space(raw[k]) || raw[k] == '/' || raw[k] == '>') {
            k += 1;
        }
        let tag: String = raw[i + 2..k].iter().collect::<String>().to_lowercase();
        self.handle_endtag(&tag);
        j as isize
    }
}

/// `(?:[\t\n\r\f ]|/(?!>))*`
fn skip_tag_space(raw: &[char], mut k: usize, end: usize) -> usize {
    while k < end && (space(raw[k]) || (raw[k] == '/' && raw.get(k + 1) != Some(&'>'))) {
        k += 1;
    }
    k
}

/// The end of the first `what` from `from` on.
fn find(raw: &[char], from: usize, what: &[char]) -> Option<usize> {
    (from..raw.len()).find(|&k| raw[k..].starts_with(what)).map(|k| k + what.len())
}

fn py_int(v: &str) -> Option<i64> {
    let t = v.trim_matches(is_py_space).replace('_', "");
    t.parse().ok()
}

/// The named references read: with their `;`, and the ones HTML also reads without it.
const NAMED: [(&str, &str, bool); 20] = [
    ("amp", "&", true),
    ("lt", "<", true),
    ("gt", ">", true),
    ("quot", "\"", true),
    ("apos", "'", false),
    ("nbsp", "\u{a0}", true),
    ("copy", "©", true),
    ("reg", "®", true),
    ("hellip", "…", false),
    ("mdash", "—", false),
    ("ndash", "–", false),
    ("laquo", "«", true),
    ("raquo", "»", true),
    ("middot", "·", true),
    ("bull", "•", false),
    ("trade", "™", false),
    ("times", "×", true),
    ("deg", "°", true),
    ("euro", "€", false),
    ("rsquo", "’", false),
];

/// Windows-1252 for the C1 numbers, as `html.unescape` reads `&#128;` to `&#159;`.
const C1: [(u32, char); 27] = [
    (0x80, '€'),
    (0x82, '‚'),
    (0x83, 'ƒ'),
    (0x84, '„'),
    (0x85, '…'),
    (0x86, '†'),
    (0x87, '‡'),
    (0x88, 'ˆ'),
    (0x89, '‰'),
    (0x8a, 'Š'),
    (0x8b, '‹'),
    (0x8c, 'Œ'),
    (0x8e, 'Ž'),
    (0x91, '‘'),
    (0x92, '’'),
    (0x93, '“'),
    (0x94, '”'),
    (0x95, '•'),
    (0x96, '–'),
    (0x97, '—'),
    (0x98, '˜'),
    (0x99, '™'),
    (0x9a, 'š'),
    (0x9b, '›'),
    (0x9c, 'œ'),
    (0x9e, 'ž'),
    (0x9f, 'Ÿ'),
];

fn invalid_codepoint(cp: u32) -> bool {
    (0x1..=0x8).contains(&cp) || (0xe..=0x1f).contains(&cp) || (0x7f..=0x9f).contains(&cp) || (0xfdd0..=0xfdef).contains(&cp) || cp == 0xb || (cp & 0xfffe) == 0xfffe
}

/// `html.unescape` for numbers and the names above.
pub fn unescape(raw: &[char]) -> String {
    let n = raw.len();
    let mut out = String::with_capacity(n);
    let mut i = 0;
    while i < n {
        if raw[i] != '&' {
            out.push(raw[i]);
            i += 1;
            continue;
        }
        if raw.get(i + 1) == Some(&'#') {
            let hex = matches!(raw.get(i + 2), Some('x') | Some('X'));
            let start = if hex { i + 3 } else { i + 2 };
            let mut k = start;
            while k < n && (if hex { raw[k].is_ascii_hexdigit() } else { raw[k].is_ascii_digit() }) {
                k += 1;
            }
            if k > start {
                let digits: String = raw[start..k].iter().collect();
                let cp = u32::from_str_radix(&digits, if hex { 16 } else { 10 }).unwrap_or(u32::MAX);
                let ch = if let Some((_, c)) = C1.iter().find(|(n, _)| *n == cp) {
                    Some(*c)
                } else if (0xd800..=0xdfff).contains(&cp) || cp > 0x10ffff || cp == 0 {
                    Some('\u{fffd}')
                } else if invalid_codepoint(cp) {
                    None
                } else {
                    char::from_u32(cp)
                };
                if let Some(ch) = ch {
                    out.push(ch);
                }
                i = if raw.get(k) == Some(&';') { k + 1 } else { k };
                continue;
            }
            out.push('&');
            i += 1;
            continue;
        }
        let mut k = i + 1;
        while k < n && raw[k].is_ascii_alphanumeric() && k - i <= 32 {
            k += 1;
        }
        let name: String = raw[i + 1..k].iter().collect();
        if raw.get(k) == Some(&';') {
            if let Some((_, text, _)) = NAMED.iter().find(|(nm, _, _)| *nm == name) {
                out.push_str(text);
                i = k + 1;
                continue;
            }
        }
        // Without a `;`, the longest legacy name the text starts with.
        let legacy = NAMED.iter().filter(|(nm, _, bare)| *bare && name.starts_with(nm)).max_by_key(|(nm, _, _)| nm.len());
        if let Some((nm, text, _)) = legacy {
            out.push_str(text);
            i += 1 + nm.len();
            continue;
        }
        out.push('&');
        i += 1;
    }
    out
}

/// `helpers.strip_text`: white space off both ends (Python's), the entities moved with it and the empty ones dropped.
fn strip_text(text: &[u16], entities: &mut Vec<Entity>) -> Vec<u16> {
    let chars: Vec<(usize, char)> = char_units(text);
    let is_space = |u: &(usize, char)| is_py_space(u.1);
    let first = chars.iter().position(|c| !is_space(c));
    let Some(first) = first else {
        entities.clear();
        return Vec::new();
    };
    let last = chars.iter().rposition(|c| !is_space(c)).unwrap();
    let lo = chars[first].0;
    let hi_end = if last + 1 < chars.len() { chars[last + 1].0 } else { text.len() };
    let stripped = text[lo..hi_end].to_vec();
    if entities.is_empty() {
        return stripped;
    }
    let (left, len_final) = (lo as i64, stripped.len() as i64);
    let mut i = entities.len();
    while i > 0 {
        i -= 1;
        let e = &mut entities[i];
        if e.length == 0 {
            entities.remove(i);
            continue;
        }
        if e.offset + e.length > left {
            if e.offset >= left {
                e.offset -= left;
            } else {
                e.length = e.offset + e.length - left;
                e.offset = 0;
            }
        } else {
            entities.remove(i);
            continue;
        }
        if e.offset + e.length <= len_final {
            continue;
        }
        if e.offset >= len_final {
            entities.remove(i);
        } else {
            e.length = len_final - e.offset;
        }
    }
    stripped
}

/// Each character's first UTF-16 unit; a lone surrogate (never white space) stands for itself.
fn char_units(text: &[u16]) -> Vec<(usize, char)> {
    let mut out = Vec::with_capacity(text.len());
    let mut at = 0;
    for c in char::decode_utf16(text.iter().copied()) {
        match c {
            Ok(ch) => {
                out.push((at, ch));
                at += ch.len_utf16();
            }
            Err(_) => {
                out.push((at, '\u{fffd}'));
                at += 1;
            }
        }
    }
    out
}
