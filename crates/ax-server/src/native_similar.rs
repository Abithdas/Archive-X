//! Step 6 batch 8: `GET /api/performers/{id}/similar` (`routes_entity_pages.performer_similar` with `metadata/performer_similarity.py`).
//!
//! Performers of the same gender ranked by the profile details providers gave (country, age, ethnicity, hair colour, breast type, cup
//! size). The scoring is Python's, step by step, in the same order (the float sums too, so the scores are the same numbers). Python's text
//! rules reach past ASCII (`casefold`, Unicode `\w` and `\d`, `float()` with underscores), so any detail text that is not ASCII, any float
//! among the details (serde_json reads a long integer as one), and the other spellings each rule names go to Python.
//!
//! Python uses the computer's local date for ages. The front door has no time zone, but the local date is always within a day of the UTC
//! date, so the answer is worked out for the UTC date and the days either side: when all three agree it is Python's answer; otherwise the
//! request goes to Python.
//!
//! `/api/performers` is content-filtered: the performers, the videos they are counted by and the metadata rows read through the filtered
//! views and the content guard, as in Python.

use std::collections::HashMap;

use ax_config::pyfmt::{py_strip, py_truthy};
use ax_db::rusqlite::types::ValueRef;
use hyper::{HeaderMap, Response, StatusCode};
use serde_json::{json, Map, Value};

use crate::auth::json_error;
use crate::native::{entity_hidden, query_params, Native};
use crate::native_mapping::python_json_value;
use crate::optimize::json_response;
use crate::proxy::Body;

const LABELS: [(&str, &str); 7] = [
    ("gender", "Gender"),
    ("country", "Country"),
    ("age", "Age"),
    ("ethnicity", "Ethnicity"),
    ("hair_color", "Hair color"),
    ("breast_type", "Breast type"),
    ("cup_size", "Cup size"),
];

fn weight(field: &str) -> f64 {
    match field {
        "gender" | "hair_color" => 1.0,
        "country" | "age" | "ethnicity" => 1.2,
        _ => 1.1, // breast_type, cup_size
    }
}

/// `_FIELD_ALIASES` read backwards.
fn alias(key: &str) -> &str {
    match key {
        "gender" | "sex" => "gender",
        "country" | "nationality" | "country_of_origin" | "country_of_birth" | "origin_country" => "country",
        "birth_date" | "birthdate" | "date_of_birth" | "born" => "birth_date",
        "age" | "current_age" | "performer_age" => "age",
        "ethnicity" | "ethnic_group" | "ethnic_origin" => "ethnicity",
        "hair_color" | "hair_colour" | "haircolor" | "hair" => "hair_color",
        "breast_type" | "breasttype" | "breasts" | "breast" => "breast_type",
        "cup_size" | "cupsize" | "cup" => "cup_size",
        other => other,
    }
}

const FIELDS: [&str; 8] = ["gender", "country", "birth_date", "age", "ethnicity", "hair_color", "breast_type", "cup_size"];

/// `_field_key`: camelCase split, every run of other characters one underscore, `strip("_")`, `casefold()`, then the alias. Only ASCII
/// letters and digits survive the second step, so `casefold` is `to_ascii_lowercase` here.
pub(crate) fn field_key(raw: &str) -> String {
    let chars: Vec<char> = py_strip(raw).chars().collect();
    // re.sub(r"([a-z0-9])([A-Z])", r"\1_\2"): matches never overlap, so after a match the scan goes on after its second character
    let mut split = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if (c.is_ascii_lowercase() || c.is_ascii_digit()) && chars.get(i + 1).is_some_and(|n| n.is_ascii_uppercase()) {
            split.push(c);
            split.push('_');
            split.push(chars[i + 1]);
            i += 2;
        } else {
            split.push(c);
            i += 1;
        }
    }
    let mut out = String::new();
    let mut gap = false;
    for c in split.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            gap = false;
        } else if !gap {
            out.push('_');
            gap = true;
        }
    }
    alias(&out.trim_matches('_').to_ascii_lowercase()).to_string()
}

/// `_present`: not None, "", [] or {}.
fn present(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        Some(_) => true,
    }
}

fn has_float(v: &Value) -> bool {
    match v {
        Value::Number(n) => !(n.is_i64() || n.is_u64()),
        Value::Array(a) => a.iter().any(has_float),
        Value::Object(o) => o.values().any(has_float),
        _ => false,
    }
}

/// `str(value)` when it is ASCII (Python's `repr` for lists and objects); `None` otherwise, and for floats.
fn ascii_str(v: &Value) -> Option<String> {
    if has_float(v) {
        return None;
    }
    let s = ax_db::settings::py_str(v);
    s.is_ascii().then_some(s)
}

/// `str(v or "")`.
fn str_or_empty(v: Option<&Value>) -> Option<String> {
    match v {
        Some(v) if py_truthy(v) => ascii_str(v),
        _ => Some(String::new()),
    }
}

/// A metadata row: its provider and its `normalized` column.
pub(crate) struct MetaRow {
    pub provider: Option<String>,
    pub normalized: Value,
}

/// `extract_performer_details`: StashDB first, then ThePornDB, then the rest by name, the first value of each detail kept.
pub(crate) fn extract_details(rows: &[&MetaRow]) -> Option<Map<String, Value>> {
    let mut keyed = Vec::new();
    for row in rows {
        let provider = py_strip(row.provider.as_deref().unwrap_or(""));
        if !provider.is_ascii() {
            return None; // casefold reaches past ASCII
        }
        let provider = provider.to_ascii_lowercase();
        let rank = match provider.as_str() {
            "stashdb" => 0,
            "theporndb" | "tpdb" | "porn_db" => 1,
            _ => 2,
        };
        keyed.push(((rank, provider), *row));
    }
    // rows with the same key keep the order of an unordered query, which need not be Python's: those go to Python
    let mut seen = std::collections::HashSet::new();
    if !keyed.iter().all(|(k, _)| seen.insert(k.clone())) {
        return None;
    }
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    let mut result = Map::new();
    for (_, row) in keyed {
        let payload = match &row.normalized {
            Value::String(text) => match serde_json::from_str::<Value>(text) {
                Ok(v) => v,
                // Python's json takes some text serde_json refuses (NaN, Infinity, a lone surrogate escape): Python's
                Err(_) => return None,
            },
            other => other.clone(),
        };
        let Value::Object(payload) = payload else { continue };
        let (details, nested) = match payload.get("details") {
            Some(Value::Object(d)) => (d.clone(), true),
            _ => (payload.clone(), false),
        };
        let mut entries: Vec<(String, Value)> = details.into_iter().collect();
        if nested {
            entries.extend(payload.iter().filter(|(k, _)| !matches!(k.as_str(), "details" | "id" | "name" | "aliases" | "images")).map(|(k, v)| (k.clone(), v.clone())));
        }
        for (raw_key, value) in entries {
            let key = field_key(&raw_key);
            if key == "measurements" {
                if let Value::Object(m) = &value {
                    for (mk, mv) in m {
                        if field_key(mk) == "cup_size" && present(Some(mv)) && !present(result.get("cup_size")) {
                            result.insert("cup_size".into(), mv.clone());
                        }
                    }
                    continue;
                }
            }
            if !FIELDS.contains(&key.as_str()) {
                continue;
            }
            if present(Some(&value)) && !present(result.get(&key)) {
                result.insert(key, value);
            }
        }
    }
    Some(result)
}

/// `normalize_gender(value)`.
pub(crate) fn normalize_gender(v: Option<&Value>) -> Option<String> {
    let text = str_or_empty(v)?.to_ascii_lowercase();
    let words: Vec<&str> = text.split(|c: char| !c.is_ascii_lowercase()).filter(|w| !w.is_empty()).collect();
    let text = words.join(" ");
    if text.contains("trans") {
        return Some("trans".into());
    }
    Some(
        match text.as_str() {
            "f" | "woman" | "women" | "female" => "female",
            "m" | "man" | "men" | "male" => "male",
            other => other,
        }
        .to_string(),
    )
}

/// `_simple_text`.
fn simple_text(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::Array(items)) => {
            let mut parts = Vec::new();
            for item in items {
                let t = simple_text(Some(item))?;
                if !t.is_empty() {
                    parts.push(t);
                }
            }
            Some(parts.join(" "))
        }
        Some(Value::Object(o)) => {
            for key in ["name", "label", "value", "title"] {
                if present(o.get(key)) {
                    return simple_text(o.get(key));
                }
            }
            Some(String::new())
        }
        other => {
            let text = py_strip(&str_or_empty(other)?).to_ascii_lowercase().replace('&', " and ");
            // [^\w]+ -> " ", then split on whitespace: the words of letters, digits and "_"
            let words: Vec<&str> = text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).filter(|w| !w.is_empty()).collect();
            Some(words.join(" "))
        }
    }
}

/// `normalize_attribute` for the five compared by name.
pub(crate) fn normalize_attribute(field: &str, v: Option<&Value>) -> Option<String> {
    let text = simple_text(v)?;
    if text.is_empty() {
        return Some(text);
    }
    let mapped = match field {
        "country" => match text.as_str() {
            "us" | "usa" | "u s a" | "united states of america" | "america" => "united states",
            "uk" | "great britain" | "britain" | "england" | "scotland" | "wales" => "united kingdom",
            "czechia" => "czech republic",
            "russian federation" => "russia",
            "republic of korea" | "korea south" => "south korea",
            t => t,
        },
        "hair_color" => match text.as_str() {
            "blond" | "blonde hair" | "blond hair" => "blonde",
            "brunette" | "brown hair" | "brown haired" => "brown",
            "redhead" | "red hair" | "ginger" => "red",
            "grey" | "gray hair" | "grey hair" => "gray",
            "black hair" => "black",
            "white hair" => "white",
            t => t,
        },
        "breast_type" => match text.as_str() {
            "fake" | "implants" | "implant" | "enhanced" | "artificial" | "augmented breasts" => "augmented",
            "real" | "natural breasts" | "unaugmented" => "natural",
            t => t,
        },
        "cup_size" => {
            // \bcup\b over words of [a-z0-9_] joined by single spaces: the words that are exactly "cup"
            let words: Vec<&str> = text.split(' ').filter(|w| *w != "cup" && !w.is_empty()).collect();
            let text = words.join(" ");
            // re.fullmatch(r"\d{1,2}\s*([a-z]{1,3})"): "34dd" or "34 dd" gives the cup
            let digits = text.bytes().take_while(u8::is_ascii_digit).count();
            let rest = text[digits..].trim_start_matches(' ');
            let text = if (1..=2).contains(&digits) && (1..=3).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_lowercase()) { rest.to_string() } else { text };
            return Some(text.replace(' ', ""));
        }
        _ => text.as_str(), // ethnicity
    };
    Some(mapped.to_string())
}

/// `float(text)` for ASCII text; `None` for what only Python reads (underscores). `Some(None)` is a `ValueError`.
fn py_float(text: &str) -> Option<Option<f64>> {
    if text.contains('_') {
        return None;
    }
    Some(text.parse::<f64>().ok())
}

/// `_parse_age`.
fn parse_age(v: Option<&Value>) -> Option<Option<f64>> {
    let Some(v) = v.filter(|v| present(Some(v))) else { return Some(None) };
    if v.is_boolean() {
        return Some(None);
    }
    let s = ascii_str(v)?;
    let cleaned = py_strip(&py_strip(&s).replace("years", "").replace("year", "")).to_string();
    if let Some(n) = py_float(&cleaned)? {
        if (0.0..=120.0).contains(&n) {
            return Some(Some(n));
        }
    }
    // re.search(r"(?<!\d)(\d{1,3}(?:\.\d+)?)"): the first digit not after a digit, up to three digits, then a fraction
    let b = s.as_bytes();
    let Some(start) = (0..b.len()).find(|&i| b[i].is_ascii_digit() && (i == 0 || !b[i - 1].is_ascii_digit())) else { return Some(None) };
    let mut end = start;
    while end < b.len() && end - start < 3 && b[end].is_ascii_digit() {
        end += 1;
    }
    if end + 1 < b.len() && b[end] == b'.' && b[end + 1].is_ascii_digit() {
        end += 1;
        while end < b.len() && b[end].is_ascii_digit() {
            end += 1;
        }
    }
    let n: f64 = s[start..end].parse().ok()?;
    Some((0.0..=120.0).contains(&n).then_some(n))
}

/// Days since 1970-01-01 of a proleptic Gregorian date (`date.toordinal()` less a constant).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn year_of(days: i64) -> i64 {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    yoe + era * 400 + i64::from(m <= 2)
}

/// `date.fromisoformat` of `YYYY-MM-DD`: the day number, or `None` for a date that does not exist (Python's `ValueError`).
fn iso_date(raw: &str) -> Option<i64> {
    let b = raw.as_bytes();
    let num = |r: std::ops::Range<usize>| raw[r].parse::<i64>().ok();
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let last = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    (b.len() == 10 && y >= 1 && (1..=last).contains(&d)).then(|| days_from_civil(y, m, d))
}

/// `_age_from_details` on day `today` (days since 1970-01-01). `None`: Python reads this birth date its own way.
fn age_from_details(details: &Map<String, Value>, today: i64) -> Option<Option<f64>> {
    let full = str_or_empty(details.get("birth_date"))?;
    let raw: String = py_strip(&full).chars().take(10).collect();
    if !raw.is_empty() {
        let b = raw.as_bytes();
        let shaped = b.len() == 10 && b[4] == b'-' && b[7] == b'-' && b.iter().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit());
        // Python 3.11+ also reads YYYYMMDD and week dates (2020-W01-1): those go to Python
        if !shaped && (raw.contains('W') || (b.len() == 8 && b.iter().all(u8::is_ascii_digit))) {
            return None;
        }
        match if shaped { iso_date(&raw) } else { None } {
            Some(born) => {
                let age = (today - born) as f64 / 365.2425;
                if (0.0..=120.0).contains(&age) {
                    return Some(Some(age));
                }
            }
            None => {
                let year = (b.len() == 4 && b.iter().all(u8::is_ascii_digit) && matches!(&raw[..2], "18" | "19" | "20")).then(|| raw.parse::<i64>().unwrap_or(0));
                if let Some(year) = year {
                    let age = (year_of(today) - year) as f64 - 0.5;
                    if (0.0..=120.0).contains(&age) {
                        return Some(Some(age));
                    }
                }
            }
        }
    }
    parse_age(details.get("age"))
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Comparison {
    score: f64,
    matched: Vec<&'static str>,
    compared: Vec<&'static str>,
    matched_details: usize,
    compared_details: usize,
    coverage: f64,
}

/// `score_performer_similarity`. `Some(None)`: not comparable.
pub(crate) fn score(target_gender: &Value, target: &Map<String, Value>, candidate_gender: &Value, candidate: &Map<String, Value>, today: i64) -> Option<Option<Comparison>> {
    let pick = |g: &Value, d: &Map<String, Value>| if py_truthy(g) { Some(g.clone()) } else { d.get("gender").cloned() };
    let a = normalize_gender(pick(target_gender, target).as_ref())?;
    let b = normalize_gender(pick(candidate_gender, candidate).as_ref())?;
    if !(a == "male" || a == "female") || a != b {
        return Some(None);
    }
    let mut scores: Vec<(&'static str, f64)> = vec![("gender", 1.0)];
    let mut compared = vec!["gender"];
    let mut matched = vec!["gender"];
    let target_age = age_from_details(target, today)?;
    let candidate_age = age_from_details(candidate, today)?;
    let mut target_known = 0;
    for field in ["country", "ethnicity", "hair_color", "breast_type", "cup_size"] {
        let x = normalize_attribute(field, target.get(field))?;
        let y = normalize_attribute(field, candidate.get(field))?;
        if !x.is_empty() {
            target_known += 1;
        }
        if x.is_empty() || y.is_empty() {
            continue;
        }
        let s = if x == y { 1.0 } else { 0.0 };
        scores.push((field, s));
        compared.push(field);
        if s >= 0.999 {
            matched.push(field);
        }
    }
    if target_age.is_some() {
        target_known += 1;
    }
    if let (Some(x), Some(y)) = (target_age, candidate_age) {
        let s = (1.0 - (x - y).abs() / 12.0).max(0.0);
        scores.push(("age", s));
        compared.push("age");
        if s >= 0.60 {
            matched.push("age");
        }
    }
    let matched_details = matched.iter().filter(|f| **f != "gender").count();
    let compared_details = compared.iter().filter(|f| **f != "gender").count();
    if compared_details == 0 || matched_details == 0 {
        return Some(None);
    }
    // sum() starts from 0 and adds in the dict's order: the same additions, so the same float
    let total: f64 = scores.iter().fold(0.0, |t, (f, _)| t + weight(f));
    let sum: f64 = scores.iter().fold(0.0, |t, (f, s)| t + s * weight(f));
    let score = if total != 0.0 { sum / total } else { 0.0 };
    let coverage = compared_details as f64 / target_known.max(1) as f64;
    let in_order = |list: &[&'static str]| LABELS.iter().filter(|(f, _)| list.contains(f)).map(|(_, l)| *l).collect::<Vec<_>>();
    Some(Some(Comparison {
        score: score.clamp(0.0, 1.0),
        matched: in_order(&matched),
        compared: in_order(&compared),
        matched_details,
        compared_details,
        coverage: coverage.clamp(0.0, 1.0),
    }))
}

/// Python's `round(x, 3)` (both round the exact binary value, halves to even).
fn round3(x: f64) -> f64 {
    format!("{x:.3}").parse().unwrap_or(x)
}

/// `str(name or "").casefold()` as a sort key: `None` for letters whose case folding differs from their lower case (outside Latin-1 and
/// Latin Extended-A, or ß, ŉ, ſ).
fn fold_key(v: Option<&Value>) -> Option<String> {
    let s = match v {
        Some(Value::String(s)) => s.clone(),
        Some(v) if py_truthy(v) => ascii_str(v)?,
        _ => String::new(),
    };
    if s.chars().any(|c| !c.is_ascii() && (!('\u{c0}'..='\u{17f}').contains(&c) || matches!(c, '\u{df}' | '\u{149}' | '\u{17f}'))) {
        return None;
    }
    Some(s.to_lowercase())
}

/// What the read gives the ranking.
pub(crate) struct Read {
    pub target: Map<String, Value>,
    /// The candidates of Python's query for the target's gender (none when the target has no usable gender).
    pub candidates: Vec<Map<String, Value>>,
    pub meta: HashMap<i64, Vec<MetaRow>>,
}

fn details_of(read: &Read, pid: i64) -> Option<Map<String, Value>> {
    extract_details(&read.meta.get(&pid).map(|rows| rows.iter().collect::<Vec<_>>()).unwrap_or_default())
}

/// The target's gender as the route has it: its own, else the providers'.
fn target_gender(read: &Read, id: i64) -> Option<String> {
    let details = details_of(read, id)?;
    let own = read.target.get("gender").unwrap_or(&Value::Null);
    normalize_gender(if py_truthy(own) { Some(own) } else { details.get("gender") })
}

/// The whole answer for one day, or `None` for Python.
pub(crate) fn answer(read: &Read, id: i64, limit: usize, today: i64) -> Option<Value> {
    let target_details = details_of(read, id)?;
    let target_gender = target_gender(read, id)?;
    if !matches!(target_gender.as_str(), "female" | "male" | "trans") {
        return Some(json!({ "performer": read.target, "items": [], "reason": "gender_required" }));
    }
    let tg = Value::String(target_gender.clone());
    let mut ranked = Vec::new();
    for candidate in &read.candidates {
        let cid = candidate.get("id").and_then(Value::as_i64)?;
        let details = details_of(read, cid)?;
        let own = candidate.get("gender").unwrap_or(&Value::Null);
        let cg = normalize_gender(if py_truthy(own) { Some(own) } else { details.get("gender") })?;
        let Some(c) = score(&tg, &target_details, &Value::String(cg), &details, today)? else { continue };
        let ranking = c.score * (0.70 + 0.30 * c.coverage);
        let count = match candidate.get("video_count") {
            Some(Value::Number(n)) => n.as_i64()?,
            _ => return None,
        };
        let name = fold_key(candidate.get("name"))?;
        ranked.push((ranking, c.score, c.matched_details, c.coverage, c.compared_details, count, name, candidate, c));
    }
    // sort by (-ranking, -score, -matched, -coverage, -compared, -count, name); stable, as Python's sort is
    ranked.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then(b.1.total_cmp(&a.1))
            .then(b.2.cmp(&a.2))
            .then(b.3.total_cmp(&a.3))
            .then(b.4.cmp(&a.4))
            .then(b.5.cmp(&a.5))
            .then(a.6.cmp(&b.6))
    });
    let mut items = Vec::new();
    for (_, _, _, _, _, _, _, candidate, c) in ranked.into_iter().take(limit) {
        let mut d = candidate.clone();
        let own = d.get("gender").cloned().unwrap_or(Value::Null);
        let gender = normalize_gender(Some(if py_truthy(&own) { &own } else { &tg }))?;
        d.insert("gender".into(), json!(gender));
        d.insert("similarity_score".into(), json!(round3(c.score)));
        d.insert("matched_detail_count".into(), json!(c.matched_details));
        d.insert("compared_detail_count".into(), json!(c.compared_details));
        d.insert("metadata_coverage".into(), json!(round3(c.coverage)));
        d.insert("matched_fields".into(), json!(c.matched));
        d.insert("compared_fields".into(), json!(c.compared));
        items.push(Value::Object(d));
    }
    Some(json!({
        "performer": read.target,
        "items": items,
        "gender": target_gender,
        "algorithm": "same-gender-country-age-ethnicity-hair-breast-cup-v2",
        "similarity_fields": ["gender", "country", "age", "ethnicity", "hair_color", "breast_type", "cup_size"],
    }))
}

/// `max(1, min(40, int(limit)))`, 24 when there is none or `int()` refuses it. `None` for what `int()` reads its own way.
pub(crate) fn limit_of(query: Option<&str>) -> Option<usize> {
    let q = query_params(query)?;
    let Some(raw) = q.get("limit") else { return Some(24) };
    let t = py_strip(raw);
    if !t.is_ascii() || t.contains('_') {
        return None;
    }
    let digits = t.strip_prefix(['+', '-']).unwrap_or(t);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Some(24);
    }
    let n = t.parse::<i64>().unwrap_or(if t.starts_with('-') { i64::MIN } else { i64::MAX });
    Some(n.clamp(1, 40) as usize)
}

/// The rows of a query, each column as Python's `json` writes it; `None` when one is not (the request goes to Python).
fn rows_exact(c: &ax_db::rusqlite::Connection, sql: &str, params: impl ax_db::rusqlite::Params) -> ax_db::rusqlite::Result<Option<Vec<Map<String, Value>>>> {
    let mut stmt = c.prepare(sql)?;
    let names: Vec<String> = stmt.column_names().map(str::to_string).collect();
    let rows = stmt.query_map(params, |row| {
        let mut m = Map::new();
        for (i, name) in names.iter().enumerate() {
            let Some(v) = python_json_value(row.get_ref(i)?) else { return Ok(None) };
            m.insert(name.clone(), v);
        }
        Ok(Some(m))
    })?;
    rows.collect()
}

enum Found {
    Read(Read),
    Missing(bool),
}

impl Native {
    pub(crate) async fn performer_similar(&self, id: i64, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        let limit = limit_of(query)?;
        let read = self
            .db
            .read(move |c| {
                let Some(target) = rows_exact(c, "SELECT * FROM performers WHERE id=?", [id])? else { return Ok(None) };
                let Some(target) = target.into_iter().next() else { return Ok(Some(Found::Missing(entity_hidden(c, "performers", id)))) };
                let mut meta: HashMap<i64, Vec<MetaRow>> = HashMap::new();
                let mut stmt = c.prepare("SELECT entity_id,provider,normalized FROM entity_metadata WHERE entity_type='performer'")?;
                let mut rows = stmt.query([])?;
                while let Some(r) = rows.next()? {
                    let ValueRef::Integer(entity) = r.get_ref(0)? else { return Ok(None) };
                    let provider = match r.get_ref(1)? {
                        ValueRef::Null => None,
                        ValueRef::Text(t) => Some(String::from_utf8(t.to_vec()).ok()),
                        _ => return Ok(None),
                    };
                    let Some(provider) = provider.map_or(Some(None), |p| p.map(Some)) else { return Ok(None) };
                    let normalized = match r.get_ref(2)? {
                        ValueRef::Null => Value::Null,
                        ValueRef::Text(t) => match std::str::from_utf8(t) {
                            Ok(s) => Value::String(s.to_string()),
                            Err(_) => return Ok(None),
                        },
                        ValueRef::Integer(i) => json!(i),
                        _ => return Ok(None), // bytes Python would decode as JSON, or a float
                    };
                    meta.entry(entity).or_default().push(MetaRow { provider, normalized });
                }
                let mut read = Read { target, candidates: Vec::new(), meta };
                let aliases = match target_gender(&read, id).as_deref() {
                    None => return Ok(None),
                    Some("female") => ["female", "f", "woman", "women"],
                    Some("trans") => ["trans", "transgender", "trans woman", "trans man"],
                    Some("male") => ["male", "m", "man", "men"],
                    Some(_) => return Ok(Some(Found::Read(read))), // gender_required: Python returns before its query
                };
                let sql = "SELECT p.*, COUNT(DISTINCT combined.video_id) video_count \
                    FROM performers p \
                    LEFT JOIN (SELECT performer_id, video_id FROM video_performers WHERE video_id IN (SELECT id FROM archive_x_library_media) \
                    UNION SELECT performer_id, video_id FROM local_video_performers WHERE video_id IN (SELECT id FROM archive_x_library_media)) combined \
                    ON combined.performer_id=p.id \
                    WHERE p.id<>? AND (lower(trim(COALESCE(p.gender,''))) IN (?,?,?,?) OR trim(COALESCE(p.gender,''))='') \
                    GROUP BY p.id HAVING video_count > 0 ORDER BY video_count DESC,p.name";
                let Some(rows) = rows_exact(c, sql, ax_db::rusqlite::params![id, aliases[0], aliases[1], aliases[2], aliases[3]])? else { return Ok(None) };
                read.candidates = rows;
                Ok(Some(Found::Read(read)))
            })
            .await;
        let found = match read {
            Ok(found) => found?,
            Err(e) => return self.reply(Err(e), request, "similar performers"),
        };
        let read = match found {
            Found::Missing(true) => return Some(json_error(StatusCode::NOT_FOUND, "Not found")),
            Found::Missing(false) => return Some(json_error(StatusCode::NOT_FOUND, "Performer not found")),
            Found::Read(r) => r,
        };
        let utc_today = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0).div_euclid(86_400);
        let mut answers = Vec::new();
        for today in [utc_today - 1, utc_today, utc_today + 1] {
            answers.push(answer(&read, id, limit, today)?);
        }
        if answers.iter().any(|a| a != &answers[0]) {
            return None; // the answer depends on the local date
        }
        Some(json_response(request, serde_json::to_vec(&answers[0]).unwrap_or_default()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(provider: &str, v: Value) -> MetaRow {
        MetaRow { provider: Some(provider.into()), normalized: Value::String(v.to_string()) }
    }

    #[test]
    fn scores_like_python() {
        // performer_similarity.py on the same rows gives score 0.5456597584573487, coverage 0.8333333333333334
        let r7 = [
            row(
                "stashdb",
                json!({"details": {"country": "Italy", "birth_date": "1993-07-01", "hair_color": "brown hair", "breast_type": "real", "cup_size": "32 c"}}),
            ),
            row("tpdb", json!({"details": {"ethnicity": "Caucasian", "cupsize": "D"}})),
        ];
        let r11 = [row("stashdb", json!({"details": {"country": "Spain", "age": "27", "ethnicity": "Latin", "hair_color": "Brunette", "breast_type": "Natural"}}))];
        let a = extract_details(&r7.iter().collect::<Vec<_>>()).unwrap();
        let b = extract_details(&r11.iter().collect::<Vec<_>>()).unwrap();
        assert_eq!(a.get("cup_size"), Some(&json!("32 c")), "StashDB's value wins over ThePornDB's");
        assert_eq!(a.get("ethnicity"), Some(&json!("Caucasian")), "ThePornDB fills StashDB's gap");
        let c = score(&json!("female"), &a, &json!("female"), &b, days_from_civil(2026, 12, 9)).unwrap().unwrap();
        assert_eq!(c.matched, ["Gender", "Hair color", "Breast type"]);
        assert_eq!(c.compared, ["Gender", "Country", "Age", "Ethnicity", "Hair color", "Breast type"]);
        assert_eq!((c.matched_details, c.compared_details), (2, 5));
        assert_eq!(c.coverage, 0.8333333333333334);
        assert!((c.score - 0.5456597584573487).abs() < 1e-3, "{}", c.score); // the age depends on the day
    }

    #[test]
    fn keys_and_values_like_python() {
        assert_eq!(field_key("hairColor"), "hair_color");
        assert_eq!(field_key(" Date of Birth "), "birth_date");
        assert_eq!(field_key("aBC"), "a_bc");
        assert_eq!(field_key("__cup__"), "cup_size");
        assert_eq!(normalize_gender(Some(&json!("Trans Woman"))), Some("trans".into()));
        assert_eq!(normalize_gender(Some(&json!(" F "))), Some("female".into()));
        assert_eq!(normalize_gender(Some(&json!(null))), Some("".into()));
        assert_eq!(normalize_gender(Some(&json!("Женщина"))), None, "casefold reaches past ASCII");
        let n = |f: &str, v: Value| normalize_attribute(f, Some(&v));
        assert_eq!(n("country", json!("U.S.A.")), Some("united states".into()));
        assert_eq!(n("hair_color", json!(["Blond", "Hair"])), Some("blonde".into()));
        assert_eq!(n("ethnicity", json!({"label": "Latin & Hispanic"})), Some("latin and hispanic".into()));
        assert_eq!(n("cup_size", json!("34DD")), Some("dd".into()));
        assert_eq!(n("cup_size", json!("34 DD cup")), Some("dd".into()));
        assert_eq!(n("cup_size", json!("Cup D")), Some("d".into()));
        assert_eq!(n("cup_size", json!("123DD")), Some("123dd".into()));
        assert_eq!(n("breast_type", json!(true)), Some("true".into()));
        assert_eq!(n("country", json!(1.5)), None, "a float goes to Python");
        let age = |v: Value| parse_age(Some(&v));
        assert_eq!(age(json!("29 years")), Some(Some(29.0)));
        assert_eq!(age(json!(31)), Some(Some(31.0)));
        assert_eq!(age(json!("about 2024")), Some(None), "the first match, 202, is out of range");
        assert_eq!(age(json!("aged 33.5yo")), Some(Some(33.5)));
        assert_eq!(age(json!([25])), Some(Some(25.0)));
        assert_eq!(age(json!(true)), Some(None));
        assert_eq!(age(json!("1_0")), None);
        let today = days_from_civil(2026, 12, 9);
        let born = |v: Value| age_from_details(json!({"birth_date": v}).as_object().unwrap(), today);
        assert_eq!(born(json!("1996-12-09")), Some(Some(29.999247075573077)), "(today - born).days / 365.2425, from Python");
        assert_eq!(born(json!("1990")), Some(Some(35.5)));
        assert_eq!(born(json!("1990-02-30")), Some(None), "no such day, not a year: then the age");
        assert_eq!(born(json!("19900101")), None, "Python 3.11 reads it");
        assert_eq!(born(json!("2020-W01-1")), None);
        assert_eq!(limit_of(None), Some(24));
        assert_eq!(limit_of(Some("limit=abc")), Some(24));
        assert_eq!(limit_of(Some("limit=0")), Some(1));
        assert_eq!(limit_of(Some("limit=%2099%20")), Some(40));
        assert_eq!(limit_of(Some("limit=1_0")), None);
        assert_eq!(round3(0.0625), 0.062);
    }
}
