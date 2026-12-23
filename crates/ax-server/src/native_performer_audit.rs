//! `GET /api/performers/duplicate-audit` (routes_entities `performer_duplicate_audit`): the read-only review of performer records that may be one
//! person, with `engines/performer_duplicate_audit.py` ported (the records with their provider ids and aliases, the evidence-backed pairs and the
//! groups they join into, the similar-name suggestions, the leftover title fragments, and every text and order). Its tables are the filtered
//! views, so each mode sees only its own performers, as Python does since this batch.
//!
//! Python's `canonical_key` (NFKD, `casefold`, combining marks and `\W` dropped), its `re` patterns and `str.casefold` read the same here only for
//! printable ASCII and the Latin-1 / Latin Extended-A letters (`İ`, `ı` and `ſ` aside, which Python's case-insensitive patterns treat their own
//! way); a name or alias with anything else goes to Python. So does what Python orders by iterating a set of strings (its order follows the
//! random string hash): two reasons of one group that only its provider-id or alias matches give, and two alias spellings that fold alike.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

use ax_config::pyfmt::{is_py_space, py_strip};
use ax_core::tag_taxonomy::is_word_char;
use ax_core::text::casefold;
use ax_db::rusqlite::types::ValueRef;
use hyper::{HeaderMap, Response};
use regex::Regex;
use serde_json::{json, Value};
use unicode_normalization::char::canonical_combining_class;
use unicode_normalization::UnicodeNormalization;

use crate::native::Native;
use crate::optimize::json_response;
use crate::proxy::Body;

/// The characters this port reads exactly as Python does (see the module comment).
pub(crate) fn plain(s: &str) -> bool {
    s.chars()
        .all(|c| matches!(c, ' '..='~') || (matches!(c, '\u{c0}'..='\u{17f}') && !matches!(c, '\u{d7}' | '\u{f7}' | '\u{130}' | '\u{131}' | '\u{17f}')))
}

/// `entity_identity.canonical_key`.
pub(crate) fn canonical_key(s: &str) -> String {
    let nfkd: String = s.nfkd().collect();
    casefold(&nfkd).chars().filter(|&c| canonical_combining_class(c) == 0 && is_word_char(c) && c != '_').collect()
}

/// `Database._norm_search`: NFKD, what is not ASCII dropped, lower case, white space runs made one space. Plain text only (see `plain`).
pub(crate) fn norm_search(s: &str) -> String {
    let ascii: String = s.nfkd().filter(char::is_ascii).collect::<String>().to_ascii_lowercase();
    ascii.split_ascii_whitespace().collect::<Vec<_>>().join(" ")
}

/// `entity_identity.display_name`: Python's white space runs made one space, the ends trimmed.
pub(crate) fn display_name(s: &str) -> String {
    s.split(is_py_space).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

/// `difflib.SequenceMatcher(None, a, b).ratio()`; `None` from 200 characters of `b` on, where its "autojunk" rule starts.
pub(crate) fn ratio(a: &str, b: &str) -> Option<f64> {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if b.len() >= 200 {
        return None;
    }
    let mut b2j: HashMap<char, Vec<usize>> = HashMap::new();
    for (j, c) in b.iter().enumerate() {
        b2j.entry(*c).or_default().push(j);
    }
    let longest = |alo: usize, ahi: usize, blo: usize, bhi: usize| {
        let (mut besti, mut bestj, mut bestsize) = (alo, blo, 0usize);
        let mut j2len: HashMap<usize, usize> = HashMap::new();
        for (i, c) in a.iter().enumerate().take(ahi).skip(alo) {
            let mut next = HashMap::new();
            for &j in b2j.get(c).map(Vec::as_slice).unwrap_or(&[]) {
                if j < blo {
                    continue;
                }
                if j >= bhi {
                    break;
                }
                let k = j.checked_sub(1).and_then(|p| j2len.get(&p)).copied().unwrap_or(0) + 1;
                next.insert(j, k);
                if k > bestsize {
                    (besti, bestj, bestsize) = (i + 1 - k, j + 1 - k, k);
                }
            }
            j2len = next;
        }
        // with no junk these never move, but they are Python's
        while besti > alo && bestj > blo && a[besti - 1] == b[bestj - 1] {
            (besti, bestj, bestsize) = (besti - 1, bestj - 1, bestsize + 1);
        }
        while besti + bestsize < ahi && bestj + bestsize < bhi && a[besti + bestsize] == b[bestj + bestsize] {
            bestsize += 1;
        }
        (besti, bestj, bestsize)
    };
    let mut matches = 0;
    let mut queue = vec![(0, a.len(), 0, b.len())];
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        let (i, j, k) = longest(alo, ahi, blo, bhi);
        if k > 0 {
            matches += k;
            if alo < i && blo < j {
                queue.push((alo, i, blo, j));
            }
            if i + k < ahi && j + k < bhi {
                queue.push((i + k, ahi, j + k, bhi));
            }
        }
    }
    let length = a.len() + b.len();
    Some(if length == 0 { 1.0 } else { 2.0 * matches as f64 / length as f64 })
}

/// `round(x, 3)`.
fn round3(x: f64) -> f64 {
    format!("{x:.3}").parse().unwrap_or(x)
}

/// A JSON column as `_json` reads it: `Ok(None)` for its default, `Err(())` for Python.
fn json_column(v: ValueRef<'_>) -> Result<Option<Value>, ()> {
    match v {
        ValueRef::Null | ValueRef::Integer(_) | ValueRef::Real(_) => Ok(None), // json.loads of a number is a TypeError: the default
        ValueRef::Text([]) => Ok(None),
        // Python's json takes some text serde_json refuses (NaN, a lone surrogate): Python's
        ValueRef::Text(t) => std::str::from_utf8(t).ok().and_then(|s| serde_json::from_str(s).ok()).map(Some).ok_or(()),
        ValueRef::Blob(_) => Err(()),
    }
}

/// `str(item)` of a JSON value, where it is the value's own text.
fn json_str(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(if *b { "True" } else { "False" }.into()),
        Value::Number(n) if n.is_i64() || n.is_u64() => Some(n.to_string()),
        _ => None, // a float, a list or a dict: repr()
    }
}

type Ids = BTreeMap<String, BTreeSet<String>>;

/// `_id_map`.
fn id_map(v: ValueRef<'_>) -> Option<Ids> {
    let mut result = Ids::new();
    let Some(Value::Object(source)) = json_column(v).ok()? else { return Some(result) };
    for (provider, raw) in &source {
        let key = py_strip(provider);
        if !plain(key) {
            return None;
        }
        let key = casefold(key);
        let items: Vec<&Value> = match raw {
            Value::Array(list) => list.iter().collect(),
            other => vec![other],
        };
        let mut clean = BTreeSet::new();
        for item in items {
            if item.is_null() {
                continue;
            }
            let text = json_str(item)?;
            let t = py_strip(&text);
            if !t.is_empty() {
                clean.insert(t.to_string());
            }
        }
        if !key.is_empty() && !clean.is_empty() {
            result.entry(key).or_default().extend(clean);
        }
    }
    Some(result)
}

/// One performer as the audit reads it.
#[derive(Clone, Debug, Default)]
pub(crate) struct Record {
    pub id: i64,
    pub name: String,
    pub key: String,
    pub ids: Ids,
    pub alias_keys: HashSet<String>,
    /// the shown aliases, already sorted as `_public_record` sorts them
    pub aliases: Vec<String>,
    pub video_count: i64,
    pub has_image: bool,
    pub name_locked: bool,
}

impl Record {
    fn public(&self) -> Value {
        let ids: serde_json::Map<String, Value> = self.ids.iter().map(|(k, v)| (k.clone(), json!(v.iter().collect::<Vec<_>>()))).collect();
        json!({
            "id": self.id,
            "name": self.name,
            "aliases": self.aliases,
            "provider_ids": ids,
            "video_count": self.video_count,
            "has_image": self.has_image,
            "name_locked": self.name_locked,
        })
    }
}

/// The aliases column: the keys `_alias_keys` makes and the names `_public_record` shows; `None` for Python.
fn aliases_of(v: ValueRef<'_>) -> Option<(HashSet<String>, Vec<String>)> {
    let list = match json_column(v).ok()? {
        Some(Value::Array(list)) => list,
        _ => Vec::new(),
    };
    let mut keys = HashSet::new();
    let mut shown = BTreeSet::new();
    for item in &list {
        // display_name(x) is " ".join(str(x or "").strip().split())
        let text = match item {
            Value::Null | Value::Bool(false) => String::new(),
            Value::Number(n) if n.as_f64() == Some(0.0) && (n.is_i64() || n.is_u64()) => String::new(),
            Value::Array(l) if l.is_empty() => String::new(),
            Value::Object(o) if o.is_empty() => String::new(),
            other => json_str(other)?,
        };
        if !plain(&text) {
            return None;
        }
        if let Value::String(s) = item {
            let k = canonical_key(s);
            if !k.is_empty() {
                keys.insert(k);
            }
        }
        let d = display_name(&text);
        if !d.is_empty() {
            shown.insert(d);
        }
    }
    let mut shown: Vec<(String, String)> = shown.into_iter().map(|d| (casefold(&d), d)).collect();
    shown.sort();
    if shown.windows(2).any(|w| w[0].0 == w[1].0) {
        return None; // sorted(set, key=str.casefold): which of two names that fold alike comes first follows the set's order
    }
    Some((keys, shown.into_iter().map(|(_, d)| d).collect()))
}

struct Pair {
    left: i64,
    kind: &'static str,
    evidence: &'static str,
    auto: bool,
    reason: String,
    /// found by the canonical-name pass, whose order does not depend on a set
    ordered: bool,
}

/// `_provider_relation`: (shared id, conflicting providers).
fn relation(a: &Record, b: &Record) -> (bool, Vec<String>) {
    let mut shared = false;
    let mut conflicts = Vec::new();
    for (provider, ids) in &a.ids {
        let Some(other) = b.ids.get(provider) else { continue };
        if !ids.is_disjoint(other) {
            shared = true;
        } else if !ids.is_empty() && !other.is_empty() {
            conflicts.push(provider.clone());
        }
    }
    (shared, conflicts)
}

/// `_classify_pair`: (kind, evidence, auto-merge eligible, reason).
fn classify(a: &Record, b: &Record) -> Option<(&'static str, &'static str, bool, String)> {
    if a.key.is_empty() || b.key.is_empty() || a.id == b.id {
        return None;
    }
    let same = a.key == b.key;
    let (shared, conflicts) = relation(a, b);
    let alias = b.alias_keys.contains(&a.key) || a.alias_keys.contains(&b.key) || !a.alias_keys.is_disjoint(&b.alias_keys);
    Some(if !conflicts.is_empty() && (same || shared || alias) {
        (
            "review",
            "provider_conflict",
            false,
            format!(
                "The records share a name or alias, but have different confirmed IDs for {}. Keep separate until identity is verified.",
                conflicts.join(", ")
            ),
        )
    } else if same {
        (
            "strong_merge",
            "canonical_name",
            true,
            "The canonical names match after case, punctuation, spacing and diacritic normalization; no conflicting provider identity was found.".into(),
        )
    } else if shared {
        (
            "candidate_merge",
            "provider_id",
            true,
            "The names differ, but at least one namespaced provider ID is identical and no provider-ID conflict was found.".into(),
        )
    } else if alias {
        (
            "candidate_merge",
            "alias",
            false,
            "The records share a saved alias or one record's canonical name is an alias of the other. Keep in review unless another identity signal confirms the match.".into(),
        )
    } else {
        return None;
    })
}

fn release_tags() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)\b(?:PRT|XXX|HEVC|X265|X264|H265|H264|1080P|720P|2160P|4K|WEB(?:[- ]?DL)?|UHD|FHD|HDR|AAC|DTS|MP4|MKV|AV1)\b").expect("pattern"))
}

fn clean_fragment_name(value: &str) -> String {
    static WORDS: OnceLock<Regex> = OnceLock::new();
    let words = WORDS.get_or_init(|| Regex::new(r"(?i)\b(?:official|repack|proper|limited|remastered|extended|unrated|hdtv|bluray|brrip|webrip|xvid|avc)\b").expect("pattern"));
    let v = release_tags().replace_all(value, " ");
    let v = words.replace_all(&v, " ");
    let v: String = v.chars().map(|c| if matches!(c, '.' | '_' | '-') { ' ' } else { c }).collect();
    // `\s+` to one space (the plain characters hold no white space but the space), then .strip(" _.-")
    let v = v.split(' ').filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
    v.trim_matches([' ', '_', '.', '-']).to_string()
}

fn looks_like_title_fragment(value: &str) -> bool {
    const WORDS: [&str; 15] =
        ["sexy", "teen", "schoolgirl", "colombian", "creampie", "gangbang", "threesome", "compilation", "uncensored", "scene", "on1", "on4", "dap", "bts", "fullmovie"];
    let normalized: String = casefold(value).chars().map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() { c } else { ' ' }).collect();
    let tokens: Vec<&str> = normalized.split_whitespace().collect();
    !tokens.is_empty() && (release_tags().is_match(value) || (tokens.len() >= 3 && tokens.iter().any(|t| WORDS.contains(t))))
}

const UNKNOWN_KEY: &str = "unknownperformer";

/// `audit_performer_duplicates` from the read records (in id order); `None` for Python.
pub(crate) fn audit(records: &[Record]) -> Option<Value> {
    let mut parent: HashMap<i64, i64> = records.iter().map(|r| (r.id, r.id)).collect();
    fn find(parent: &mut HashMap<i64, i64>, mut v: i64) -> i64 {
        while parent[&v] != v {
            let grand = parent[&parent[&v]];
            parent.insert(v, grand);
            v = grand;
        }
        v
    }
    let mut pairs: Vec<Pair> = Vec::new();
    let mut pair_ids: HashSet<(i64, i64)> = HashSet::new();
    let mut add_pair = |parent: &mut HashMap<i64, i64>, a: &Record, b: &Record, ordered: bool| {
        if a.id == b.id {
            return;
        }
        let pair = (a.id.min(b.id), a.id.max(b.id));
        if pair_ids.contains(&pair) {
            return;
        }
        let Some((kind, evidence, auto, reason)) = classify(a, b) else { return };
        pair_ids.insert(pair);
        pairs.push(Pair { left: pair.0, kind, evidence, auto, reason, ordered });
        let (ra, rb) = (find(parent, pair.0), find(parent, pair.1));
        if ra != rb {
            parent.insert(ra.max(rb), ra.min(rb));
        }
    };
    // by canonical name, in the order the names are first met (a dict's order)
    let mut key_order: Vec<&str> = Vec::new();
    let mut by_key: HashMap<&str, Vec<&Record>> = HashMap::new();
    let mut by_provider: BTreeMap<(&str, &str), Vec<&Record>> = BTreeMap::new();
    let mut by_alias: BTreeMap<&str, Vec<&Record>> = BTreeMap::new();
    for r in records {
        if !r.key.is_empty() {
            by_key.entry(&r.key).or_insert_with(|| {
                key_order.push(&r.key);
                Vec::new()
            });
            by_key.get_mut(r.key.as_str())?.push(r);
        }
        for (provider, ids) in &r.ids {
            for id in ids {
                by_provider.entry((provider, id)).or_default().push(r);
            }
        }
        for alias in &r.alias_keys {
            by_alias.entry(alias).or_default().push(r);
        }
    }
    for key in &key_order {
        let group = &by_key[key];
        for (i, a) in group.iter().enumerate() {
            for b in &group[i + 1..] {
                add_pair(&mut parent, a, b, true);
            }
        }
    }
    // these follow the order of sets in Python: what depends on it is checked below
    for group in by_provider.values().chain(by_alias.values()) {
        for (i, a) in group.iter().enumerate() {
            for b in &group[i + 1..] {
                add_pair(&mut parent, a, b, false);
            }
        }
    }
    for r in records {
        for alias in &r.alias_keys {
            for other in by_key.get(alias.as_str()).map(Vec::as_slice).unwrap_or(&[]) {
                add_pair(&mut parent, r, other, false);
            }
        }
    }

    // the members of each joined set, in the order its root is first met
    let mut member_order: Vec<i64> = Vec::new();
    let mut members: HashMap<i64, Vec<&Record>> = HashMap::new();
    for r in records {
        let root = find(&mut parent, r.id);
        members
            .entry(root)
            .or_insert_with(|| {
                member_order.push(root);
                Vec::new()
            })
            .push(r);
    }
    let mut by_component: HashMap<i64, Vec<&Pair>> = HashMap::new();
    for p in &pairs {
        by_component.entry(find(&mut parent, p.left)).or_default().push(p);
    }
    let mut groups: Vec<(u8, String, Value)> = Vec::new();
    let mut grouped: HashSet<i64> = HashSet::new();
    for root in &member_order {
        let members = &members[root];
        if members.len() < 2 {
            continue;
        }
        let Some(relationships) = by_component.get(root) else { continue };
        let kinds: HashSet<&str> = relationships.iter().map(|p| p.kind).collect();
        let kind = if kinds.contains("review") {
            "review"
        } else if kinds.contains("candidate_merge") {
            "candidate_merge"
        } else {
            "strong_merge"
        };
        let (title, mut treatment) = match kind {
            "strong_merge" => ("Same canonical name and compatible provider IDs", "Strong candidate for merging"),
            "candidate_merge" => ("Shared alias or provider identity", "Candidate for merging"),
            _ => ("Identity evidence conflicts", "Review before merging"),
        };
        // " ".join(dict.fromkeys(reasons)): the canonical-name pairs come first in a set order; the rest in an order Python's sets decide
        let mut reasons: Vec<&str> = Vec::new();
        for p in relationships.iter().filter(|p| p.ordered) {
            if !reasons.contains(&p.reason.as_str()) {
                reasons.push(&p.reason);
            }
        }
        let mut later: Vec<&str> = Vec::new();
        for p in relationships.iter().filter(|p| !p.ordered) {
            if !reasons.contains(&p.reason.as_str()) && !later.contains(&p.reason.as_str()) {
                later.push(&p.reason);
            }
        }
        if later.len() > 1 {
            return None;
        }
        reasons.extend(later);
        let mut sorted: Vec<&Record> = members.clone();
        sorted.sort_by(|a, b| b.video_count.cmp(&a.video_count).then(b.ids.len().cmp(&a.ids.len())).then(casefold(&a.name).cmp(&casefold(&b.name))).then(a.id.cmp(&b.id)));
        let contains_unknown = members.iter().any(|m| m.key == UNKNOWN_KEY);
        let auto = relationships.iter().all(|p| p.auto && matches!(p.evidence, "canonical_name" | "provider_id")) && !contains_unknown;
        let evidence: BTreeSet<&str> = relationships.iter().map(|p| p.evidence).collect();
        if contains_unknown {
            treatment = "Keep separate — Unknown Performer is a protected fallback entity";
        } else if auto {
            treatment = "Eligible for automatic high-confidence cleanup";
        } else if evidence.contains("alias") && !evidence.contains("canonical_name") && !evidence.contains("provider_id") {
            treatment = "Keep in performer review/suggestions; alias-only evidence is not enough for automatic merging";
        }
        let order = match kind {
            "strong_merge" => 0,
            "candidate_merge" => 1,
            _ => 2,
        };
        groups.push((
            order,
            casefold(&sorted[0].name),
            json!({
                "kind": kind,
                "title": title,
                "recommended_treatment": treatment,
                "reason": reasons.join(" "),
                "performers": sorted.iter().map(|r| r.public()).collect::<Vec<_>>(),
                "pair_evidence": relationships.len(),
                "auto_merge_eligible": auto,
                "contains_unknown_performer": contains_unknown,
                "evidence_types": evidence,
            }),
        ));
        grouped.extend(members.iter().map(|m| m.id));
    }

    let suggestions = fuzzy_suggestions(records, &grouped)?;
    groups.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut out: Vec<Value> = groups.into_iter().map(|g| g.2).collect();
    let suggestion_total = suggestions.len();
    let returned: Vec<Value> = suggestions.into_iter().take(500).collect();
    for s in &returned {
        for p in s["performers"].as_array()? {
            grouped.insert(p["id"].as_i64()?);
        }
    }
    let returned_count = returned.len();
    out.extend(returned);

    let mut junk: Vec<(i64, String, Value)> = Vec::new();
    for row in records {
        let name = py_strip(&row.name);
        if name.is_empty() || canonical_key(name) == UNKNOWN_KEY || !looks_like_title_fragment(name) {
            continue;
        }
        let clean_key = canonical_key(&clean_fragment_name(name));
        let mut candidates: Vec<(f64, i64, String, &Record)> = Vec::new();
        for other in records {
            if other.id == row.id {
                continue;
            }
            let other_name = py_strip(&other.name);
            if other_name.is_empty() || looks_like_title_fragment(other_name) || canonical_key(other_name) == UNKNOWN_KEY {
                continue;
            }
            let other_key = canonical_key(other_name);
            let mut r = if !clean_key.is_empty() && !other_key.is_empty() { ratio(&clean_key, &other_key)? } else { 0.0 };
            let (lc, lo) = (clean_key.chars().count(), other_key.chars().count());
            if !clean_key.is_empty() && clean_key == other_key {
                r = 1.0;
            } else if !clean_key.is_empty() && (other_key.contains(&clean_key) || clean_key.contains(&other_key)) && lc.min(lo) >= 8 {
                r = r.max(lc.min(lo) as f64 / lc.max(lo) as f64);
            }
            if r >= 0.72 {
                candidates.push((r, other.video_count, casefold(other_name), other));
            }
        }
        candidates.sort_by(|a, b| b.0.total_cmp(&a.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
        let target = candidates.first().map(|c| c.3.public());
        let mut reason = vec!["Performer name contains a release/technical tag or likely title fragment.".to_string()];
        if let (Some(t), Some(best)) = (&target, candidates.first()) {
            reason.push(format!("Possible keeper: {} ({}% similarity after cleanup).", t["name"].as_str()?, (best.0 * 100.0).round_ties_even() as i64));
        }
        reason.push(
            if row.video_count != 0 {
                "This record has linked videos; delete is prohibited until those links are merged."
            } else {
                "No linked videos; deletion is available after confirmation if no merge target is appropriate."
            }
            .into(),
        );
        let treatment = match &target {
            Some(t) => format!("Merge into {}", t["name"].as_str()?),
            None if row.video_count != 0 => "Choose a merge target before removing linked records".into(),
            None => "Review, then delete if confirmed junk".into(),
        };
        junk.push((
            row.video_count,
            casefold(&row.name),
            json!({
                "kind": "junk_fragment",
                "title": "Likely filename/title fragment",
                "recommended_treatment": treatment,
                "reason": reason.join(" "),
                "performers": [row.public()],
                "suggested_target": target,
                "junk_reason": if release_tags().is_match(name) { "release_tag" } else { "title_fragment" },
                "auto_merge_eligible": false,
                "video_linked": row.video_count != 0,
            }),
        ));
        grouped.insert(row.id);
    }
    junk.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    out.extend(junk.into_iter().map(|j| j.2));

    let count = |kind: &str| out.iter().filter(|g| g["kind"] == kind).count();
    Some(json!({
        "ok": true,
        "performer_count": records.len(),
        "group_count": out.len(),
        "strong_merge_groups": count("strong_merge"),
        "candidate_merge_groups": count("candidate_merge"),
        "review_groups": count("review"),
        "suggestion_groups": suggestion_total,
        "suggestion_groups_returned": returned_count,
        "junk_fragment_groups": count("junk_fragment"),
        "unmatched_performer_count": records.len().saturating_sub(grouped.len()),
        "suggestions_truncated": suggestion_total > returned_count,
        "groups": out,
    }))
}

/// `_fuzzy_name_candidates`, sorted; `None` for Python.
fn fuzzy_suggestions(records: &[Record], excluded: &HashSet<i64>) -> Option<Vec<Value>> {
    let mut keys: BTreeMap<&str, Vec<&Record>> = BTreeMap::new();
    for r in records {
        if !excluded.contains(&r.id) && r.key.chars().count() >= 6 {
            keys.entry(&r.key).or_default().push(r);
        }
    }
    let grams_of = |key: &str| -> HashSet<String> {
        let chars: Vec<char> = key.chars().collect();
        let size = if chars.len() >= 8 { 3 } else { 2 };
        chars.windows(size).map(|w| w.iter().collect()).collect()
    };
    let mut gram_keys: HashMap<String, HashSet<&str>> = HashMap::new();
    for key in keys.keys() {
        for g in grams_of(key) {
            gram_keys.entry(g).or_default().insert(key);
        }
    }
    let mut out: Vec<(f64, String, String, Value)> = Vec::new();
    for key in keys.keys() {
        let mut nearby: BTreeSet<&str> = BTreeSet::new();
        for g in grams_of(key) {
            nearby.extend(gram_keys.get(&g).into_iter().flatten().copied());
        }
        for other in nearby {
            if other <= *key {
                continue;
            }
            let (lk, lo) = (key.chars().count(), other.chars().count());
            if lk.abs_diff(lo) as i64 > 2.max((lk.max(lo) as f64 * 0.18) as i64) {
                continue;
            }
            let r = ratio(key, other)?;
            if r < 0.84 {
                continue;
            }
            for a in &keys[key] {
                for b in &keys[other] {
                    if !relation(a, b).1.is_empty() {
                        continue;
                    }
                    let similarity = round3(r);
                    out.push((
                        similarity,
                        casefold(&a.name),
                        casefold(&b.name),
                        json!({
                            "kind": "suggest_review",
                            "evidence": "fuzzy_name",
                            "auto_merge_eligible": false,
                            "title": "Similar but not identical names",
                            "recommended_treatment": "Suggest for review only",
                            "reason": format!("Names are similar ({:.0}%) but there is no reliable identity evidence. Keep separate unless another source confirms the match.", r * 100.0),
                            "similarity": similarity,
                            "performers": [a.public(), b.public()],
                        }),
                    ));
                }
            }
        }
    }
    out.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    // a full tie keeps the order Python's sets gave
    if out.windows(2).any(|w| w[0].0 == w[1].0 && w[0].1 == w[1].1 && w[0].2 == w[1].2) {
        return None;
    }
    Some(out.into_iter().map(|s| s.3).collect())
}

/// `int(v)` of an id column.
fn int_of(v: ValueRef<'_>) -> Option<i64> {
    match v {
        ValueRef::Integer(i) => Some(i),
        _ => None,
    }
}

/// Python's truth value of a column.
fn truthy(v: ValueRef<'_>) -> bool {
    match v {
        ValueRef::Null => false,
        ValueRef::Integer(i) => i != 0,
        ValueRef::Real(f) => f != 0.0,
        ValueRef::Text(t) | ValueRef::Blob(t) => !t.is_empty(),
    }
}

/// `str(v)` of a text or integer column.
fn text_of(v: ValueRef<'_>) -> Option<String> {
    match v {
        ValueRef::Text(t) => std::str::from_utf8(t).ok().map(str::to_string),
        ValueRef::Integer(i) => Some(i.to_string()),
        _ => None,
    }
}

/// The performers of this mode as the audit reads them; `None` for Python.
fn read_records(c: &ax_db::rusqlite::Connection) -> ax_db::rusqlite::Result<Option<Vec<Record>>> {
    let mut counts: HashMap<i64, i64> = HashMap::new();
    let mut stmt = c.prepare(
        "SELECT performer_id, COUNT(DISTINCT video_id) AS n FROM (SELECT performer_id, video_id FROM video_performers \
         UNION SELECT performer_id, video_id FROM local_video_performers) GROUP BY performer_id",
    )?;
    let mut q = stmt.query([])?;
    while let Some(r) = q.next()? {
        let (Some(id), Some(n)) = (int_of(r.get_ref(0)?), int_of(r.get_ref(1)?)) else { return Ok(None) };
        counts.insert(id, n);
    }
    let has_metadata: bool = c.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='entity_metadata'", [], |r| r.get::<_, i64>(0))? > 0;
    let mut metadata: HashMap<i64, Ids> = HashMap::new();
    if has_metadata {
        let mut stmt =
            c.prepare("SELECT entity_id, provider, provider_id FROM entity_metadata WHERE entity_type='performer' AND provider_id IS NOT NULL AND TRIM(provider_id)<>''")?;
        let mut q = stmt.query([])?;
        while let Some(r) = q.next()? {
            let Some(entity) = int_of(r.get_ref(0)?) else { return Ok(None) };
            let provider = match r.get_ref(1)? {
                ValueRef::Null => String::new(),
                v => match text_of(v) {
                    Some(t) if plain(&t) => casefold(py_strip(&t)),
                    _ => return Ok(None),
                },
            };
            let Some(pid) = text_of(r.get_ref(2)?) else { return Ok(None) };
            metadata.entry(entity).or_default().entry(provider).or_default().insert(py_strip(&pid).to_string());
        }
    }
    let mut stmt = c.prepare("SELECT * FROM performers ORDER BY id")?;
    let names: Vec<String> = stmt.column_names().map(str::to_string).collect();
    let col = |n: &str| names.iter().position(|c| c == n);
    let (Some(id_col), Some(name_col)) = (col("id"), col("name")) else { return Ok(None) };
    let (aliases_col, ids_col, image_col, locked_col) = (col("aliases"), col("provider_ids"), col("image"), col("name_locked"));
    let mut records = Vec::new();
    let mut q = stmt.query([])?;
    while let Some(r) = q.next()? {
        let get = |i: Option<usize>| -> ax_db::rusqlite::Result<ValueRef<'_>> { i.map_or(Ok(ValueRef::Null), |i| r.get_ref(i)) };
        // Python's sqlite3 cannot read a row with text that is not UTF-8 in any column of SELECT *
        for i in 0..names.len() {
            if let ValueRef::Text(t) = r.get_ref(i)? {
                if std::str::from_utf8(t).is_err() {
                    return Ok(None);
                }
            }
        }
        let Some(id) = int_of(r.get_ref(id_col)?) else { return Ok(None) };
        let name = match r.get_ref(name_col)? {
            ValueRef::Null => String::new(),
            ValueRef::Text(t) => match std::str::from_utf8(t) {
                Ok(s) if plain(s) => s.to_string(),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        let Some(mut ids) = id_map(get(ids_col)?) else { return Ok(None) };
        for (provider, more) in metadata.get(&id).cloned().unwrap_or_default() {
            ids.entry(provider).or_default().extend(more);
        }
        let Some((alias_keys, aliases)) = aliases_of(get(aliases_col)?) else { return Ok(None) };
        let image = get(image_col)?;
        let has_image = match image {
            ValueRef::Text(t) => std::str::from_utf8(t).map(|s| !py_strip(s).is_empty()).unwrap_or(false),
            v => truthy(v),
        };
        records.push(Record {
            id,
            key: canonical_key(&name),
            name,
            ids,
            alias_keys,
            aliases,
            video_count: counts.get(&id).copied().unwrap_or(0),
            has_image,
            name_locked: truthy(get(locked_col)?),
        });
    }
    Ok(Some(records))
}

impl Native {
    pub(crate) async fn performer_duplicate_audit(&self, request: &HeaderMap) -> Option<Response<Body>> {
        let read = self.db.read(read_records).await;
        let records = match read {
            Ok(found) => found?,
            Err(e) => return self.reply(Err(e), request, "performer duplicate audit"),
        };
        Some(json_response(request, serde_json::to_vec(&audit(&records)?).unwrap_or_default()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_and_keys_like_python() {
        // difflib.SequenceMatcher(None, a, b).ratio() and entity_identity.canonical_key in Python 3
        for (a, b, want) in [
            ("avastone", "avastones", 0.9411764705882353),
            ("abcd", "bcda", 0.75),
            ("katherinejames", "katharinejames", 0.9285714285714286),
            ("", "", 1.0),
            ("ab", "", 0.0),
            ("abxcdyab", "abcdab", 0.8571428571428571),
        ] {
            assert_eq!(ratio(a, b), Some(want), "{a} {b}");
        }
        assert_eq!(canonical_key("Zoë Castellanos-Whitfield"), "zoecastellanoswhitfield");
        assert_eq!(canonical_key("  STRAßE_Ĳssel. "), "strasseijssel");
        assert_eq!(display_name(" a \u{a0} b\u{1f}c "), "a b c");
        assert!(!plain("Zoë ı") && !plain("a\tb") && plain("Zoë Ĳ"));
    }

    #[test]
    fn rounding_follows_python() {
        // f"{x:.0%}" and round() round half to even, on the same double
        assert_eq!((format!("{:.0}", 84.5), format!("{:.0}", 85.5), format!("{:.0}", 0.5)), ("84".into(), "86".into(), "0".into()));
        assert_eq!(((84.5f64).round_ties_even(), (85.5f64).round_ties_even()), (84.0, 86.0));
    }

    #[test]
    fn fragments_like_python() {
        // _looks_like_title_fragment and _clean_fragment_name
        assert!(looks_like_title_fragment("Ava.Stone.1080p.WEB-DL"));
        assert!(looks_like_title_fragment("hot teen scene"));
        assert!(!looks_like_title_fragment("Ava Stone"));
        assert!(!looks_like_title_fragment("teen scene"));
        assert_eq!(clean_fragment_name("Ava.Stone.1080p.WEB-DL"), "Ava Stone");
        assert_eq!(clean_fragment_name("-Mia_Rivera  Official HEVC-"), "Mia Rivera");

        // a keeper needs 72% after cleanup: "chloeprk" against "chloeyparkes" is difflib's 0.8
        let record = |id: i64, name: &str| Record {
            id,
            name: name.into(),
            key: canonical_key(name),
            ids: Ids::new(),
            alias_keys: HashSet::new(),
            aliases: Vec::new(),
            video_count: 0,
            has_image: false,
            name_locked: false,
        };
        let out = audit(&[record(1, "Chloe.Prk.1080p"), record(2, "Chloey Parkes")]).expect("answered");
        let junk = out["groups"].as_array().unwrap().iter().find(|g| g["kind"] == "junk_fragment").expect("junk group");
        assert_eq!(junk["suggested_target"]["id"], 2);
        assert!(junk["reason"].as_str().unwrap().contains("Possible keeper: Chloey Parkes (80% similarity after cleanup)."));
    }
}
