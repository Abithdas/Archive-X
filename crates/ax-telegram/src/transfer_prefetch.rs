//! The transfer job's work before any upload (`media_manager/mm_vertical_mover.py`: `PrefetchSaver`, `_prefilter_known_ids`,
//! `transfer_prefetch_metadata`).
//!
//! What the catalogue already knows keeps a video that the filters would drop out of the Telegram read. Then each candidate's metadata
//! (name, size, sides, caption, whether a playback snapshot is cached) is prepared once and kept in the job state, so a restart does not
//! do it again; the state is saved every 200 videos or 5 seconds rather than after each.

use ax_config::pyfmt::{py_float_str, py_type_name};
use ax_core::duration_filter;
use ax_core::resolution_filter::resolution_tier_for_dimensions;
use ax_db::rusqlite::types::ValueRef;
use ax_db::rusqlite::Connection;
use serde_json::{json, Map, Value};

use crate::media_manager::human_size;
use crate::router_native::int_value;
use crate::smart_router::{effective_orientation, RouterMsg};
use crate::thumbnail_capture::PyError;

/// `PrefetchSaver`: saves every `every_items` prepared videos or `every_seconds`, whichever comes first, and on `flush`.
pub struct PrefetchSaver<'a> {
    save: Box<dyn FnMut() -> Result<(), PyError> + 'a>,
    clock: Box<dyn Fn() -> f64 + 'a>,
    every_items: u64,
    every_seconds: f64,
    pending: u64,
    last: f64,
    /// How many saves were made.
    pub saves: u64,
}

impl<'a> PrefetchSaver<'a> {
    pub fn new(save: impl FnMut() -> Result<(), PyError> + 'a, clock: impl Fn() -> f64 + 'a, every_items: u64, every_seconds: f64) -> Self {
        let last = clock();
        PrefetchSaver { save: Box::new(save), clock: Box::new(clock), every_items, every_seconds, pending: 0, last, saves: 0 }
    }

    /// `item_done()`
    pub fn item_done(&mut self) -> Result<(), PyError> {
        self.pending += 1;
        if self.pending >= self.every_items || (self.clock)() - self.last >= self.every_seconds {
            self.flush()?;
        }
        Ok(())
    }

    /// `flush()`
    pub fn flush(&mut self) -> Result<(), PyError> {
        if self.pending != 0 {
            (self.save)()?;
            self.saves += 1;
        }
        self.pending = 0;
        self.last = (self.clock)();
        Ok(())
    }
}

/// A database value as Python's `sqlite3` gives it.
fn cell(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) if f.is_finite() => json!(f),
        // JSON has no infinity: kept as the text Python's `float` reads back to it
        ValueRef::Real(f) => json!(if f.is_nan() {
            "nan"
        } else if f > 0.0 {
            "inf"
        } else {
            "-inf"
        }),
        ValueRef::Text(t) | ValueRef::Blob(t) => json!(String::from_utf8_lossy(t)),
    }
}

/// `float(value or 0)`, `None` where Python's `float` fails.
fn float_or0(v: &Value) -> Option<f64> {
    match v {
        Value::Null => Some(0.0),
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::String(s) if s.is_empty() => Some(0.0),
        Value::String(s) => py_float_str(s).ok(),
        _ => None,
    }
}

/// `int(value or 0)`, failing as Python's does.
fn int_or0(v: &Value) -> Result<i64, PyError> {
    match v {
        Value::Null => Ok(0),
        Value::String(s) if s.is_empty() => Ok(0),
        other => int_value(other),
    }
}

/// `int(value or 0)` inside `resolution_tier_for_dimensions`' own `try`: `None` where it fails.
fn tier_side(v: &Value) -> Option<i64> {
    int_or0(v).ok()
}

/// `_prefilter_known_ids(conn, source_key, ids, max_minutes, resolution_filter, orientation)`: the ids still to read from Telegram, and
/// how many the catalogue's stored length, sides or resolution already rule out. A missing value keeps the video.
pub fn prefilter_known_ids(
    conn: &Connection,
    source_key: &str,
    ids: &[i64],
    max_minutes: Option<f64>,
    resolution_filter: Option<&str>,
    orientation: Option<&str>,
) -> Result<(Vec<i64>, usize), PyError> {
    let orientation = orientation.filter(|o| !o.is_empty()).unwrap_or("BOTH").to_uppercase();
    let by_sides = orientation == "VERTICAL" || orientation == "HORIZONTAL";
    let resolution = resolution_filter.filter(|r| !r.is_empty() && *r != "ANY");
    if ids.is_empty() || (max_minutes.is_none() && resolution.is_none() && !by_sides) {
        return Ok((ids.to_vec(), 0));
    }
    let db = |e: ax_db::rusqlite::Error| -> PyError { ("OperationalError".into(), e.to_string()) };
    let mut drop = std::collections::BTreeSet::new();
    for chunk in ids.chunks(500) {
        let marks = vec!["?"; chunk.len()].join(",");
        let sql = format!("SELECT CAST(source_message_id AS INTEGER) AS mid, duration, width, height FROM media WHERE source_channel=? AND source_message_id IN ({marks})");
        let mut stmt = conn.prepare(&sql).map_err(db)?;
        let mut params: Vec<ax_db::rusqlite::types::Value> = vec![source_key.to_string().into()];
        params.extend(chunk.iter().map(|i| ax_db::rusqlite::types::Value::Integer(*i)));
        let mut rows = stmt.query(ax_db::rusqlite::params_from_iter(params)).map_err(db)?;
        while let Some(row) = rows.next().map_err(db)? {
            let get = |i: usize| row.get_ref(i).map(cell).map_err(db);
            let (mid, duration, width_v, height_v) = (get(0)?, get(1)?, get(2)?, get(3)?);
            let (width, height) = (int_or0(&width_v)?, int_or0(&height_v)?);
            let mid = || int_value(&mid);
            let other_way = by_sides && width > 0 && height > 0 && (if height > width { "VERTICAL" } else { "HORIZONTAL" }) != orientation;
            let too_long = || max_minutes.is_some() && duration_filter::known(float_or0(&duration)) && !duration_filter::within_limit(float_or0(&duration), max_minutes);
            let other_tier = || {
                resolution.is_some_and(|wanted| {
                    let tier = match (tier_side(&width_v), tier_side(&height_v)) {
                        (Some(w), Some(h)) => resolution_tier_for_dimensions(w, h),
                        _ => None,
                    };
                    tier.is_some_and(|t| t != wanted)
                })
            };
            if other_way || too_long() || other_tier() {
                drop.insert(mid()?);
            }
        }
    }
    Ok((ids.iter().copied().filter(|i| !drop.contains(i)).collect(), drop.len()))
}

/// What the prefetch asks of the app.
pub trait PrefetchHost {
    /// `print(line, end=end)`
    fn print(&self, line: &str, end: &str);
    /// `time.monotonic()`
    fn monotonic(&self) -> f64;
    /// The saver's clock: the same monotonic clock (Python binds it when `PrefetchSaver` is defined).
    fn saver_clock(&self) -> f64 {
        self.monotonic()
    }
    /// `transfer_control_checkpoint()`: waits while the operator has the transfer paused.
    fn checkpoint(&self);
    /// `_prepare_transfer_catalogue_caption(db, source, message)`
    fn catalogue_caption(&self, video: &RouterMsg) -> Result<Value, PyError>;
    /// `playback_snapshot_cached_sync(db, source_id, message_id)`, when there is a database (`None` without one).
    fn snapshot_cached(&self, source_id: i64, message_id: i64) -> Option<Result<Value, PyError>>;
    /// `transfer_job_state_save(state)`
    fn save_state(&self, state: &Value) -> Result<(), PyError>;
}

/// `f"{n:,}"`
fn thousands(n: i64) -> String {
    crate::mover_scan::thousands(n)
}

fn no_attr(v: &Value, attr: &str) -> PyError {
    ("AttributeError".into(), format!("'{}' object has no attribute '{attr}'", py_type_name(v)))
}

/// `len(value)` of a saved value, failing as Python's does.
fn py_len(v: &Value) -> Result<usize, PyError> {
    match v {
        Value::Array(a) => Ok(a.len()),
        Value::Object(o) => Ok(o.len()),
        Value::String(s) => Ok(s.chars().count()),
        other => Err(("TypeError".into(), format!("object of type '{}' has no len()", py_type_name(other)))),
    }
}

/// How many prepared entries are ready, failing as Python's `.get` does on one that is not an object.
fn ready_count(prefetch: &Value) -> Result<i64, PyError> {
    let Value::Object(m) = prefetch else { return Err(no_attr(prefetch, "values")) };
    let mut n = 0;
    for x in m.values() {
        let Value::Object(x) = x else { return Err(no_attr(x, "get")) };
        if x.get("status").and_then(Value::as_str) == Some("READY") {
            n += 1;
        }
    }
    Ok(n)
}

/// `round(x, 3)`
fn round3(x: f64) -> f64 {
    format!("{x:.3}").parse().unwrap_or(x)
}

/// `transfer_prefetch_metadata(client, source, candidates, state, db)`: prepares each candidate's metadata into the state's
/// `metadata_prefetch`, keyed by source and message, reusing an entry that is ready with a caption. A failure to prepare one is kept on
/// it (`PARTIAL`); a failure of the run itself comes after every candidate was tried, as Python's `gather` gives it.
pub fn transfer_prefetch_metadata<H: PrefetchHost>(host: &H, source_id: i64, candidates: &[RouterMsg], state: &mut Value) -> Result<(), PyError> {
    if candidates.is_empty() {
        return Ok(());
    }
    host.checkpoint();
    host.print(&format!("\n{}", "=".repeat(90)), "\n");
    host.print(" PREFETCH — TELEGRAM METADATA", "\n");
    host.print(&"=".repeat(90), "\n");
    host.print("Upload/copy starts only after this transfer metadata pass completes.", "\n");
    host.print("Captured/reused: filename, Telegram byte size, dimensions, persisted OSHASH/provider metadata/caption.", "\n");
    host.print("Policy: Transfer Manager consumes persisted Archive X metadata; it does not rerun Metadata & Assets/provider matching.", "\n");
    let Value::Object(root) = state else { return Err(no_attr(state, "setdefault")) };
    root.entry("metadata_prefetch").or_insert_with(|| json!({}));
    let started = host.monotonic();
    let state_cell = std::cell::RefCell::new(std::mem::take(state));
    let mut first_error: Option<PyError> = None;
    {
        let mut saver = PrefetchSaver::new(|| host.save_state(&state_cell.borrow()), || host.saver_clock(), 200, 5.0);
        for (index, message) in candidates.iter().enumerate() {
            let index = index + 1;
            let outcome = (|| -> Result<(), PyError> {
                let key = format!("{source_id}:{}", message.msg.id);
                let mut existing: Map<String, Value> = {
                    let st = state_cell.borrow();
                    let prefetch = &st["metadata_prefetch"];
                    let Value::Object(prefetch) = prefetch else { return Err(no_attr(prefetch, "get")) };
                    match prefetch.get(&key) {
                        Some(Value::Object(e)) => e.clone(),
                        Some(v) if ax_config::pyfmt::py_truthy(v) => return Err(("ValueError".into(), "dictionary update sequence element #0 has length 1; 2 is required".into())),
                        _ => Map::new(),
                    }
                };
                if existing.get("caption").is_some_and(ax_config::pyfmt::py_truthy) && existing.get("status").and_then(Value::as_str) == Some("READY") {
                    return Ok(());
                }
                host.checkpoint();
                existing.insert("source_message_id".into(), json!(message.msg.id));
                existing.insert("filename".into(), json!(message.msg.safe_video_name()));
                existing.insert("size".into(), json!(message.size));
                existing.insert("size_human".into(), json!(human_size(message.size as f64)));
                let (actual, width, height, rotation) = effective_orientation(message);
                existing.insert("width".into(), json!(width.unwrap_or(0)));
                existing.insert("height".into(), json!(height.unwrap_or(0)));
                existing.insert("orientation".into(), json!(actual));
                existing.insert("rotation".into(), json!(rotation));
                let prepared = (|| -> Result<(Value, bool), PyError> {
                    let caption = host.catalogue_caption(message)?;
                    let snapshot = match host.snapshot_cached(source_id, message.msg.id) {
                        Some(r) => ax_config::pyfmt::py_truthy(&r?),
                        None => false,
                    };
                    Ok((caption, snapshot))
                })();
                match prepared {
                    Ok((caption, snapshot)) => {
                        existing.insert("caption".into(), caption);
                        existing.insert("playback_snapshot_ready".into(), json!(snapshot));
                        existing.insert("thumbnail_id".into(), Value::Null);
                        existing.insert("thumbnail_type".into(), if snapshot { json!("playback-snapshot") } else { Value::Null });
                        existing.insert("status".into(), json!("READY"));
                    }
                    Err((class, text)) => {
                        existing.insert("status".into(), json!("PARTIAL"));
                        existing.insert("error".into(), json!(format!("{class}: {text}")));
                    }
                }
                if let Some(Value::Object(prefetch)) = state_cell.borrow_mut().get_mut("metadata_prefetch") {
                    prefetch.insert(key, Value::Object(existing));
                }
                saver.item_done()?;
                if index % 10 == 0 || index == candidates.len() {
                    let st = state_cell.borrow();
                    let ready = ready_count(&st["metadata_prefetch"])?;
                    let mut total_known = 0usize;
                    if let Some(manifest) = st.get("scan_manifest").filter(|m| ax_config::pyfmt::py_truthy(m)) {
                        let Value::Object(m) = manifest else { return Err(no_attr(manifest, "values")) };
                        for v in m.values() {
                            total_known += py_len(v)?;
                        }
                    }
                    let total_known = if total_known == 0 { candidates.len() } else { total_known };
                    host.print(&format!("\r[PREFETCH] {}/{} | metadata ready: {}", thousands(ready), thousands(total_known as i64), thousands(ready)), "");
                }
                Ok(())
            })();
            if let Err(e) = outcome {
                first_error.get_or_insert(e);
            }
        }
        let flushed = saver.flush();
        if let Err(e) = flushed {
            first_error.get_or_insert(e);
        }
    }
    *state = state_cell.into_inner();
    if let Some(e) = first_error {
        return Err(e);
    }
    let ready = ready_count(&state["metadata_prefetch"])?;
    let elapsed = (host.monotonic() - started).max(0.001);
    if let Value::Object(root) = state {
        root.insert(
            "metadata_prefetch_summary".into(),
            json!({"items": candidates.len(), "ready": ready, "elapsed_seconds": round3(elapsed), "captured_before_upload": true}),
        );
    }
    host.save_state(state)?;
    host.print(
        &format!("\n[PREFETCH COMPLETE] {} item(s) | metadata ready: {} | elapsed: {elapsed:.1}s", thousands(candidates.len() as i64), thousands(ready)),
        "\n",
    );
    Ok(())
}
