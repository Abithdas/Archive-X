//! The progress of a Metadata & Assets job, `progress_snapshot` of `engines/metadata_channel_pipeline.py` (with `_work_snapshot`,
//! `_selected_stages`, `_stage_progress`, `_eta_label` and `_int`): the hierarchical view (channels, then the selected phases of each)
//! that the diagnostics summary and the job lists show, read from the job's saved checkpoint.
//!
//! A checkpoint in a shape no version wrote must not take the page down: when making the snapshot raises, Python notes the error and
//! answers the snapshot of an empty checkpoint, and so does this port ([`Snapshot::fell_back`]). A number Python reads that this port
//! does not (digits outside ASCII, or beyond 2^53, where Python's whole numbers and floats part ways), gives [`Unsure`].
//!
//! Recorded from Python by `tools/parity/gen_metadata_area_vectors.py` and replayed by `tests/metadata_area.rs`.

use crate::diagnostics::loads;
use crate::py::{py_round, py_str, truthy, Unsure};
use ax_core::scene_parser::py_strip;
use ax_core::text::casefold;
use serde_json::{json, Map, Value};

/// The pipeline's phases, in order.
pub const PHASES: [&str; 5] = ["inventory", "metadata", "performers", "channel_data", "snapshots"];
const DONE: [&str; 2] = ["COMPLETED", "COMPLETED_WITH_ERRORS"];
/// The largest whole number Python's floats hold exactly: beyond it the two kinds of number part ways.
const EXACT: f64 = 9_007_199_254_740_992.0;

/// What [`progress_snapshot`] made.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub value: Value,
    /// Making it raised, so this is the empty checkpoint's snapshot; Python notes the error as ignored
    /// (`metadata_channel_pipeline.progress_snapshot`).
    pub fell_back: bool,
}

/// Why making the snapshot stopped: it raised (`OverflowError`, which Python's snapshot does not catch), or the port is not sure.
enum Stop {
    Raised,
    Unsure,
}

impl From<Unsure> for Stop {
    fn from(_: Unsure) -> Self {
        Stop::Unsure
    }
}

/// The whitespace Python's `int()` and `float()` strip, for ASCII text.
fn ascii_strip(s: &str) -> &str {
    s.trim_matches(|c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\x1f'))
}

/// Digits with single `_` between them (PEP 515).
fn digit_part(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('_') && !s.ends_with('_') && !s.contains("__") && s.bytes().all(|b| b.is_ascii_digit() || b == b'_')
}

/// `int(text)` for ASCII text: `None` when Python raises `ValueError`.
fn int_text(t: &str) -> Option<i128> {
    let body = t.strip_prefix(['+', '-']).unwrap_or(t);
    if !digit_part(body) {
        return None;
    }
    let digits = t.replace('_', "");
    // more digits than an i128 holds is past 2^53 anyway
    Some(digits.parse::<i128>().unwrap_or(if digits.starts_with('-') { i128::MIN } else { i128::MAX }))
}

/// `float(text)` for ASCII text: `None` when Python raises `ValueError`.
fn float_text(t: &str) -> Option<f64> {
    let (negative, body) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let lower = body.to_ascii_lowercase();
    let value = match lower.as_str() {
        "inf" | "infinity" => f64::INFINITY,
        "nan" => f64::NAN,
        _ => {
            let (mantissa, exponent) = match lower.find('e') {
                Some(i) => (&lower[..i], Some(&lower[i + 1..])),
                None => (lower.as_str(), None),
            };
            let ok_mantissa = match mantissa.split_once('.') {
                Some((a, b)) => (a.is_empty() || digit_part(a)) && (b.is_empty() || digit_part(b)) && !(a.is_empty() && b.is_empty()),
                None => digit_part(mantissa),
            };
            let ok_exponent = exponent.is_none_or(|e| digit_part(e.strip_prefix(['+', '-']).unwrap_or(e)));
            if !ok_mantissa || !ok_exponent {
                return None;
            }
            lower.replace('_', "").parse::<f64>().ok()?
        }
    };
    Some(if negative { -value } else { value })
}

/// A whole number of at most 2^53, as `i64`; past it, [`Unsure`].
fn exact(n: i128) -> Result<i64, Unsure> {
    if n.abs() <= EXACT as i128 {
        Ok(n as i64)
    } else {
        Err(Unsure)
    }
}

/// `_int(value)`: `int(value)`, else `int(float(value))`, else 0.
pub fn lenient_int(v: &Value) -> Result<i64, Unsure> {
    let from_float = |f: f64| -> Result<i64, Unsure> {
        if f.is_finite() {
            exact(f.trunc() as i128)
        } else {
            Ok(0)
        }
    };
    match v {
        Value::Bool(b) => Ok(*b as i64),
        Value::Number(n) => match n.as_i64() {
            Some(i) => exact(i as i128),
            None if n.is_u64() => Err(Unsure),
            None => from_float(n.as_f64().unwrap_or(0.0)),
        },
        Value::String(s) => {
            if !s.is_ascii() {
                return Err(Unsure);
            }
            let t = ascii_strip(s);
            match int_text(t) {
                Some(n) => exact(n),
                None => float_text(t).map_or(Ok(0), from_float),
            }
        }
        _ => Ok(0),
    }
}

/// `float(value)` where `TypeError` and `ValueError` are caught (`None`); `OverflowError` is not.
fn caught_float(v: &Value) -> Result<Option<f64>, Stop> {
    match v {
        Value::Bool(b) => Ok(Some(*b as i64 as f64)),
        Value::Number(n) => match n.as_i64() {
            Some(i) if (i as f64).abs() <= EXACT => Ok(Some(i as f64)),
            Some(_) => Err(Stop::Unsure),
            None if n.is_u64() => Err(Stop::Unsure),
            None => Ok(n.as_f64()),
        },
        Value::String(s) => {
            if !s.is_ascii() {
                return Err(Stop::Unsure);
            }
            Ok(float_text(ascii_strip(s)))
        }
        _ => Ok(None),
    }
}

fn dict(v: Option<&Value>) -> Map<String, Value> {
    match v {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    }
}

/// `str(value or default)`.
fn text_or(v: Option<&Value>, default: &str) -> String {
    match v {
        Some(x) if truthy(x) => py_str(x),
        _ => default.to_string(),
    }
}

/// `str(value or default).upper()`; text outside ASCII is left to Python, whose case rules this port does not copy.
fn upper_or(v: Option<&Value>, default: &str) -> Result<String, Unsure> {
    let t = text_or(v, default);
    if t.is_ascii() {
        Ok(t.to_ascii_uppercase())
    } else {
        Err(Unsure)
    }
}

/// `max(a, b)`: `b` only when it is greater.
fn max_f(a: f64, b: f64) -> f64 {
    if b > a {
        b
    } else {
        a
    }
}

/// `_selected_stages`: the stages the job selected, by their canonical names (all of them when it names none).
pub fn selected_stages(payload: &Map<String, Value>) -> Vec<&'static str> {
    let Some(Value::Array(raw)) = payload.get("stages") else {
        return PHASES.to_vec();
    };
    let mut out = Vec::new();
    for value in raw {
        let key = casefold(py_strip(&text_or(Some(value), "")));
        let canonical = match key.as_str() {
            "inventory" => "inventory",
            "metadata" | "metadata_match" => "metadata",
            "performers" | "performer_data" => "performers",
            "channel_data" | "related_entities" => "channel_data",
            "snapshots" | "playback_snapshots" => "snapshots",
            _ => continue,
        };
        if !out.contains(&canonical) {
            out.push(canonical);
        }
    }
    out
}

/// `_stage_progress`: progress by whole (channel, stage) pairs, never below the highest value the checkpoint reached.
fn stage_progress(payload: &Map<String, Value>, channels: &[Value], selected: &[&str]) -> Result<Map<String, Value>, Stop> {
    let mut total: i64 = 0;
    let mut done: i64 = 0;
    let mut partial = 0.0_f64;
    for entry in channels {
        let Value::Object(entry) = entry else { continue };
        for phase in selected {
            total += 1;
            let state = upper_or(dict(entry.get("phases")).get(*phase), "PENDING")?;
            if DONE.contains(&state.as_str()) || state == "FAILED" {
                done += 1;
            } else if state == "PROCESSING" {
                let pp = dict(dict(entry.get("phase_progress")).get(*phase));
                let items = lenient_int(pp.get("total").unwrap_or(&Value::Null))?.max(0);
                if items != 0 {
                    let completed = lenient_int(pp.get("completed").unwrap_or(&Value::Null))?;
                    partial += (completed as f64 / items as f64).clamp(0.0, 1.0);
                }
            }
        }
    }
    let caption = dict(payload.get("caption_reconciliation"));
    let caption_total = lenient_int(caption.get("total").unwrap_or(&Value::Null))?.max(0);
    if caption_total != 0 {
        total += 1;
        let completed = lenient_int(caption.get("completed").unwrap_or(&Value::Null))?;
        if completed >= caption_total {
            done += 1;
        } else {
            partial += (completed as f64 / caption_total as f64).clamp(0.0, 1.0);
        }
    }
    let mut percent = if total != 0 { py_round(100.0 * (done as f64 + partial) / total as f64, 1) } else { 0.0 };
    if let Some(Value::Number(peak)) = payload.get("_stage_progress_peak") {
        let peak = match peak.as_i64() {
            Some(i) if (i as f64).abs() <= EXACT => i as f64,
            Some(_) => return Err(Stop::Unsure),
            None if peak.is_u64() => return Err(Stop::Unsure),
            None => peak.as_f64().unwrap_or(0.0),
        };
        percent = max_f(percent, peak);
    }
    let mut out = Map::new();
    out.insert("stages_total".into(), json!(total));
    out.insert("stages_done".into(), json!(done));
    out.insert("stage_progress".into(), json!(percent));
    Ok(out)
}

/// `_eta_label(seconds)`: `Estimating`, `42s`, `3m 05s` or `2h 07m`. An endless time raises `OverflowError` in Python.
fn eta_label(seconds: Option<f64>) -> Result<String, Stop> {
    let Some(seconds) = seconds else {
        return Ok("Estimating".into());
    };
    if seconds.is_nan() {
        return Err(Stop::Unsure);
    }
    if seconds.is_infinite() {
        return Err(Stop::Raised);
    }
    if seconds.abs() > EXACT {
        return Err(Stop::Unsure);
    }
    let value = (seconds.ceil() as i64).max(0);
    Ok(if value < 60 {
        format!("{value}s")
    } else if value < 3600 {
        format!("{}m {:02}s", value / 60, value % 60)
    } else {
        format!("{}h {:02}m", value / 3600, (value % 3600) / 60)
    })
}

fn rounded(x: f64) -> Value {
    json!(py_round(x, 1))
}

/// `_work_snapshot(payload)` at the time `now` (`time.time()`).
fn work_snapshot(payload: &Map<String, Value>, now: f64) -> Result<Value, Stop> {
    let channels: Vec<Value> = match payload.get("channel_queue") {
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    };
    let selected = selected_stages(payload);
    let (mut total_work, mut completed_work) = (0.0_f64, 0.0_f64);
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    let mut phase_etas: Vec<f64> = Vec::new();
    for entry in &channels {
        let Value::Object(entry) = entry else { continue };
        let mut phase_rows: Vec<Value> = Vec::new();
        let (mut channel_total, mut channel_done) = (0.0_f64, 0.0_f64);
        let progress_map = dict(entry.get("phase_progress"));
        let states = dict(entry.get("phases"));
        for phase in PHASES {
            if !selected.contains(&phase) {
                continue;
            }
            let pp = dict(progress_map.get(phase));
            let null = Value::Null;
            let completed = lenient_int(pp.get("completed").unwrap_or(&null))?;
            let mut total = lenient_int(pp.get("total").unwrap_or(&null))?.max(0);
            // with no total Python caps by the completed count, which the no-total rule below replaces anyway
            let mut done = total.min(completed).max(0);
            let state = upper_or(states.get(phase), "PENDING")?;
            let finished = DONE.contains(&state.as_str());
            if finished && total != 0 {
                done = total;
            }
            if total == 0 {
                total = 1;
                done = i64::from(finished);
            }
            let eta_seconds = pp.get("eta_seconds").cloned().unwrap_or(Value::Null);
            if state == "PROCESSING" && !eta_seconds.is_null() {
                if let Some(f) = caught_float(&eta_seconds)? {
                    phase_etas.push(max_f(0.0, f));
                }
            }
            channel_total += total as f64;
            channel_done += done as f64;
            total_work += total as f64;
            completed_work += done as f64;
            phase_rows.push(json!({
                "phase": phase, "state": state, "completed": done, "total": total, "remaining": (total - done).max(0),
                "progress": py_round(done as f64 * 100.0 / total as f64, 1),
                "current_item": text_or(pp.get("current_item"), ""),
                "eta_seconds": eta_seconds, "eta_text": text_or(pp.get("eta_text"), "Estimating"),
            }));
        }
        let counts = dict(entry.get("counts"));
        let readiness = dict(entry.get("readiness"));
        let int_of = |m: &Map<String, Value>, k: &str| lenient_int(m.get(k).unwrap_or(&Value::Null));
        let videos = match entry.get("videos") {
            Some(Value::Array(a)) => a.len() as i64,
            _ => 0,
        };
        let total_videos = match int_of(&counts, "videos")? {
            0 => videos,
            n => n,
        };
        let published = match int_of(&readiness, "published_ready")? {
            0 => int_of(&counts, "published_ready")?,
            n => n,
        };
        let review = match int_of(&readiness, "needs_review")? {
            0 => int_of(&counts, "needs_review")?,
            n => n,
        };
        let current_file = phase_rows.iter().rev().map(|r| r["current_item"].as_str().unwrap_or_default()).find(|s| !s.is_empty()).unwrap_or_default().to_string();
        let mut row = Map::new();
        row.insert("channel_id".into(), json!(text_or(entry.get("channel_id"), "")));
        row.insert("state".into(), json!(upper_or(entry.get("state"), "PENDING")?));
        row.insert("total_videos".into(), json!(total_videos));
        row.insert("failed".into(), json!(int_of(&counts, "failed")?));
        row.insert("published_ready".into(), json!(published));
        row.insert("needs_review".into(), json!(review));
        row.insert("needs_snapshots".into(), json!(int_of(&readiness, "snapshot_pending")?));
        row.insert("progress".into(), if channel_total != 0.0 { rounded(channel_done * 100.0 / channel_total) } else { json!(0.0) });
        row.insert("completed_work".into(), json!(channel_done as i64));
        row.insert("total_work".into(), json!(channel_total as i64));
        row.insert("remaining_work".into(), json!(((channel_total - channel_done) as i64).max(0)));
        row.insert("phases".into(), Value::Array(phase_rows));
        row.insert("current_file".into(), json!(current_file));
        row.insert("error".into(), json!(text_or(entry.get("error"), "")));
        rows.push(row);
    }
    let caption_state = dict(payload.get("caption_reconciliation"));
    let null = Value::Null;
    let caption_total = lenient_int(caption_state.get("total").unwrap_or(&null))?.max(0);
    let caption_completed = lenient_int(caption_state.get("completed").unwrap_or(&null))?.max(0).min(caption_total);
    if caption_total != 0 {
        total_work += caption_total as f64;
        completed_work += caption_completed as f64;
    }
    let current_index = lenient_int(payload.get("current_channel_index").unwrap_or(&null))?;
    let current = usize::try_from(current_index).ok().and_then(|i| rows.get(i));
    let mut current_phase = text_or(payload.get("current_phase"), "");
    if let Some(current) = current {
        if current_phase.is_empty() {
            current_phase = current["phases"].as_array().into_iter().flatten().find(|p| p["state"] == "PROCESSING").map(|p| py_str(&p["phase"])).unwrap_or_default();
        }
    }
    let clock = match payload.get("progress_started_at") {
        Some(v) => caught_float(v)?.unwrap_or(0.0),
        None => 0.0,
    };
    // a checkpoint with no clock starts it now (Python reads the clock twice, a moment apart; the snapshot shows it to a tenth)
    let clock = if clock <= 0.0 { now } else { clock };
    let elapsed = max_f(0.0, now - clock);
    let remaining_work = ((total_work - completed_work) as i64).max(0);
    let rate = if elapsed > 1.0 { completed_work / elapsed } else { 0.0 };
    let mut global_eta = if remaining_work != 0 && rate > 0.0 {
        Some(remaining_work as f64 / rate)
    } else if remaining_work == 0 {
        Some(0.0)
    } else {
        None
    };
    if let Some(active) = phase_etas.iter().copied().reduce(max_f) {
        global_eta = Some(max_f(global_eta.unwrap_or(0.0), active));
    }
    let label = eta_label(global_eta)?;
    let stages = stage_progress(payload, &channels, &selected)?;
    let current_file =
        if current_phase == "caption_reconciliation" { text_or(payload.get("current_file"), "") } else { current.map(|c| py_str(&c["current_file"])).unwrap_or_default() };
    let sum = |key: &str| rows.iter().map(|r| r[key].as_i64().unwrap_or(0)).sum::<i64>();
    let mut out = Map::new();
    out.insert("channel_count".into(), json!(rows.len()));
    out.insert("completed_channels".into(), json!(rows.iter().filter(|r| r["state"] == "COMPLETED" || r["state"] == "INCOMPLETE").count()));
    out.insert("incomplete_channels".into(), json!(rows.iter().filter(|r| r["state"] == "INCOMPLETE").count()));
    out.insert("current_channel_index".into(), json!(current_index));
    out.insert("current_channel_id".into(), current.map_or(json!(""), |c| c["channel_id"].clone()));
    out.insert("current_phase".into(), json!(current_phase));
    out.insert("current_file".into(), json!(current_file));
    out.insert("caption_reconciliation".into(), Value::Object(caption_state));
    out.extend(stages);
    out.insert("overall_progress".into(), if total_work != 0.0 { rounded(completed_work * 100.0 / total_work) } else { json!(0.0) });
    out.insert("completed_work".into(), json!(completed_work as i64));
    out.insert("total_work".into(), json!(total_work as i64));
    out.insert("remaining_work".into(), json!(remaining_work));
    out.insert("elapsed_seconds".into(), rounded(elapsed));
    out.insert("estimated_seconds_remaining".into(), global_eta.map_or(Value::Null, rounded));
    out.insert("estimated_time_left".into(), json!(label));
    out.insert("published_ready".into(), json!(sum("published_ready")));
    out.insert("needs_review".into(), json!(sum("needs_review")));
    out.insert("needs_snapshots".into(), json!(sum("needs_snapshots")));
    out.insert("channels".into(), Value::Array(rows.into_iter().map(Value::Object).collect()));
    Ok(Value::Object(out))
}

/// `progress_snapshot(detail)` at the time `now`: `detail` is the job's saved checkpoint, as JSON text (text that is not JSON, or JSON
/// that is not an object, is an empty one), as an object, or anything else (empty).
pub fn progress_snapshot(detail: &Value, now: f64) -> Result<Snapshot, Unsure> {
    let payload = match detail {
        Value::String(s) => match loads(s)? {
            Some(Value::Object(m)) => m,
            _ => Map::new(),
        },
        Value::Object(m) => m.clone(),
        _ => Map::new(),
    };
    match work_snapshot(&payload, now) {
        Ok(value) => Ok(Snapshot { value, fell_back: false }),
        Err(Stop::Unsure) => Err(Unsure),
        Err(Stop::Raised) => match work_snapshot(&Map::new(), now) {
            Ok(value) => Ok(Snapshot { value, fell_back: true }),
            Err(_) => Err(Unsure),
        },
    }
}
