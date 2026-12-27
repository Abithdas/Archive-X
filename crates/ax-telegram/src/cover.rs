//! A video's custom cover and finding the message an upload made (`engines/telegram_sender.py`, "Cover photos" and "Local upload message
//! resolution").
//!
//! - [`upload_cover_photo`]: the contact sheet uploaded, then registered as a photo, which a video can use as its cover. A sheet uploaded
//!   once ([`preupload_cover_file`]) can serve the cover and the separate picture; the first time Telegram refuses it for the second use,
//!   [`CoverReuse`] is switched off and every sheet is uploaded each time, as before.
//! - [`ensure_local_video_cover`]: a video Upload Local Files sent is given its cover again when it has none, and Telegram must show it
//!   afterwards ("Telegram did not persist the repaired custom cover" otherwise).
//! - [`resolve_local_upload_message`]: after a send whose answer was lost, the one message newer than the saved watermark with the file's
//!   name (or its exact size), the right kind and the caption; two such messages leave the delivery ambiguous.
//!
//! Python's `_sent_message_id_from_response` read the message id out of Telegram's `Updates`; the client does that here, and the
//! [`TelegramApi`] calls answer the message itself.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use ax_config::pyfmt::{py_repr_str, py_strip};

use crate::media_names::{canonical_media_key, IMAGE_EXTENSIONS, VIDEO_EXTENSIONS};
use crate::part_upload::StatusFn;
use crate::safe_move::telegram_class;
use crate::send_retry::{await_upload_stage, retry, Fault, Pause};
use crate::transfer::TransferTimer;
use crate::{InputFile, Message, TelegramApi, TelegramError};

/// `CoverReuse.enabled`: whether one uploaded contact sheet may serve both the cover and the picture. One value per process.
#[derive(Debug)]
pub struct CoverReuse(AtomicBool);

impl Default for CoverReuse {
    fn default() -> Self {
        Self(AtomicBool::new(true))
    }
}

impl CoverReuse {
    pub fn enabled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    pub fn disable(&self) {
        self.0.store(false, Ordering::SeqCst);
    }

    pub fn reset(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// What the cover steps share: the pauses between tries, the transfer timer (FloodWaits, refused reuse), the job's status and how often
/// a long wait is said (15 s in Python).
pub struct Sending<'a, P: Pause> {
    pub pause: &'a P,
    pub timer: &'a Mutex<TransferTimer>,
    pub status: Option<&'a StatusFn<'a>>,
    pub interval: f64,
}

impl<P: Pause> Sending<'_, P> {
    /// `_await_upload_stage(work, status, stage)`: the stage said, and again while Telegram takes long.
    pub async fn stage<T>(&self, work: impl std::future::Future<Output = T>, stage: &str) -> T {
        match self.status {
            Some(status) => {
                let mut say = |m: &str| status(m, 0);
                await_upload_stage(work, Some(&mut say), stage, self.interval).await
            }
            None => await_upload_stage(work, None, stage, self.interval).await,
        }
    }
}

/// A FloodWait told to the transfer timer.
fn flood(timer: &Mutex<TransferTimer>, seconds: i64) {
    timer.lock().unwrap_or_else(|p| p.into_inner()).flood(seconds as f64);
}

/// An error of a cover step, as Python's exception: its class and its text.
#[derive(Debug, Clone, PartialEq)]
pub enum CoverFault {
    Telegram(TelegramError),
    /// `RuntimeError`
    Runtime(String),
}

impl CoverFault {
    pub fn class(&self) -> &'static str {
        match self {
            Self::Telegram(e) => telegram_class(e),
            Self::Runtime(_) => "RuntimeError",
        }
    }
}

impl std::fmt::Display for CoverFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Telegram(e) => e.fmt(f),
            Self::Runtime(t) => f.write_str(t),
        }
    }
}

impl Fault for CoverFault {
    fn seconds(&self) -> i64 {
        match self {
            Self::Telegram(e) => e.seconds(),
            Self::Runtime(_) => 0,
        }
    }
}

impl From<TelegramError> for CoverFault {
    fn from(e: TelegramError) -> Self {
        Self::Telegram(e)
    }
}

/// Why a video's cover could not be made sure of: `LocalVideoCoverError` (the video needs a cover repair before the delivery can finish,
/// `message_id` says which), or another error on the way.
#[derive(Debug, Clone, PartialEq)]
pub enum CoverError {
    LocalVideoCover { message: String, message_id: i64 },
    Other(CoverFault),
}

impl CoverError {
    fn local(message: String, message_id: i64) -> Self {
        Self::LocalVideoCover { message, message_id }
    }

    pub fn class(&self) -> &'static str {
        match self {
            Self::LocalVideoCover { .. } => "LocalVideoCoverError",
            Self::Other(f) => f.class(),
        }
    }
}

impl std::fmt::Display for CoverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LocalVideoCover { message, .. } => f.write_str(message),
            Self::Other(e) => e.fmt(f),
        }
    }
}

const REFUSED_UPLOAD_TOKENS: [&str; 7] = ["FILE_ID_INVALID", "FILE_PARTS_INVALID", "FILE_PART_", "FILE_REFERENCE", "MEDIA_INVALID", "IMAGE_PROCESS_FAILED", "ALREADY_USED"];
const REFUSED_UPLOAD_CLASSES: [&str; 9] = [
    "FileIdInvalidError",
    "FilePartsInvalidError",
    "FilePartInvalidError",
    "FilePartMissingError",
    "FileReferenceInvalidError",
    "FileReferenceExpiredError",
    "FileReferenceEmptyError",
    "MediaInvalidError",
    "ImageProcessFailedError",
];

/// `upload_was_refused(exc)`, given the error's class and text: Telegram refused an uploaded file (so no message was made), and it is
/// safe to upload again.
pub fn upload_was_refused(class: &str, text: &str) -> bool {
    if REFUSED_UPLOAD_CLASSES.contains(&class) {
        return true;
    }
    let text = format!("{class} {text}").to_uppercase().replace(' ', "_");
    REFUSED_UPLOAD_TOKENS.iter().any(|t| text.contains(t))
}

fn refused(e: &CoverFault) -> bool {
    upload_was_refused(e.class(), &e.to_string())
}

/// `preupload_cover_file(client, thumb, file_name=)`: the sheet uploaded once, or `None` when reuse is off, there is no sheet, or the
/// upload failed (the callers then upload as before).
pub async fn preupload_cover_file<T: TelegramApi>(api: &T, reuse: &CoverReuse, thumb: &[u8], file_name: &str) -> Option<InputFile> {
    if !reuse.enabled() || thumb.is_empty() {
        return None;
    }
    api.upload_bytes(file_name, thumb).await.ok()
}

/// `_register_cover_photo(client, target, uploaded, status, stop_on_refusal=)`: the uploaded sheet as a photo (its id), tried three times;
/// with `stop_on_refusal` (a shared upload) a refusal comes back at once, for the caller to upload again.
pub async fn register_cover_photo<T: TelegramApi, P: Pause>(api: &T, peer: i64, uploaded: &InputFile, ctx: &Sending<'_, P>, stop_on_refusal: bool) -> Result<i64, CoverFault> {
    let stop = |e: &CoverFault| refused(e);
    let stop_if: Option<&(dyn Fn(&CoverFault) -> bool + Sync)> = if stop_on_refusal { Some(&stop) } else { None };
    retry(
        || async { ctx.stage(api.upload_photo(peer, uploaded), "Registering Telegram video cover").await.map_err(CoverFault::from) },
        3,
        1.0,
        30.0,
        stop_if,
        ctx.pause,
        &mut |s| flood(ctx.timer, s),
    )
    .await
}

/// `_upload_cover_photo(client, target, thumb, status_callback=, uploaded=)`: the cover's photo id. A sheet uploaded before is used when
/// given; if Telegram refuses it, the sheet is uploaded again and reuse is switched off for the rest of the process.
pub async fn upload_cover_photo<T: TelegramApi, P: Pause>(
    api: &T,
    peer: i64,
    thumb: &[u8],
    uploaded: Option<&InputFile>,
    reuse: &CoverReuse,
    ctx: &Sending<'_, P>,
) -> Result<i64, CoverFault> {
    if let Some(uploaded) = uploaded {
        match register_cover_photo(api, peer, uploaded, ctx, true).await {
            Ok(photo) => return Ok(photo),
            Err(e) if !refused(&e) => return Err(e),
            Err(_) => {
                reuse.disable();
                ctx.timer.lock().unwrap_or_else(|p| p.into_inner()).reuse(false);
            }
        }
    }
    let uploaded = ctx.stage(api.upload_bytes("cover.jpg", thumb), "Uploading Telegram video cover").await?;
    register_cover_photo(api, peer, &uploaded, ctx, false).await
}

/// `_message_has_custom_cover(message)`: Telegram shows a custom cover on the message's video.
pub fn message_has_custom_cover(m: &Message) -> bool {
    m.document.as_ref().is_some_and(|d| d.cover.is_some())
}

/// `Path(text).name` on POSIX: the last part, trailing slashes aside; `.` has none.
fn path_name(text: &str) -> &str {
    let name = text.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    if name == "." {
        ""
    } else {
        name
    }
}

fn suffix_lower(name: &str) -> String {
    ax_core::split_names::stem_suffix(path_name(name)).1.to_lowercase()
}

/// `_telegram_message_file_name(message)`: the name of the message's file, without a folder.
pub fn message_file_name(m: &Message) -> String {
    m.document.as_ref().map(|d| path_name(py_strip(&d.name)).to_string()).unwrap_or_default()
}

/// `media_utils.is_video_message`: a video, or a file Telegram labels as one by its type or its name.
pub fn is_video_message(m: &Message) -> bool {
    let Some(d) = &m.document else { return false };
    d.video.is_some() || py_strip(&d.mime).to_lowercase().starts_with("video/") || suffix_lower(py_strip(&d.name)).strip_prefix('.').is_some_and(|e| VIDEO_EXTENSIONS.contains(&e))
}

/// `media_utils.is_image_message`: a photo, or a file that is an image by its type or its name.
pub fn is_image_message(m: &Message) -> bool {
    if m.photo.is_some() {
        return true;
    }
    let Some(d) = &m.document else { return false };
    d.mime.to_lowercase().starts_with("image/") || IMAGE_EXTENSIONS.contains(&suffix_lower(&d.name).as_str())
}

/// What an upload's message should look like (`_matches_local_upload_message`'s keywords).
#[derive(Clone, Debug, Default)]
pub struct Expected<'a> {
    pub file_name: &'a str,
    /// The newest message id before the upload began.
    pub baseline_message_id: i64,
    pub caption_text: &'a str,
    pub image: bool,
    pub expected_size: Option<i64>,
}

/// `_matches_local_upload_message(message, …)`: newer than the watermark; the same name (letter case aside, or the same name once
/// normalised, since Telegram may change an extension) or the exact size uploaded; an image or a video as asked; and the caption, when
/// both have one.
pub fn matches_local_upload_message(m: &Message, want: &Expected<'_>) -> bool {
    if m.id <= want.baseline_message_id {
        return false;
    }
    let actual = message_file_name(m);
    let wanted = path_name(want.file_name);
    let fold = ax_core::text::casefold;
    let key = canonical_media_key(&actual);
    let name_ok = fold(&actual) == fold(wanted) || (!actual.is_empty() && key == canonical_media_key(wanted) && !key.is_empty());
    let remote_size = m.document.as_ref().map(|d| d.size).unwrap_or(0);
    let size_ok = want.expected_size.is_some_and(|s| s != 0 && remote_size == s);
    if !(name_ok || size_ok) {
        return false;
    }
    let kind_ok = if want.image {
        is_image_message(m) || m.document.as_ref().is_some_and(|d| d.mime.to_lowercase().starts_with("image/")) || IMAGE_EXTENSIONS.contains(&suffix_lower(&actual).as_str())
    } else {
        is_video_message(m)
    };
    if !kind_ok {
        return false;
    }
    let caption = py_strip(&m.text);
    want.caption_text.is_empty() || caption.is_empty() || caption == py_strip(want.caption_text)
}

/// Why the upload's message could not be told.
#[derive(Debug, Clone, PartialEq)]
pub enum ResolveError {
    Telegram(TelegramError),
    /// `RuntimeError`: more than one message matches.
    Ambiguous(String),
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Telegram(e) => e.fmt(f),
            Self::Ambiguous(t) => f.write_str(t),
        }
    }
}

/// `_resolve_local_upload_message(client, target, …)`: the one message among the newest hundred that matches, `None` when none does.
pub async fn resolve_local_upload_message<T: TelegramApi>(api: &T, peer: i64, want: &Expected<'_>) -> Result<Option<Message>, ResolveError> {
    let recent = api.history(peer, 0, 100).await.map_err(ResolveError::Telegram)?;
    let mut matches: Vec<Message> = recent.into_iter().filter(|m| matches_local_upload_message(m, want)).collect();
    if matches.len() > 1 {
        return Err(ResolveError::Ambiguous(format!(
            "Multiple Telegram messages match {} after checkpoint {}; delivery remains ambiguous.",
            py_repr_str(path_name(want.file_name)),
            want.baseline_message_id
        )));
    }
    Ok(matches.pop())
}

/// `_latest_message_id(client, target)`: the newest message's id, 0 in an empty channel.
pub async fn latest_message_id<T: TelegramApi>(api: &T, peer: i64) -> Result<i64, TelegramError> {
    Ok(api.history(peer, 0, 1).await?.iter().map(|m| m.id).max().unwrap_or(0))
}

fn first(found: Vec<Option<Message>>) -> Option<Message> {
    found.into_iter().flatten().next()
}

/// `_attach_local_video_cover(client, target, message, cover, status_callback=)`: give a video Telegram already has the cover `cover`
/// (a photo id) and read it back to be sure Telegram kept it. "Not modified" means Telegram already holds this cover, which the check
/// then confirms.
pub async fn attach_local_video_cover<T: TelegramApi, P: Pause>(api: &T, peer: i64, message: &Message, cover: i64, ctx: &Sending<'_, P>) -> Result<Message, CoverError> {
    let id = message.id;
    let Some(document) = message.document.as_ref().filter(|_| id != 0) else {
        return Err(CoverError::local("Cover verification failed: the created Telegram video could not be edited.".into(), id));
    };
    let attempt = async {
        let not_modified = |e: &CoverFault| matches!(e, CoverFault::Telegram(TelegramError::MessageNotModified));
        let edited = retry(
            || async { ctx.stage(api.edit_cover(peer, id, document, cover), "Repairing the Telegram video cover").await.map_err(CoverFault::from) },
            3,
            1.0,
            30.0,
            Some(&not_modified),
            ctx.pause,
            &mut |s| flood(ctx.timer, s),
        )
        .await;
        if let Err(e) = edited {
            if !not_modified(&e) {
                return Err(e);
            }
        }
        let checked = first(ctx.stage(api.messages(peer, &[id]), "Verifying the repaired Telegram video cover").await?);
        match checked {
            Some(m) if message_has_custom_cover(&m) => Ok(m),
            _ => Err(CoverFault::Runtime("Telegram did not persist the repaired custom cover".into())),
        }
    };
    attempt.await.map_err(|e| CoverError::local(format!("Cover verification failed for Telegram video {id}: {}: {e}", e.class()), id))
}

/// `ensure_local_video_cover(client, target, message_id, cover_bytes, status_callback=)`: a video of Upload Local Files keeps its cover
/// when Telegram shows one; otherwise the sheet is uploaded, registered and attached, and Telegram must show it afterwards.
pub async fn ensure_local_video_cover<T: TelegramApi, P: Pause>(
    api: &T,
    peer: i64,
    message_id: i64,
    cover_bytes: &[u8],
    reuse: &CoverReuse,
    ctx: &Sending<'_, P>,
) -> Result<Message, CoverError> {
    let other = |e: TelegramError| CoverError::Other(CoverFault::Telegram(e));
    api.channel(peer).await.map_err(other)?;
    let checked = first(ctx.stage(api.messages(peer, &[message_id]), "Checking the existing Telegram video cover").await.map_err(other)?);
    let Some(checked) = checked else {
        return Err(CoverError::local(format!("Cover verification failed: Telegram video {message_id} was not found."), message_id));
    };
    if message_has_custom_cover(&checked) {
        return Ok(checked);
    }
    let cover = upload_cover_photo(api, peer, cover_bytes, None, reuse, ctx)
        .await
        .map_err(|e| CoverError::local(format!("Cover upload failed while repairing Telegram video {message_id}: {}: {e}", e.class()), message_id))?;
    attach_local_video_cover(api, peer, &checked, cover, ctx).await
}
