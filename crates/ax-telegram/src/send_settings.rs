//! The settings of Send to Telegram and what a caption is made from (`engines/telegram_sender.py`: `settings`, `save_settings`,
//! `already_sent`, `_video_fields`; `core/telegram_delivery_profile.py`: `profile`, `save_profile`).
//!
//! The caption template is the one shared Telegram Delivery Profile (`send_caption_template`; an older Content Automation template is
//! taken over once). The cover, snapshot, verification and clean-up policies are fixed by Archive X and only shown. A video's caption
//! fields respect the manual mapping locks: a locked performer or site is the only one used.

use ax_db::rusqlite::{params, Connection, OptionalExtension};
use ax_db::settings::{self, SettingsError, Stores};
use serde_json::{json, Map, Value};

use crate::caption::{sanitize_send_template, CaptionFields, DEFAULT_TEMPLATE, PLACEHOLDERS};

pub const DELIVERY_PROFILE_VERSION: i64 = 1;
pub const PROFILE_TEMPLATE_KEY: &str = "send_caption_template";
pub const LEGACY_AUTOMATION_TEMPLATE_KEY: &str = "content_automation_caption_template";

type R<T> = Result<T, SettingsError>;

fn text_setting(conn: &Connection, stores: &Stores, key: &str) -> R<String> {
    let v = settings::get(conn, stores, key, Value::Null)?;
    Ok(if ax_config::pyfmt::py_truthy(&v) { settings::py_str(&v) } else { String::new() })
}

fn clean(s: &str) -> String {
    ax_config::pyfmt::py_strip(s).to_string()
}

/// `_migrate_legacy_template(db, default)`: the shared template, the old automation one taken over when there is none.
fn migrate_legacy_template(conn: &Connection, stores: &Stores, default_template: &str) -> R<String> {
    let current = clean(&text_setting(conn, stores, PROFILE_TEMPLATE_KEY)?);
    if !current.is_empty() {
        return Ok(current);
    }
    let legacy = clean(&text_setting(conn, stores, LEGACY_AUTOMATION_TEMPLATE_KEY)?);
    if !legacy.is_empty() {
        settings::set(conn, stores, PROFILE_TEMPLATE_KEY, &Value::String(legacy.clone()))?;
        return Ok(legacy);
    }
    Ok(default_template.to_string())
}

/// `telegram_delivery_profile.profile(db, ...)` with the sender's template rules.
pub fn delivery_profile(conn: &Connection, stores: &Stores) -> R<Map<String, Value>> {
    let template = sanitize_send_template(&migrate_legacy_template(conn, stores, DEFAULT_TEMPLATE)?);
    let v = json!({
        "version": DELIVERY_PROFILE_VERSION,
        "template": template,
        "cover_mode": "both",
        "snapshot_policy": "canonical-36-frame",
        "verification_policy": "video-and-representative-snapshot",
        "cleanup_policy": "only-after-verification",
        "placeholders": PLACEHOLDERS,
        "source": "operations.send_to_telegram",
    });
    Ok(v.as_object().cloned().unwrap_or_default())
}

/// `telegram_sender.settings(db)`.
pub fn send_settings(conn: &Connection, stores: &Stores) -> R<Map<String, Value>> {
    let mut out = Map::new();
    // the stored value as it is (`db.setting(...) or ""`): a target saved as a number stays one
    let target = settings::get(conn, stores, "send_target_channel", Value::Null)?;
    out.insert("target".into(), if ax_config::pyfmt::py_truthy(&target) { target } else { Value::String(String::new()) });
    let fixed = settings::get(conn, stores, "send_target_fixed", Value::Null)?;
    let fixed = if ax_config::pyfmt::py_truthy(&fixed) { settings::py_str(&fixed) } else { "0".into() };
    out.insert("fixed".into(), Value::Bool(fixed == "1"));
    out.extend(delivery_profile(conn, stores)?);
    out.insert("default_template".into(), Value::String(DEFAULT_TEMPLATE.into()));
    Ok(out)
}

/// `telegram_sender.save_settings(db, data)`: the given target, fixed flag and template saved (the template also under the old
/// automation key, for older readers), the cover mode always `both`; the settings as they now are.
pub fn save_send_settings(conn: &Connection, stores: &Stores, data: &Map<String, Value>) -> R<Map<String, Value>> {
    let truthy = ax_config::pyfmt::py_truthy;
    if let Some(target) = data.get("target") {
        let value = if truthy(target) { settings::py_str(target) } else { String::new() };
        settings::set(conn, stores, "send_target_channel", &Value::String(value))?;
    }
    if let Some(fixed) = data.get("fixed") {
        settings::set(conn, stores, "send_target_fixed", &Value::String(if truthy(fixed) { "1" } else { "0" }.into()))?;
    }
    if let Some(template) = data.get("template") {
        let given = if truthy(template) { clean(&settings::py_str(template)) } else { String::new() };
        let value = Value::String(sanitize_send_template(if given.is_empty() { DEFAULT_TEMPLATE } else { &given }));
        settings::set(conn, stores, PROFILE_TEMPLATE_KEY, &value)?;
        settings::set(conn, stores, LEGACY_AUTOMATION_TEMPLATE_KEY, &value)?;
    }
    settings::set(conn, stores, "send_cover_mode", &Value::String("both".into()))?;
    send_settings(conn, stores)
}

/// `_ensure_tables(db)`: the log of videos sent.
pub fn ensure_sent_log(conn: &Connection) -> ax_db::rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS sent_log (source_channel TEXT NOT NULL, message_id INTEGER NOT NULL, target_channel TEXT NOT NULL, \
         sent_message_id INTEGER, thumb_message_id INTEGER, sent_at TEXT NOT NULL);\
         CREATE INDEX IF NOT EXISTS idx_sent_log_src ON sent_log(source_channel, message_id);",
    )
}

/// `already_sent(db, channel_id, message_id, target)`.
pub fn already_sent(conn: &Connection, channel_id: &str, message_id: i64, target: &str) -> ax_db::rusqlite::Result<bool> {
    ensure_sent_log(conn)?;
    Ok(conn
        .query_row(
            "SELECT 1 FROM sent_log WHERE source_channel=? AND message_id=? AND target_channel=? LIMIT 1",
            params![channel_id, message_id, target],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// What the Telegram message says, for a video the Library does not know well (`message.file.name`, `.duration`, `message.date`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MessageFacts {
    pub file_name: Option<String>,
    pub duration: f64,
    /// `YYYY-MM-DD…`
    pub date: Option<String>,
}

/// `_video_fields(db, ...)`'s answer: the caption's fields, the Library row and the mapping locks.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoFields {
    pub fields: CaptionFields,
    pub row: Map<String, Value>,
    pub mapping_locks: Vec<String>,
}

fn sql_value(v: ax_db::rusqlite::types::ValueRef<'_>) -> Value {
    use ax_db::rusqlite::types::ValueRef::*;
    match v {
        Null => Value::Null,
        Integer(i) => json!(i),
        Real(f) => json!(f),
        Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        Blob(b) => Value::String(String::from_utf8_lossy(b).into_owned()),
    }
}

fn text_of(v: Option<&Value>) -> String {
    match v {
        Some(v) if ax_config::pyfmt::py_truthy(v) => settings::py_str(v),
        _ => String::new(),
    }
}

fn number_of(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// The names of a `GROUP_CONCAT`, kept as Python's `split` keeps them (not stripped; an all-space one dropped).
fn split_names(v: Option<&Value>) -> Vec<String> {
    text_of(v).split(',').filter(|x| !ax_config::pyfmt::py_strip(x).is_empty()).map(str::to_string).collect()
}

fn unique(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    items.into_iter().filter(|x| seen.insert(x.clone())).collect()
}

/// `_video_fields(db, channel_id, message_id, message)`.
pub fn video_fields(conn: &Connection, channel_id: &str, message_id: i64, message: Option<&MessageFacts>) -> ax_db::rusqlite::Result<VideoFields> {
    let mut stmt = conn.prepare(
        "SELECT m.*, GROUP_CONCAT(DISTINCT p.name) performers, GROUP_CONCAT(DISTINCT lp.name) local_performers, \
         GROUP_CONCAT(DISTINCT s.name) studios, GROUP_CONCAT(DISTINCT t.name) tags FROM media m \
         LEFT JOIN video_performers vp ON vp.video_id=m.id LEFT JOIN performers p ON p.id=vp.performer_id \
         LEFT JOIN local_video_performers lvp ON lvp.video_id=m.id LEFT JOIN performers lp ON lp.id=lvp.performer_id \
         LEFT JOIN video_studios vs ON vs.video_id=m.id LEFT JOIN studios s ON s.id=vs.studio_id \
         LEFT JOIN video_tags vt ON vt.video_id=m.id LEFT JOIN tags t ON t.id=vt.tag_id \
         WHERE m.source_channel=? AND m.source_message_id=? GROUP BY m.id",
    )?;
    let names: Vec<String> = stmt.column_names().map(str::to_string).collect();
    let row: Map<String, Value> = stmt
        .query_row(params![channel_id, message_id], |r| {
            let mut m = Map::new();
            for (i, n) in names.iter().enumerate() {
                // a later column of the same name wins, as `dict(row)` keeps the last
                m.insert(n.clone(), sql_value(r.get_ref(i)?));
            }
            Ok(m)
        })
        .optional()?
        .unwrap_or_default();
    let media_id = number_of(row.get("id")) as i64;
    let mut locks: Vec<String> = Vec::new();
    if media_id != 0 {
        let mut stmt = conn.prepare("SELECT field FROM metadata_mapping_locks WHERE video_id=? AND locked=1")?;
        let fields = stmt.query_map([media_id], |r| Ok(sql_value(r.get_ref(0)?)))?;
        for f in fields {
            let f = f?;
            let text = if f.is_null() { "None".to_string() } else { settings::py_str(&f) };
            locks.push(ax_config::pyfmt::py_strip(&text).to_lowercase());
        }
    }
    locks.sort();
    locks.dedup();
    let provider_performers = split_names(row.get("performers"));
    let local_performers = split_names(row.get("local_performers"));
    let performers = if locks.iter().any(|l| l == "performer") { unique(local_performers) } else { unique(provider_performers.into_iter().chain(local_performers)) };
    let site = ax_config::pyfmt::py_strip(&text_of(row.get("site_name"))).to_string();
    let studio = if locks.iter().any(|l| l == "site") { site } else { split_names(row.get("studios")).into_iter().next().filter(|s| !s.is_empty()).unwrap_or(site) };
    let mut filename = text_of(row.get("filename"));
    if filename.is_empty() {
        filename = message.and_then(|m| m.file_name.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| format!("video_{message_id}.mp4"));
    }
    let mut title = ax_config::pyfmt::py_strip(&text_of(row.get("title"))).to_string();
    if title.is_empty() {
        title = ax_core::split_names::stem_suffix(ax_core::split_names::path_name(&filename)).0.to_string();
    }
    let mut date = text_of(row.get("release_date"));
    if date.is_empty() {
        date = text_of(row.get("upload_date")).chars().take(10).collect();
    }
    if date.is_empty() {
        date = message.and_then(|m| m.date.clone()).map(|d| d.chars().take(10).collect()).unwrap_or_default();
    }
    let mut duration = number_of(row.get("duration"));
    if duration == 0.0 {
        duration = message.map(|m| m.duration).unwrap_or(0.0);
    }
    let fields = CaptionFields { title, filename, studio, performers, tags: split_names(row.get("tags")), date, duration, height: number_of(row.get("height")).trunc() as i64 };
    Ok(VideoFields { fields, row, mapping_locks: locks })
}
