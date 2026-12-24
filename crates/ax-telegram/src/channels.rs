//! Three small helpers about channels:
//! - the marked peer id Archive X keys its catalogue by (`core/telegram_identity.py`);
//! - the freshness of a channel's video index, kept in a setting (`core/channel_index_state.py`);
//! - the checks of a channel sync: who may change a channel's title and photo, and the photo made for Telegram
//!   (`core/channel_sync.py`).

use std::io::Cursor;

use serde_json::{json, Map, Value};

const CHANNEL_MARK: i64 = 1_000_000_000_000;
const PLAIN_ID_MAX: i64 = 9_999_999_999;

/// What kind of peer an id belongs to (a Telethon peer, input peer or entity of that kind).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerKind {
    User,
    /// A small group.
    Chat,
    /// A channel or supergroup.
    Channel,
}

/// The id Telegram's `get_peer_id` gives a peer: a user's id as it is, a small group's negated, a channel's as −(10¹² + id). An
/// id that is not a plain one (outside 1…9,999,999,999, e.g. already marked) is read back to its plain form first, as Telethon does.
pub fn peer_id(kind: PeerKind, id: i64) -> i64 {
    let plain = |n: i64| if (1..=PLAIN_ID_MAX).contains(&n) { n } else { crate::bare(n) };
    match kind {
        PeerKind::User => id,
        PeerKind::Chat => -plain(id),
        PeerKind::Channel => -(CHANNEL_MARK + plain(id)),
    }
}

/// `canonical_peer_id` of a peer whose kind is known: its marked id, as text.
pub fn canonical_peer_id(kind: PeerKind, id: i64) -> String {
    peer_id(kind, id).to_string()
}

/// `canonical_peer_id` of an id given as text or a number: kept as it is (trimmed), never read as a kind it cannot show.
pub fn canonical_raw_id(raw: &str) -> String {
    raw.trim().to_string()
}

/// What Telegram says of the account in a channel, as far as a sync needs it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Permissions {
    /// The account created the channel.
    pub is_creator: bool,
    /// The change-info flag of Telethon's `ParticipantPermissions`, when that is what was asked.
    pub change_info: Option<bool>,
    /// The change-info right among the participant's admin rights (a raw participant).
    pub admin_change_info: bool,
}

/// Whether the account may change the channel's title and photo: its creator, or an admin with the change-info right.
pub fn has_change_info_permission(permissions: Option<&Permissions>) -> bool {
    let Some(p) = permissions else { return false };
    if p.is_creator {
        return true;
    }
    p.change_info.unwrap_or(p.admin_change_info)
}

/// The settings key of a channel's index state.
pub const INDEX_STATE_PREFIX: &str = "video_index_state_v2_";
/// The version of the state written.
pub const INDEX_STATE_VERSION: i64 = 1;
/// An index younger than this is fresh.
pub const DEFAULT_FRESHNESS_SECONDS: i64 = 300;

/// The settings key of `channel`'s index state.
pub fn index_state_key(channel: i64) -> String {
    format!("{INDEX_STATE_PREFIX}{channel}")
}

/// Where the state is kept: the app's settings.
pub trait IndexStateStore {
    fn setting(&self, key: &str) -> Option<Value>;
    fn set_setting(&mut self, key: &str, value: Value);
}

/// The state kept for `channel`: an object, or an empty one when there is none or it cannot be read (text is read as JSON).
pub fn load_index_state(store: &dyn IndexStateStore, channel: i64) -> Map<String, Value> {
    let raw = store.setting(&index_state_key(channel)).unwrap_or_else(|| json!({}));
    let raw = match raw {
        Value::String(text) => serde_json::from_str(&text).unwrap_or(Value::Null),
        other => other,
    };
    match raw {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// What `save_index_state` is told.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IndexState {
    pub record_count: i64,
    pub highest_message_id: i64,
    pub complete: bool,
    pub dirty: bool,
    pub indexed_at: f64,
}

/// Write `channel`'s state and give it back. Counts below 0 are kept as 0.
pub fn save_index_state(store: &mut dyn IndexStateStore, channel: i64, state: IndexState) -> Value {
    let value = json!({
        "version": INDEX_STATE_VERSION,
        "index_version": 2,
        "record_count": state.record_count.max(0),
        "highest_message_id": state.highest_message_id.max(0),
        "complete": state.complete,
        "dirty": state.dirty,
        "indexed_at": state.indexed_at,
    });
    store.set_setting(&index_state_key(channel), value.clone());
    value
}

/// Python's truth of a JSON value.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// Python's `value == n` for a JSON value (a number equal to it, or a boolean of that value).
fn equals(v: Option<&Value>, n: i64) -> bool {
    match v {
        Some(Value::Number(x)) => x.as_f64() == Some(n as f64),
        Some(Value::Bool(b)) => i64::from(*b) == n,
        _ => false,
    }
}

/// Python's `float(value or 0)`.
fn as_float(v: Option<&Value>) -> f64 {
    if !truthy(v) {
        return 0.0;
    }
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// Python's `int(value or 0)`.
fn as_int(v: Option<&Value>) -> i64 {
    if !truthy(v) {
        return 0;
    }
    match v {
        Some(Value::Number(n)) => n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// Whether the index is known (written by this version), fresh (complete, not dirty, at most `max_age` seconds old), its age.
pub fn freshness(state: &Map<String, Value>, now: f64, max_age: i64) -> Value {
    let indexed_at = as_float(state.get("indexed_at"));
    let age = (indexed_at != 0.0).then(|| (now - indexed_at).max(0.0));
    let known = equals(state.get("version"), INDEX_STATE_VERSION) && equals(state.get("index_version"), 2) && indexed_at != 0.0;
    let fresh = known && truthy(state.get("complete")) && !truthy(state.get("dirty")) && age.is_some_and(|a| a <= max_age.max(0) as f64);
    json!({
        "known": known,
        "fresh": fresh,
        "age_seconds": age.map(|a| a as i64),
        "max_age_seconds": max_age,
        "dirty": truthy(state.get("dirty")),
        "complete": truthy(state.get("complete")),
    })
}

/// [`freshness`] with the counts and the time it was indexed.
pub fn status(state: &Map<String, Value>, now: f64, max_age: i64) -> Value {
    let mut out = freshness(state, now, max_age);
    let map = out.as_object_mut().expect("freshness is an object");
    map.insert("record_count".into(), json!(as_int(state.get("record_count"))));
    map.insert("highest_message_id".into(), json!(as_int(state.get("highest_message_id"))));
    map.insert("indexed_at".into(), json!(as_float(state.get("indexed_at"))));
    out
}

/// The largest photo Telegram is sent.
pub const PHOTO_MAX_BYTES: usize = 10 * 1024 * 1024;
const PHOTO_MAX_SIDE: u32 = 12_000;
const PHOTO_MAX_PIXELS: u64 = 40_000_000;

/// Why an image cannot be a channel photo. The text is the one the user is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhotoError {
    Empty,
    UnsupportedFormat,
    TooLarge,
    Invalid,
    OverLimit,
}

impl PhotoError {
    pub fn message(self) -> &'static str {
        match self {
            Self::Empty => "No local artwork bytes were supplied",
            Self::UnsupportedFormat => "Upload a PNG, JPEG, WebP, or GIF image",
            Self::TooLarge => "Image dimensions exceed the 40-megapixel safety limit",
            Self::Invalid => "Uploaded artwork is not a valid supported image",
            Self::OverLimit => "Normalized Telegram photo exceeds the 10 MiB limit",
        }
    }
}

impl std::fmt::Display for PhotoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for PhotoError {}

/// A PNG, JPEG, WebP or GIF (its first frame) of at most 12,000 pixels a side and 40 megapixels, made a JPEG (quality 92, no alpha)
/// of at most 10 MiB for Telegram.
pub fn normalize_telegram_photo(image_bytes: &[u8]) -> Result<Vec<u8>, PhotoError> {
    use image::{ImageFormat, ImageReader};
    if image_bytes.is_empty() {
        return Err(PhotoError::Empty);
    }
    let format = image::guess_format(image_bytes).map_err(|_| PhotoError::Invalid)?;
    if !matches!(format, ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP | ImageFormat::Gif) {
        return Err(PhotoError::UnsupportedFormat);
    }
    let reader = || ImageReader::with_format(Cursor::new(image_bytes), format);
    let (width, height) = reader().into_dimensions().map_err(|_| PhotoError::Invalid)?;
    if width == 0 || height == 0 || width > PHOTO_MAX_SIDE || height > PHOTO_MAX_SIDE || u64::from(width) * u64::from(height) > PHOTO_MAX_PIXELS {
        return Err(PhotoError::TooLarge);
    }
    let picture = reader().decode().map_err(|_| PhotoError::Invalid)?.to_rgb8();
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 92).encode_image(&picture).map_err(|_| PhotoError::Invalid)?;
    if out.is_empty() || out.len() > PHOTO_MAX_BYTES {
        return Err(PhotoError::OverLimit);
    }
    Ok(out)
}
