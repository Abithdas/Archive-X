//! Moving messages between channels without ever losing one: copy, verify, and only then delete (`engines/safe_message_move.py`).
//!
//! - [`copy_message_verified`] forwards one media message and reads the copy back. It must still be media of the same kind, with the
//!   same size, document (or photo) and file name (Telegram may cut a long name short), else the copy is deleted again and the source
//!   is left alone.
//! - [`delete_verified_source`] deletes a source only while it is still the document (or photo) that was copied, then looks again.
//!   Nothing here fails: what went wrong is in the answer's `deletion_error`.
//! - [`move_split_group_verified`] copies and verifies every volume of a split video (and its contact sheet) before deleting any
//!   source; when a volume fails, the copies made are deleted and the sources stay. A contact sheet that cannot be copied does not stop
//!   the move, and is not left behind in the old channel either.
//! - [`discover_companion_thumbnail`] finds the contact sheet posted right after a video: an image before any other media that has
//!   the video's name, or has no name at all.

use base64::Engine as _;
use serde_json::{json, Value};

use crate::media_names::{canonical_media_key, path_name, split_part_expected_name, stem_suffix, IMAGE_EXTENSIONS};
use crate::{Message, TelegramApi, TelegramError};

/// Why a copy or a move did not happen.
#[derive(Debug)]
pub enum MoveError {
    /// Refused before anything was copied (Python's `ValueError`).
    Refused(String),
    /// The copy could not be verified; what was copied this time is gone again (Python's `RuntimeError`).
    Unverified(String),
    Telegram(TelegramError),
}

impl MoveError {
    /// The name of the Python exception it was.
    pub fn py_class(&self) -> &'static str {
        match self {
            Self::Refused(_) => "ValueError",
            Self::Unverified(_) => "RuntimeError",
            Self::Telegram(e) => telegram_class(e),
        }
    }
}

impl std::fmt::Display for MoveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(text) | Self::Unverified(text) => f.write_str(text),
            Self::Telegram(e) => write!(f, "{e:?}"),
        }
    }
}

impl From<TelegramError> for MoveError {
    fn from(e: TelegramError) -> Self {
        Self::Telegram(e)
    }
}

/// The Telethon class of a Telegram error (a failed connection is Python's `ConnectionError`).
pub fn telegram_class(e: &TelegramError) -> &'static str {
    match e {
        TelegramError::FloodWait { .. } => "FloodWaitError",
        TelegramError::FileReferenceExpired => "FileReferenceExpiredError",
        TelegramError::OffsetInvalid => "OffsetInvalidError",
        TelegramError::LimitInvalid => "LimitInvalidError",
        TelegramError::MessageIdInvalid => "MessageIdInvalidError",
        TelegramError::MessageNotModified => "MessageNotModifiedError",
        TelegramError::ChannelInvalid => "ChannelInvalidError",
        TelegramError::ChannelPrivate => "ChannelPrivateError",
        TelegramError::AuthKeyUnregistered => "AuthKeyUnregisteredError",
        TelegramError::MediaEmpty => "MediaEmptyError",
        TelegramError::Connection(_) => "ConnectionError",
        TelegramError::Timeout => "TimeoutError",
        TelegramError::Rpc(name) => rpc_class(name),
        TelegramError::NotFound(_) => "ValueError",
    }
}

/// Telethon's class for a refusal by its name: `FILE_PARTS_INVALID` is `FilePartsInvalidError`.
fn rpc_class(name: &str) -> &'static str {
    match name {
        "FILE_PARTS_INVALID" => "FilePartsInvalidError",
        "FILE_ID_INVALID" => "FileIdInvalidError",
        "MEDIA_INVALID" => "MediaInvalidError",
        "PHOTO_INVALID" => "PhotoInvalidError",
        "IMAGE_PROCESS_FAILED" => "ImageProcessFailedError",
        "RANDOM_ID_DUPLICATE" => "RandomIdDuplicateError",
        n if n.starts_with("FILE_PART_") && n.ends_with("_MISSING") => "FilePartMissingError",
        _ => "RPCError",
    }
}

/// `<class>: <text>`, as Python's `f"{type(exc).__name__}: {exc}"`.
fn py_text(e: &MoveError) -> String {
    format!("{}: {e}", e.py_class())
}

fn is_media(m: &Message) -> bool {
    m.document.is_some() || m.photo.is_some()
}

fn file_name(m: &Message) -> String {
    m.document.as_ref().map(|d| d.name.trim().to_string()).unwrap_or_default()
}

fn file_size(m: &Message) -> i64 {
    m.document.as_ref().map(|d| d.size).unwrap_or(0)
}

/// What is known of a message's media.
#[derive(Clone, Debug, PartialEq)]
struct Identity {
    media_kind: &'static str,
    document_id: Option<i64>,
    photo_id: Option<i64>,
    access_hash: String,
    file_reference_b64: String,
    caption: String,
    date: String,
    mime: String,
}

fn identity(m: &Message) -> Identity {
    let doc = m.document.as_ref();
    Identity {
        media_kind: if doc.is_some() {
            "document"
        } else if m.photo.is_some() {
            "photo"
        } else {
            ""
        },
        document_id: doc.map(|d| d.id),
        photo_id: m.photo,
        access_hash: doc.map(|d| d.access_hash.to_string()).filter(|h| h != "0").unwrap_or_default(),
        file_reference_b64: doc.map(|d| base64::engine::general_purpose::STANDARD.encode(&d.file_reference)).unwrap_or_default(),
        caption: m.text.clone(),
        date: m.date.clone(),
        mime: doc.map(|d| d.mime.clone()).unwrap_or_default(),
    }
}

/// `str.casefold()` of the last part of a path.
fn folded_name(text: &str) -> String {
    ax_core::text::casefold(path_name(text))
}

fn normal_name(value: &str) -> String {
    ax_core::text::casefold(value).chars().filter(|c| c.is_alphanumeric()).collect()
}

/// `_matches_name`: the copy's file name is the source's, in any letter case, with only punctuation changed, or cut short by Telegram
/// (one is the start of the other, from 24 letters and digits on). An empty name matches anything.
pub fn matches_name(original: &str, copied: &str) -> bool {
    if original.is_empty() || copied.is_empty() || ax_core::text::casefold(original) == ax_core::text::casefold(copied) {
        return true;
    }
    let (a, b) = (normal_name(original), normal_name(copied));
    a == b || (b.chars().count() >= 24 && a.starts_with(&b)) || (a.chars().count() >= 24 && b.starts_with(&a))
}

/// A verified copy (and, after a move, what became of its source).
#[derive(Clone, Debug, PartialEq)]
pub struct Copied {
    pub source_message_id: i64,
    pub destination_message_id: i64,
    pub size: i64,
    pub filename: String,
    pub source_deleted: bool,
    pub destination_verified: bool,
    pub deletion_error: String,
    pub media_kind: String,
    pub document_id: Option<i64>,
    pub photo_id: Option<i64>,
    pub access_hash: String,
    pub file_reference_b64: String,
    pub caption: String,
    pub date: String,
    pub mime: String,
}

impl Copied {
    pub fn to_json(&self) -> Value {
        json!({
            "source_message_id": self.source_message_id, "destination_message_id": self.destination_message_id, "size": self.size,
            "filename": self.filename, "source_deleted": self.source_deleted, "destination_verified": self.destination_verified,
            "deletion_error": self.deletion_error, "media_kind": self.media_kind, "document_id": self.document_id, "photo_id": self.photo_id,
            "access_hash": self.access_hash, "file_reference_b64": self.file_reference_b64, "caption": self.caption, "date": self.date,
            "mime": self.mime,
        })
    }

    fn with(mut self, deletion: &Deletion) -> Self {
        self.source_message_id = deletion.source_message_id;
        self.source_deleted = deletion.source_deleted;
        self.deletion_error = deletion.deletion_error.clone();
        self
    }
}

async fn one<T: TelegramApi>(api: &T, peer: i64, id: i64) -> Result<Option<Message>, TelegramError> {
    Ok(api.messages(peer, &[id]).await?.into_iter().next().flatten())
}

/// `copy_message_verified`: forward one media message and verify the copy; the source stays. `expected_name` is a split volume's
/// name, which the source and the copy must both have (in any letter case).
pub async fn copy_message_verified<T: TelegramApi>(api: &T, source: i64, destination: i64, message_id: i64, expected_name: &str) -> Result<Copied, MoveError> {
    let original = one(api, source, message_id).await?.filter(is_media);
    let Some(original) = original else { return Err(MoveError::Refused(format!("Source message {message_id} is missing or is not media"))) };
    let original_size = file_size(&original);
    let original_name = file_name(&original);
    let original_identity = identity(&original);
    if !expected_name.is_empty() && folded_name(&original_name) != folded_name(expected_name) {
        return Err(MoveError::Refused(format!(
            "Source split-volume filename mismatch for message {message_id}: expected {}, got {}",
            ax_config_repr(expected_name),
            ax_config_repr(&original_name)
        )));
    }
    let forwarded = api.forward(destination, source, &[message_id]).await?;
    let destination_id = forwarded.into_iter().flatten().next().map(|m| m.id).unwrap_or(0);
    if destination_id <= 0 {
        return Err(MoveError::Unverified("Telegram did not return a destination message ID".into()));
    }
    let checked = verify_copy(api, destination, destination_id, &original_identity, original_size, &original_name, expected_name).await;
    let (copied, copied_size, copied_name) = match checked {
        Ok(found) => found,
        Err(e) => {
            // only the copy made this time goes; the source is kept
            let _ = api.delete(destination, &[destination_id]).await;
            return Err(e);
        }
    };
    let pick = |a: &str, b: &str| if a.is_empty() { b.to_string() } else { a.to_string() };
    Ok(Copied {
        source_message_id: message_id,
        destination_message_id: destination_id,
        size: if copied_size != 0 { copied_size } else { original_size },
        filename: pick(&copied_name, &original_name),
        source_deleted: false,
        destination_verified: true,
        deletion_error: String::new(),
        media_kind: pick(copied.media_kind, original_identity.media_kind),
        document_id: copied.document_id.filter(|d| *d != 0).or(original_identity.document_id),
        photo_id: copied.photo_id.filter(|p| *p != 0).or(original_identity.photo_id),
        access_hash: pick(&copied.access_hash, &original_identity.access_hash),
        file_reference_b64: pick(&copied.file_reference_b64, &original_identity.file_reference_b64),
        caption: pick(&copied.caption, &original_identity.caption),
        date: pick(&copied.date, &original_identity.date),
        mime: pick(&copied.mime, &original_identity.mime),
    })
}

/// Python's `repr` of a text, as the error messages show names.
fn ax_config_repr(text: &str) -> String {
    ax_config::pyfmt::py_repr_str(text)
}

async fn verify_copy<T: TelegramApi>(
    api: &T,
    destination: i64,
    destination_id: i64,
    original: &Identity,
    original_size: i64,
    original_name: &str,
    expected_name: &str,
) -> Result<(Identity, i64, String), MoveError> {
    let copied = one(api, destination, destination_id).await?.filter(is_media);
    let Some(copied) = copied else { return Err(MoveError::Unverified("Destination copy could not be verified as media; source was preserved".into())) };
    let copied_size = file_size(&copied);
    if original_size != 0 && copied_size != 0 && original_size != copied_size {
        return Err(MoveError::Unverified(format!("Destination size mismatch ({copied_size} != {original_size}); source was preserved")));
    }
    let found = identity(&copied);
    if !original.media_kind.is_empty() && found.media_kind != original.media_kind {
        return Err(MoveError::Unverified("Destination media type mismatch; source was preserved".into()));
    }
    let id_text = |id: Option<i64>| id.filter(|i| *i != 0).map(|i| i.to_string()).unwrap_or_default();
    if original.document_id.is_some_and(|d| d != 0) && id_text(found.document_id) != id_text(original.document_id) {
        return Err(MoveError::Unverified("Destination document ID missing or mismatched; source was preserved".into()));
    }
    if original.photo_id.is_some_and(|p| p != 0) && id_text(found.photo_id) != id_text(original.photo_id) {
        return Err(MoveError::Unverified("Destination photo ID missing or mismatched; source was preserved".into()));
    }
    let copied_name = file_name(&copied);
    if !matches_name(original_name, &copied_name) {
        return Err(MoveError::Unverified("Destination filename mismatch; source was preserved".into()));
    }
    if !expected_name.is_empty() && folded_name(&copied_name) != folded_name(expected_name) {
        return Err(MoveError::Unverified(format!(
            "Destination split-volume filename mismatch: expected {}, got {}",
            ax_config_repr(expected_name),
            ax_config_repr(&copied_name)
        )));
    }
    Ok((found, copied_size, copied_name))
}

/// What became of a source.
#[derive(Clone, Debug, PartialEq)]
pub struct Deletion {
    pub source_message_id: i64,
    pub source_deleted: bool,
    /// Empty when it was deleted (or was gone already).
    pub deletion_error: String,
}

impl Deletion {
    pub fn to_json(&self) -> Value {
        json!({"source_message_id": self.source_message_id, "source_deleted": self.source_deleted, "deletion_error": self.deletion_error})
    }
}

/// `delete_verified_source`: delete a source only while it is the document (or, with no document given, the photo) that was copied;
/// refused when neither is given. A source already gone counts as deleted.
pub async fn delete_verified_source<T: TelegramApi>(api: &T, source: i64, message_id: i64, expected_document: &str, expected_photo: &str) -> Deletion {
    let answer = |deleted: bool, error: String| Deletion { source_message_id: message_id, source_deleted: deleted, deletion_error: error };
    let run = async {
        let Some(found) = one(api, source, message_id).await? else { return Ok(answer(true, String::new())) };
        let matched = if !expected_document.is_empty() {
            found.document.as_ref().map(|d| d.id).filter(|d| *d != 0).map(|d| d.to_string()).unwrap_or_default() == expected_document
        } else if !expected_photo.is_empty() {
            found.photo.filter(|p| *p != 0).map(|p| p.to_string()).unwrap_or_default() == expected_photo
        } else {
            false
        };
        if !matched {
            return Ok(answer(false, "Source media identity changed or is unavailable; automatic deletion was refused".into()));
        }
        api.delete(source, &[message_id]).await?;
        let deleted = one(api, source, message_id).await?.is_none();
        Ok::<_, TelegramError>(answer(deleted, if deleted { String::new() } else { "Telegram returned the source message after deletion".into() }))
    };
    run.await.unwrap_or_else(|e| answer(false, py_text(&MoveError::Telegram(e))))
}

/// An id as the expected identity of [`delete_verified_source`]: empty for none (or 0).
fn id_arg(id: Option<i64>) -> String {
    id.filter(|i| *i != 0).map(|i| i.to_string()).unwrap_or_default()
}

/// `move_message_verified`: copy and verify, then delete the source if it is still the same.
pub async fn move_message_verified<T: TelegramApi>(api: &T, source: i64, destination: i64, message_id: i64) -> Result<Copied, MoveError> {
    let copied = copy_message_verified(api, source, destination, message_id, "").await?;
    let deletion = delete_verified_source(api, source, message_id, &id_arg(copied.document_id), &id_arg(copied.photo_id)).await;
    Ok(copied.with(&deletion))
}

/// A volume of a split group, as the registry has it.
#[derive(Clone, Debug, PartialEq)]
pub struct SplitPart {
    pub part_index: i64,
    pub message_id: i64,
    pub size_bytes: i64,
    pub telegram_filename: String,
}

/// A split video's volumes (in any order) and its contact sheet (0 for none).
#[derive(Clone, Debug, PartialEq)]
pub struct SplitGroup {
    pub group_id: String,
    pub logical_filename: String,
    pub total_size: i64,
    pub primary_message_id: i64,
    pub thumbnail_message_id: i64,
    pub parts: Vec<SplitPart>,
}

/// A volume moved.
#[derive(Clone, Debug, PartialEq)]
pub struct MovedPart {
    pub copied: Copied,
    pub part_index: i64,
    pub logical_filename: String,
    pub telegram_filename: String,
    pub size_bytes: i64,
}

impl MovedPart {
    pub fn to_json(&self) -> Value {
        let mut v = self.copied.to_json();
        let o = v.as_object_mut().expect("an object");
        o.insert("part_index".into(), json!(self.part_index));
        o.insert("logical_filename".into(), json!(self.logical_filename));
        o.insert("telegram_filename".into(), json!(self.telegram_filename));
        o.insert("size_bytes".into(), json!(self.size_bytes));
        v
    }
}

/// A split group moved.
#[derive(Clone, Debug, PartialEq)]
pub struct MovedGroup {
    pub thumbnail_warning: String,
    pub group_id: String,
    pub logical_filename: String,
    pub total_size: i64,
    pub parts: Vec<MovedPart>,
    pub thumbnail: Option<Copied>,
    pub primary_message_id: i64,
    pub all_destinations_verified: bool,
    pub source_deletion_pending: bool,
}

impl MovedGroup {
    pub fn to_json(&self) -> Value {
        json!({
            "thumbnail_warning": self.thumbnail_warning, "group_id": self.group_id, "logical_filename": self.logical_filename,
            "total_size": self.total_size, "parts": self.parts.iter().map(MovedPart::to_json).collect::<Vec<_>>(),
            "thumbnail": self.thumbnail.as_ref().map(Copied::to_json), "primary_message_id": self.primary_message_id,
            "all_destinations_verified": self.all_destinations_verified, "source_deletion_pending": self.source_deletion_pending,
        })
    }
}

/// `move_split_group_verified`: every volume (and the contact sheet) is copied and verified before any source is deleted.
pub async fn move_split_group_verified<T: TelegramApi>(api: &T, source: i64, destination: i64, group: &SplitGroup) -> Result<MovedGroup, MoveError> {
    let mut parts = group.parts.clone();
    parts.sort_by_key(|p| p.part_index);
    let logical = path_name(&group.logical_filename).to_string();
    let in_order = parts.iter().enumerate().all(|(i, p)| p.part_index == i as i64 + 1);
    if logical.is_empty() || parts.is_empty() || !in_order {
        return Err(MoveError::Refused("Split group is incomplete; refusing to move individual volumes".into()));
    }
    let expected_total: i64 = parts.iter().map(|p| p.size_bytes).sum();
    if parts.iter().any(|p| p.size_bytes <= 0 || p.message_id <= 0) {
        return Err(MoveError::Refused("Split group contains a missing or empty volume".into()));
    }
    if expected_total != group.total_size {
        return Err(MoveError::Refused("Split group total size is inconsistent; refusing to move it".into()));
    }
    if parts[0].message_id != group.primary_message_id {
        return Err(MoveError::Refused("Split group primary message is not volume 001".into()));
    }
    let mut copied_parts: Vec<MovedPart> = Vec::new();
    for part in &parts {
        let step = async {
            let expected = split_part_expected_name(&logical, part.part_index, &part.telegram_filename);
            if path_name(&part.telegram_filename) != expected {
                return Err(MoveError::Refused(format!("Registered volume {:03} has an unexpected filename", part.part_index)));
            }
            let copied = copy_message_verified(api, source, destination, part.message_id, &expected).await?;
            if copied.size != part.size_bytes {
                // as in Python, this copy is not taken back with the others: it stays in the destination as an orphan
                return Err(MoveError::Unverified(format!("Destination volume {:03} size did not match the registered size", part.part_index)));
            }
            Ok(MovedPart { copied, part_index: part.part_index, logical_filename: logical.clone(), telegram_filename: expected, size_bytes: part.size_bytes })
        };
        match step.await {
            Ok(moved) => copied_parts.push(moved),
            Err(e) => {
                // no source was deleted yet: only the copies of this attempt go (one that cannot is a harmless orphan)
                let mut new_ids: Vec<i64> = copied_parts.iter().map(|p| p.copied.destination_message_id).collect();
                new_ids.retain(|id| *id > 0);
                if !new_ids.is_empty() {
                    let _ = api.delete(destination, &new_ids).await;
                }
                return Err(e);
            }
        }
    }
    let mut copied_companions: Vec<Copied> = Vec::new();
    let mut thumbnail_warning = String::new();
    let mut orphan = 0;
    if group.thumbnail_message_id > 0 {
        match copy_message_verified(api, source, destination, group.thumbnail_message_id, "").await {
            Ok(c) => copied_companions.push(c),
            Err(e) => {
                thumbnail_warning = format!("Contact sheet could not be copied ({})", py_text(&e));
                orphan = group.thumbnail_message_id;
            }
        }
    }
    let mut part_deletions = Vec::new();
    for mut part in copied_parts {
        let deletion = delete_verified_source(api, source, part.copied.source_message_id, &id_arg(part.copied.document_id), "").await;
        part.copied = part.copied.with(&deletion);
        part_deletions.push(part);
    }
    let mut companion_deletions = Vec::new();
    for companion in copied_companions {
        let deletion = delete_verified_source(api, source, companion.source_message_id, &id_arg(companion.document_id), &id_arg(companion.photo_id)).await;
        companion_deletions.push(companion.with(&deletion));
    }
    if orphan != 0 && part_deletions.iter().all(|p| p.copied.source_deleted) {
        let removed = async {
            api.delete(source, &[orphan]).await?;
            Ok::<_, TelegramError>(one(api, source, orphan).await?.is_none())
        };
        match removed.await {
            Ok(true) => thumbnail_warning += "; it was removed from the source channel",
            Ok(false) => thumbnail_warning += "; it is still in the source channel",
            Err(e) => thumbnail_warning += &format!("; removing it from the source channel failed: {}", telegram_class(&e)),
        }
    }
    let pending = part_deletions.iter().any(|p| !p.copied.source_deleted) || companion_deletions.iter().any(|c| !c.source_deleted);
    Ok(MovedGroup {
        thumbnail_warning,
        group_id: group.group_id.clone(),
        logical_filename: logical,
        total_size: expected_total,
        primary_message_id: part_deletions[0].copied.destination_message_id,
        parts: part_deletions,
        thumbnail: companion_deletions.into_iter().next(),
        all_destinations_verified: true,
        source_deletion_pending: pending,
    })
}

/// An image: a photo, or a document of an image type (by its MIME type or its name).
fn is_image(m: &Message) -> bool {
    if m.photo.is_some() {
        return true;
    }
    let Some(doc) = &m.document else { return false };
    doc.mime.to_lowercase().starts_with("image/") || IMAGE_EXTENSIONS.contains(&stem_suffix(&doc.name).1.to_lowercase().as_str())
}

/// `discover_companion_thumbnail`: the message id of the contact sheet posted after `video_message_id` (within `look_ahead` messages,
/// at least one), or 0. Deleted messages are skipped; the first other message decides: an image with the video's name (or with no
/// name) is the sheet, anything else means there is none.
pub async fn discover_companion_thumbnail<T: TelegramApi>(api: &T, source: i64, video_message_id: i64, video_name: &str, look_ahead: i64) -> i64 {
    if video_message_id <= 0 {
        return 0;
    }
    let ids: Vec<i64> = (1..=look_ahead.max(1)).map(|offset| video_message_id + offset).collect();
    let Ok(found) = api.messages(source, &ids).await else { return 0 };
    let video_key = canonical_media_key(path_name(video_name));
    // the first message there decides (Python's loop never got past it: its `first_existing` stays true)
    let Some(message) = found.into_iter().flatten().next() else { return 0 };
    if !is_image(&message) {
        return 0;
    }
    let name = file_name(&message);
    if name.is_empty() || (!video_key.is_empty() && canonical_media_key(path_name(&name)) == video_key) {
        message.id
    } else {
        0
    }
}
