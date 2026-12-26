//! Send to Telegram (`engines/telegram_sender.py`, `send_video`): an existing Telegram video sent to another channel with Archive X's
//! 36-frame contact sheet as its custom cover, the same sheet sent after it as a separate document, and the copy booked in the
//! Library ([`crate::send_copy`]). The video's bytes stay on Telegram (it is sent again by reference); the source is never changed.
//! The video and its sheet are one delivery: when either is not verified, the video sent is deleted again.

use std::future::Future;
use std::sync::Mutex;

use ax_config::pyfmt::{py_strip, py_truthy};
use ax_db::rusqlite::{params, Connection, OptionalExtension};
use ax_db::upgrade::delivery::Delivery;
use serde_json::{json, Map, Value};

use crate::caption::{render_caption, requires_remote_metadata};
use crate::cover::{CoverReuse, Sending};
use crate::html;
use crate::local_send::{path_name, send_existing_video_with_cover_to, verify_video_cover_message, SendError};
use crate::send_copy::{register_copy, send_copy_delivery, Copy, CopyError};
use crate::send_retry::{retry, Pause};
use crate::send_settings::{ensure_sent_log, video_fields, MessageFacts, VideoFields};
use crate::split::py_str;
use crate::{marked, Message, OutgoingMedia, TelegramApi};

/// What the app does for a send that is not Telegram's or the database's.
pub trait SendHost: Sync {
    /// `metadata.pipeline.identify_video(db, channel_id=, message_id=, filename=, oshash=, force=False, suggest_only=False)`: its
    /// answer, or the class of the exception it raised.
    fn identify(&self, channel_id: i64, message_id: i64, filename: &str, oshash: Option<&str>) -> impl Future<Output = Result<Value, String>> + Send;
    /// `thumbnail_cache.ensure_playback_snapshot_sheet`: the 36-frame contact sheet and its type.
    fn contact_sheet(&self, channel_id: i64, message_id: i64, message: &Message) -> impl Future<Output = Result<Option<(Vec<u8>, String)>, SendError>> + Send;
    /// `thumbnail_cache.playback_snapshot_cached_sync`: the representative still.
    fn representative(&self, channel_id: i64, message_id: i64) -> Option<Vec<u8>>;
    /// The Library ledger's write ([`ax_db::upgrade::record_verified_delivery`]).
    fn record(&self, delivery: &Delivery) -> Result<Value, CopyError>;
    /// `thumbnail_cache.cleanup_telegram_delivery_contact_sheet`: on failure, `"Class: text"` of the exception.
    fn cleanup_sheet(&self, channel_id: i64, message_id: i64) -> Result<(), String>;
    /// `db.log(message, level, event=)`
    fn log(&self, message: &str, level: &str, event: Option<&str>);
    /// `config.now_iso()`
    fn now(&self) -> String;
}

/// The delivery settings a send uses (`settings(db)`'s `template` and `cover_mode`, from [`crate::send_settings::send_settings`]).
pub struct SendOptions {
    pub template: String,
    pub cover_mode: String,
}

impl SendOptions {
    pub fn from_settings(settings: &Map<String, Value>) -> Self {
        let text = |k: &str| settings.get(k).map(py_str).unwrap_or_default();
        Self { template: text("template"), cover_mode: text("cover_mode") }
    }
}

/// The sheet's own source, as Python names it.
pub const THUMBNAIL_SOURCE: &str = "playback-contact-sheet-36";
const EVENT_PENDING: &str = "telegram.send.library_registration_pending";
/// `core.local_first`'s reasons.
pub const LOCAL_CATALOGUE_COMPLETE: &str = "LOCAL_CATALOGUE_COMPLETE";
pub const PROVIDER_REQUIRED: &str = "PROVIDER_REQUIRED";

fn first(found: Vec<Option<Message>>) -> Option<Message> {
    found.into_iter().flatten().next()
}

fn db(e: ax_db::rusqlite::Error) -> SendError {
    SendError::Db(e.to_string())
}

/// `Path(name).stem`
fn stem(name: &str) -> String {
    let name = path_name(name);
    match name.rfind('.') {
        Some(i) if i > 0 && i < name.len() - 1 => name[..i].to_string(),
        _ => name,
    }
}

/// `_video_fields`' answer as the dict `caption_requires_remote_metadata` reads: which keys hold a value (`not in (None, "", [], ())`).
fn present(v: &VideoFields) -> Vec<(&'static str, bool)> {
    let f = &v.fields;
    vec![
        ("row", true),
        ("mapping_locks", !v.mapping_locks.is_empty()),
        ("title", !f.title.is_empty()),
        ("filename", !f.filename.is_empty()),
        ("studio", !f.studio.is_empty()),
        ("performers", !f.performers.is_empty()),
        ("tags", !f.tags.is_empty()),
        ("date", !f.date.is_empty()),
        ("duration", true),
        ("height", true),
    ]
}

fn facts(m: &Message) -> MessageFacts {
    let d = m.document.as_ref();
    MessageFacts {
        file_name: d.map(|d| d.name.clone()).filter(|n| !n.is_empty()),
        duration: d.and_then(|d| d.video.as_ref()).map_or(0.0, |v| v.duration),
        date: Some(m.date.clone()).filter(|d| !d.is_empty()),
    }
}

/// The metadata step: identification only when the template needs a value the Library does not have. Answers its note.
async fn metadata_note<H: SendHost>(conn: &Mutex<Connection>, host: &H, opts: &SendOptions, channel_id: i64, message_id: i64, message: &Message) -> String {
    let local = {
        let db = conn.lock().unwrap_or_else(|p| p.into_inner());
        let existing = db
            .query_row(
                "SELECT filename, oshash, identification_state FROM media WHERE source_channel=? AND source_message_id=? LIMIT 1",
                params![channel_id.to_string(), message_id],
                |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .optional();
        let fields = video_fields(&db, &channel_id.to_string(), message_id, Some(&facts(message)));
        match (existing, fields) {
            (Ok(existing), Ok(fields)) => Ok((existing.unwrap_or_default(), fields)),
            _ => Err(()),
        }
    };
    let Ok(((name, hash), fields)) = local else { return "metadata refresh unavailable: DatabaseError".into() };
    let filename = name
        .filter(|n| !n.is_empty())
        .or_else(|| message.document.as_ref().map(|d| d.name.clone()).filter(|n| !n.is_empty()))
        .unwrap_or_else(|| format!("video_{message_id}.mp4"));
    let oshash = hash.map(|h| py_strip(&h).to_string()).filter(|h| !h.is_empty());
    if !requires_remote_metadata(&opts.template, &present(&fields)) {
        return format!("metadata refresh skipped: {}", LOCAL_CATALOGUE_COMPLETE);
    }
    match host.identify(channel_id, message_id, &filename, oshash.as_deref()).await {
        Ok(answer) => {
            let text = |k: &str| answer.get(k).filter(|v| py_truthy(v)).map(py_str);
            let action = text("action").unwrap_or_default();
            let method = text("method").or_else(|| text("source")).unwrap_or_default();
            if (action == "applied" || action == "suggested") && !method.is_empty() {
                format!("metadata {action}: {method}")
            } else {
                format!("metadata refresh required: {}", PROVIDER_REQUIRED)
            }
        }
        Err(class) => format!("metadata refresh unavailable: {class}"),
    }
}

/// `send_video(db, client, channel_id, message_id, target, thumb_getter, premium=)`: answers Python's dict.
#[allow(clippy::too_many_arguments)]
pub async fn send_video<T: TelegramApi, P: Pause, H: SendHost>(
    api: &T,
    sending: &Sending<'_, P>,
    reuse: &CoverReuse,
    random_bits: &(dyn Fn() -> u64 + Sync),
    conn: &Mutex<Connection>,
    host: &H,
    opts: &SendOptions,
    channel_id: i64,
    message_id: i64,
    target: i64,
    premium: bool,
) -> Result<Value, SendError> {
    ensure_sent_log(&conn.lock().unwrap_or_else(|p| p.into_inner())).map_err(db)?;
    let message = first(api.messages(channel_id, &[message_id]).await.map_err(SendError::Telegram)?);
    let Some(message) = message.filter(|m| m.document.is_some() || m.photo.is_some()) else {
        return Err(SendError::Missing("The video message no longer exists".into()));
    };
    if message.document.is_none() {
        return Err(SendError::Runtime("The selected message is not a Telegram video/document".into()));
    }
    api.channel(target).await.map_err(SendError::Telegram)?;
    let note = metadata_note(conn, host, opts, channel_id, message_id, &message).await;
    let mut v = video_fields(&conn.lock().unwrap_or_else(|p| p.into_inner()), &channel_id.to_string(), message_id, Some(&facts(&message))).map_err(db)?;
    let caption = render_caption(&opts.template, &v.fields, if premium { 4096 } else { 1024 });
    let sheet = match host.contact_sheet(channel_id, message_id, &message).await? {
        Some((bytes, mime)) if !bytes.is_empty() && mime.to_lowercase().starts_with("image/") => bytes,
        _ => return Err(SendError::Runtime("Archive X 36-frame Telegram contact sheet is unavailable".into())),
    };
    let Some(snapshot) = host.representative(channel_id, message_id) else {
        return Err(SendError::Runtime("Canonical representative snapshot is missing after contact-sheet preparation".into()));
    };
    let mut sent: Option<i64> = None;
    let job = Job { api, sending, reuse, random_bits, conn, host, opts, channel_id, message_id, target, message: &message, sheet: &sheet, snapshot: &snapshot };
    match job.deliver(&mut v, &caption, note, &mut sent).await {
        Ok(answer) => Ok(answer),
        Err(e) => {
            if let Some(id) = sent.filter(|&id| id != 0) {
                let _ = api.delete(target, &[id]).await;
            }
            Err(e)
        }
    }
}

struct Job<'a, T, P: Pause, H> {
    api: &'a T,
    sending: &'a Sending<'a, P>,
    reuse: &'a CoverReuse,
    random_bits: &'a (dyn Fn() -> u64 + Sync),
    conn: &'a Mutex<Connection>,
    host: &'a H,
    opts: &'a SendOptions,
    channel_id: i64,
    message_id: i64,
    target: i64,
    message: &'a Message,
    sheet: &'a [u8],
    snapshot: &'a [u8],
}

impl<T: TelegramApi, P: Pause, H: SendHost> Job<'_, T, P, H> {
    fn flood(&self) -> impl FnMut(i64) + Send + '_ {
        |s| self.sending.timer.lock().unwrap_or_else(|p| p.into_inner()).flood(s as f64)
    }

    /// The part after which a failure deletes the video sent (`sent`, once there is one).
    async fn deliver(&self, v: &mut VideoFields, caption: &str, note: String, sent: &mut Option<i64>) -> Result<Value, SendError> {
        let (api, target) = (self.api, self.target);
        let cover_requested = matches!(self.opts.cover_mode.as_str(), "cover" | "both");
        let first_sent = if cover_requested {
            send_existing_video_with_cover_to(api, self.sending, self.reuse, self.random_bits, target, self.message, self.sheet, caption, None).await?
        } else {
            let parsed = html::parse(caption);
            let random_id = ((self.random_bits)() >> 1) as i64;
            let plain = || async {
                let source = first(api.messages(self.channel_id, &[self.message_id]).await?).ok_or(crate::TelegramError::MessageIdInvalid)?;
                let document = source.document.ok_or(crate::TelegramError::MessageIdInvalid)?;
                api.send_media(target, &OutgoingMedia::Existing { document: &document, cover: None }, &parsed, random_id).await
            };
            let mut on_flood = self.flood();
            retry(plain, 3, 1.0, 30.0, None, self.sending.pause, &mut on_flood)
                .await
                .map_err(SendError::Telegram)?
                .ok_or_else(|| SendError::Runtime("Telegram did not return the sent video message".into()))?
        };
        *sent = Some(first_sent.id);
        let checked = verify_video_cover_message(api, target, first_sent.id).await?;
        *sent = Some(checked.id);

        let name = format!("{}.jpg", stem(&v.fields.filename));
        let mut on_flood = self.flood();
        let thumb_msg = retry(|| api.send_document(target, &name, self.sheet, ""), 3, 1.0, 30.0, None, self.sending.pause, &mut on_flood)
            .await
            .map_err(SendError::Telegram)?;
        if thumb_msg.id == 0 {
            return Err(SendError::Runtime("Telegram did not return the separate thumbnail message".into()));
        }
        let read_back = match api.messages(target, &[thumb_msg.id]).await {
            Ok(found) if found.iter().flatten().next().is_some_and(|m| m.document.is_some()) => Ok(()),
            Ok(_) => Err(SendError::Runtime("Telegram did not persist the separate thumbnail document".into())),
            Err(e) => Err(SendError::Telegram(e)),
        };
        if let Err(e) = read_back {
            let _ = api.delete(target, &[thumb_msg.id]).await;
            return Err(e);
        }

        let destination = marked(target).to_string();
        let source_channel = self.channel_id.to_string();
        let now = self.host.now();
        let filename = v.fields.filename.clone();
        {
            let guard = self.conn.lock().unwrap_or_else(|p| p.into_inner());
            let copy = Copy {
                channel_id: &source_channel,
                message_id: self.message_id,
                target_id: &destination,
                sent_id: checked.id,
                sent_size: checked.document.as_ref().map_or(0, |d| d.size),
                thumb_message_id: Some(thumb_msg.id),
                has_thumb: !self.sheet.is_empty(),
                fields: v,
                caption: Some(caption),
                playback_snapshot: Some(self.snapshot),
                now: &now,
            };
            register_copy(&guard, &copy).map_err(db)?;
        }
        let mut notes: Vec<String> = Vec::new();
        let mut library_ready = false;
        let mut library_media_id: Option<i64> = None;
        let delivery = send_copy_delivery(&source_channel, self.message_id, &destination, checked.id, Some(thumb_msg.id), v, caption);
        match self.host.record(&delivery) {
            Ok(answer) => {
                let state = answer.get("snapshot_state").filter(|s| py_truthy(s)).map(py_str).unwrap_or_default();
                library_ready = state.to_uppercase() == "READY";
                library_media_id = answer.get("library_media_id").and_then(crate::split::py_int).filter(|&id| id != 0);
                if !library_ready {
                    notes.push("Library preview is still preparing".into());
                    self.host
                        .log(&format!("Telegram send succeeded but the destination Library preview is still pending for {filename}"), "WARN", Some(EVENT_PENDING));
                }
            }
            Err(e) => {
                self.host
                    .log(&format!("Telegram send succeeded but Library registration is pending for {filename}: {}: {e}", e.class()), "WARN", Some(EVENT_PENDING));
                notes.push("Library registration is pending".into());
            }
        }
        if let Err(e) = self.host.cleanup_sheet(self.channel_id, self.message_id) {
            self.host
                .log(&format!("Verified send but delivery contact-sheet cleanup failed for {}/{}: {e}", self.channel_id, self.message_id), "WARN", None);
        }
        if !note.is_empty() {
            notes.push(note);
        }
        notes.push(format!("thumbnail: {THUMBNAIL_SOURCE}"));
        Ok(json!({
            "ok": true,
            "sent_message_id": checked.id,
            "thumb_message_id": thumb_msg.id,
            "filename": filename,
            "library_media_id": library_media_id,
            "library_ready": library_ready,
            "caption": caption,
            "notes": notes,
            "thumbnail_source": THUMBNAIL_SOURCE,
        }))
    }
}
