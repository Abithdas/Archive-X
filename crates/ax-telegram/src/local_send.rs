//! Sending a video with its cover (`engines/telegram_sender.py`, "Public send operations"): a local contact sheet as a picture, a local
//! video with its cover set in the very request that makes the message, an existing video sent again with a cover, and the check that a
//! sent video kept its cover.
//!
//! A send can be answered and the answer lost. Every local send carries a `random_id`, and a lost answer is reconciled by looking for
//! the one message the upload made after the saved watermark ([`resolve_local_upload_message`]). Nothing counts as sent until Telegram
//! shows the message and, for a video, its cover; a video without one has the cover attached afterwards, or is a `LocalVideoCoverError`.
//!
//! Python's clean-up after a failed local video send never runs: it deletes `sent.id`, and the answer it holds is `Updates`, which has no
//! id. This port leaves it out. The "slow down" status Python installs on the client is for the governed client's FloodWaits on upload
//! parts, which belongs to the client policy; [`crate::part_upload`] reports its own.

use std::path::{Component, Path};
use std::sync::Mutex;

use ax_config::pyfmt::{py_repr_str, py_strip};

use crate::cover::{attach_local_video_cover, CoverError, CoverFault, CoverReuse, Expected, ResolveError, Sending};
use crate::cover::{latest_message_id, matches_local_upload_message, message_has_custom_cover, resolve_local_upload_message, upload_cover_photo};
use crate::html::{self, Caption};
use crate::limits::{AccountProfile, UploadPolicyCache, UploadRefused};
use crate::part_upload::{upload_file, PartPacing, ProgressFn, Report, UploadError};
use crate::safe_move::telegram_class;
use crate::send_retry::{is_missing_or_expired_upload, retry, Pause};
use crate::split::guess_mime;
use crate::transfer::TransferTimer;
use crate::{InputFile, Message, OutgoingMedia, TelegramApi, TelegramError, VideoAttributes};

/// What an upload needs besides Telegram: the cover steps' pauses, timer and status, the part upload's pacing, ledger, clock and random
/// bits (Python's `secrets.randbits(63)`, for file ids and request ids), the account's upload policy, and whether a contact sheet may be
/// used twice.
pub struct Uploader<'a, P: Pause, G: PartPacing> {
    pub sending: Sending<'a, P>,
    pub pacing: &'a G,
    pub ledger: &'a Mutex<crate::send_retry::UploadLedger>,
    pub now: f64,
    pub random_bits: &'a (dyn Fn() -> u64 + Sync),
    pub policy: &'a tokio::sync::Mutex<UploadPolicyCache>,
    pub profile: Option<&'a AccountProfile>,
    pub reuse: &'a CoverReuse,
}

/// Why a send did not go through, as Python's exception: its class and its text.
#[derive(Debug)]
pub enum SendError {
    /// `ValueError`
    Value(String),
    /// `RuntimeError`
    Runtime(String),
    /// `FileNotFoundError`
    Missing(String),
    /// A database error (Python's `sqlite3` errors).
    Db(String),
    Upload(UploadError),
    Refused(UploadRefused),
    Telegram(TelegramError),
    Fault(CoverFault),
    Cover(CoverError),
    Resolve(ResolveError),
    Split(crate::split::SplitError),
}

impl SendError {
    pub fn class(&self) -> &'static str {
        match self {
            Self::Value(_) => "ValueError",
            Self::Runtime(_) => "RuntimeError",
            Self::Missing(_) => "FileNotFoundError",
            Self::Db(_) => "DatabaseError",
            Self::Upload(e) => e.py_class(),
            Self::Refused(UploadRefused::TooLarge { .. }) => "UploadLimitExceeded",
            Self::Refused(UploadRefused::Missing(_)) => "RuntimeError",
            Self::Refused(UploadRefused::Io(_)) => "OSError",
            Self::Telegram(e) => telegram_class(e),
            Self::Fault(f) => f.class(),
            Self::Cover(c) => c.class(),
            Self::Resolve(r) => resolve_class(r),
            Self::Split(e) => e.py_class(),
        }
    }
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Value(t) | Self::Runtime(t) | Self::Missing(t) | Self::Db(t) => f.write_str(t),
            Self::Upload(e) => e.fmt(f),
            Self::Refused(e) => e.fmt(f),
            Self::Telegram(e) => e.fmt(f),
            Self::Fault(e) => e.fmt(f),
            Self::Cover(e) => e.fmt(f),
            Self::Resolve(e) => e.fmt(f),
            Self::Split(e) => e.fmt(f),
        }
    }
}

fn resolve_class(r: &ResolveError) -> &'static str {
    match r {
        ResolveError::Telegram(e) => telegram_class(e),
        ResolveError::Ambiguous(_) => "RuntimeError",
    }
}

/// `f"{type(exc).__name__}: {exc}"`
fn named(e: &SendError) -> String {
    format!("{}: {e}", e.class())
}

/// `Path(text).name` on this system: the last part of the path; `..` is its own name, and `.` or nothing has none.
pub fn path_name(text: &str) -> String {
    match Path::new(text).components().next_back() {
        Some(Component::Normal(n)) => n.to_string_lossy().into_owned(),
        Some(Component::ParentDir) => "..".into(),
        _ => String::new(),
    }
}

fn first(found: Vec<Option<Message>>) -> Option<Message> {
    found.into_iter().flatten().next()
}

fn flood(timer: &Mutex<TransferTimer>, seconds: i64) {
    timer.lock().unwrap_or_else(|p| p.into_inner()).flood(seconds as f64);
}

async fn upload<T: TelegramApi, P: Pause, G: PartPacing>(
    api: &T,
    up: &Uploader<'_, P, G>,
    path: &Path,
    name: &str,
    with_status: bool,
    progress: Option<&ProgressFn<'_>>,
) -> Result<InputFile, SendError> {
    let report = Report { progress, status: if with_status { up.sending.status } else { None } };
    upload_file(api, up.pacing, up.ledger, up.now, || (up.random_bits)(), up.sending.pause, path, Some(name), &report)
        .await
        .map_err(SendError::Upload)
}

/// `send_local_thumbnail_document(client, target, path, file_name=, message_random_id=, baseline_message_id=)`: an Upload Local Files
/// contact sheet posted as a picture. A failed or unanswered send is reconciled against the watermark (the newest message before it,
/// asked when `baseline_message_id` is `None`). `progress` is told the sheet's bytes as they are taken.
#[allow(clippy::too_many_arguments)]
pub async fn send_local_thumbnail_document<T: TelegramApi, P: Pause, G: PartPacing>(
    api: &T,
    up: &Uploader<'_, P, G>,
    peer: i64,
    path: &Path,
    file_name: &str,
    message_random_id: i64,
    baseline_message_id: Option<i64>,
    progress: Option<&ProgressFn<'_>>,
) -> Result<Message, SendError> {
    api.channel(peer).await.map_err(SendError::Telegram)?;
    let given = if file_name.is_empty() { path_name(&path.to_string_lossy()) } else { file_name.to_string() };
    let display = path_name(&given);
    if display.is_empty() || message_random_id == 0 {
        return Err(SendError::Value("A safe thumbnail filename and positive 63-bit Telegram request ID are required".into()));
    }
    let watermark = match baseline_message_id {
        Some(b) => b,
        None => latest_message_id(api, peer).await.map_err(SendError::Telegram)?,
    };
    let want = Expected { file_name: &display, baseline_message_id: watermark, caption_text: "", image: true, expected_size: None };
    let sent = async {
        let file = upload(api, up, path, &display, false, progress).await?;
        let media = OutgoingMedia::Uploaded { file: &file, mime: "image/jpeg", name: &display, video: None, cover: None };
        let none = Caption::default();
        retry(|| api.send_media(peer, &media, &none, message_random_id), 3, 1.0, 30.0, None, up.sending.pause, &mut |s| flood(up.sending.timer, s))
            .await
            .map_err(SendError::Telegram)
    };
    let id = match sent.await {
        Ok(m) => m.map(|m| m.id),
        Err(e) => {
            return match resolve_local_upload_message(api, peer, &want).await {
                Ok(Some(m)) => Ok(m),
                Ok(None) => Err(SendError::Runtime(format!("Companion-image upload failed or is still unconfirmed for {display}: {}", named(&e)))),
                Err(lookup) => Err(SendError::Runtime(format!(
                    "Companion-image upload status is uncertain for {display}: {}; reconciliation failed: {}: {lookup}",
                    named(&e),
                    resolve_class(&lookup)
                ))),
            };
        }
    };
    if let Some(id) = id.filter(|&id| id > watermark) {
        if let Ok(found) = api.messages(peer, &[id]).await {
            if let Some(m) = first(found) {
                return Ok(m);
            }
        }
    }
    match resolve_local_upload_message(api, peer, &want).await.map_err(SendError::Resolve)? {
        Some(m) => Ok(m),
        None => Err(SendError::Runtime(format!("Companion-image upload completed but Telegram message could not be resolved: {display}"))),
    }
}

/// What is known of a video before it is sent (`video_meta`): a field is `Some` when it was given, even as 0 or empty, as a key of
/// Python's dict is.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoMeta {
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub duration: Option<f64>,
    pub audio_codec: Option<String>,
}

impl VideoMeta {
    /// `{**probed, **given}`
    fn over(&self, probed: VideoMeta) -> VideoMeta {
        VideoMeta {
            width: self.width.or(probed.width),
            height: self.height.or(probed.height),
            duration: self.duration.or(probed.duration),
            audio_codec: self.audio_codec.clone().or(probed.audio_codec),
        }
    }

    fn complete(&self) -> bool {
        self.width.unwrap_or(0) != 0 && self.height.unwrap_or(0) != 0 && self.duration.unwrap_or(0.0) != 0.0
    }
}

/// `internal_media.probe(path)`, for a video whose size or length was not given: its facts, or why it could not be read.
pub type ProbeFn<'a> = dyn Fn(&Path) -> Result<VideoMeta, String> + Sync + 'a;

/// A local video to send with its cover.
pub struct LocalVideo<'a> {
    pub path: &'a Path,
    /// The contact sheet: the cover.
    pub thumb: &'a [u8],
    /// The caption, in HTML.
    pub caption: &'a str,
    pub supports_streaming: bool,
    pub meta: &'a VideoMeta,
    pub file_name_override: Option<&'a str>,
    /// The request id saved before the send, so a retry after a lost answer cannot post twice; a new one when `None` (or 0).
    pub message_random_id: Option<i64>,
    /// The newest message before the send; asked when `None`.
    pub baseline_message_id: Option<i64>,
    /// `(bytes acknowledged, file size)` as the video's parts are taken (`progress_callback`).
    pub progress: Option<&'a ProgressFn<'a>>,
}

const MISSING_PARTS: &str = "Telegram expired upload parts; re-uploading missing file with a fresh file id";

enum Sent {
    Id(Option<i64>),
    Recovered(Box<Message>),
}

/// `send_local_video_with_cover(client, target, video_path, thumb, …)`: upload the video once and its cover as a photo, and send the
/// message with the cover set (no second edit a client could cache the first picture of). An upload Telegram says is missing or expired
/// is uploaded once more under a new file id; another failed send is reconciled. The message is read back, and a video without its cover
/// has it attached ([`attach_local_video_cover`]).
pub async fn send_local_video_with_cover<T: TelegramApi, P: Pause, G: PartPacing>(
    api: &T,
    up: &Uploader<'_, P, G>,
    peer: i64,
    video: &LocalVideo<'_>,
    probe: &ProbeFn<'_>,
) -> Result<Message, SendError> {
    if video.thumb.is_empty() {
        return Err(SendError::Runtime("A custom video cover is required but no thumbnail bytes were supplied".into()));
    }
    up.policy.lock().await.ensure_upload_allowed(api, up.profile, video.path, up.now).await.map_err(SendError::Refused)?;
    api.channel(peer).await.map_err(SendError::Telegram)?;
    let source_name = path_name(&video.path.to_string_lossy());
    let baseline = match video.baseline_message_id {
        Some(b) => b,
        None => latest_message_id(api, peer)
            .await
            .map_err(|e| SendError::Runtime(format!("Could not establish a Telegram message checkpoint before uploading {source_name}: {}: {e}", telegram_class(&e))))?,
    };
    let meta = if video.meta.complete() {
        video.meta.clone()
    } else {
        let probed = probe(video.path).map_err(|e| SendError::Runtime(format!("Could not determine video metadata before Telegram upload: {e}")))?;
        video.meta.over(probed)
    };
    let attributes = VideoAttributes {
        duration: meta.duration.unwrap_or(0.0).round_ties_even().max(0.0) as i64,
        w: meta.width.unwrap_or(0).max(1),
        h: meta.height.unwrap_or(0).max(1),
        supports_streaming: video.supports_streaming,
        nosound: meta.audio_codec.as_deref().unwrap_or("").is_empty(),
    };
    let display = {
        let shown = py_strip(video.file_name_override.filter(|n| !n.is_empty()).unwrap_or(&source_name)).to_string();
        if shown.is_empty() {
            source_name.clone()
        } else {
            shown
        }
    };
    let upload_size = std::fs::metadata(video.path).map(|m| m.len() as i64).map_err(|e| SendError::Runtime(e.to_string()))?;
    let path_text = video.path.to_string_lossy();
    let mime = guess_mime(&path_text).or_else(|| guess_mime(&display)).filter(|m| m.to_lowercase().starts_with("video/")).unwrap_or("video/mp4");
    let caption = html::parse(video.caption);

    let mut file = upload(api, up, video.path, &display, true, video.progress).await?;
    let cover = upload_cover_photo(api, peer, video.thumb, None, up.reuse, &up.sending)
        .await
        .map_err(|e| SendError::Runtime(format!("Native video cover upload failed for {display}: {}: {e}", e.class())))?;
    let random_id = match video.message_random_id.filter(|&r| r != 0) {
        Some(r) => r as i128,
        None => match (up.random_bits)() {
            0 => 1,
            r => r as i128,
        },
    };
    if random_id <= 0 || random_id >= 1 << 63 {
        return Err(SendError::Value("A positive 63-bit Telegram message request ID is required".into()));
    }
    let random_id = random_id as i64;
    let want = Expected { file_name: &display, baseline_message_id: baseline, caption_text: &caption.text, image: false, expected_size: Some(upload_size) };
    let missing = |e: &TelegramError| is_missing_or_expired_upload(telegram_class(e), &e.to_string());
    let mut sent = Sent::Id(None);
    for attempt in 0..2 {
        let media = OutgoingMedia::Uploaded { file: &file, mime, name: &display, video: Some(attributes), cover: Some(cover) };
        let tried = retry(
            || up.sending.stage(api.send_media(peer, &media, &caption, random_id), "Waiting for Telegram to create the video message"),
            3,
            1.0,
            30.0,
            Some(&missing),
            up.sending.pause,
            &mut |s| flood(up.sending.timer, s),
        )
        .await;
        match tried {
            Ok(m) => {
                sent = Sent::Id(m.map(|m| m.id));
                break;
            }
            Err(e) if attempt == 0 && missing(&e) => {
                if let Some(status) = up.sending.status {
                    status(MISSING_PARTS, 0);
                }
                file = upload(api, up, video.path, &display, true, video.progress).await?;
            }
            Err(e) => match resolve_local_upload_message(api, peer, &want).await {
                Ok(Some(m)) => {
                    sent = Sent::Recovered(Box::new(m));
                    break;
                }
                _ => return Err(SendError::Telegram(e)),
            },
        }
    }
    let mut checked = match sent {
        Sent::Id(Some(id)) if id > baseline => api.messages(peer, &[id]).await.ok().and_then(first),
        Sent::Recovered(m) if matches_local_upload_message(&m, &want) => Some(*m),
        _ => None,
    };
    if checked.is_none() {
        checked = up.sending.stage(resolve_local_upload_message(api, peer, &want), "Locating the uploaded Telegram video").await.map_err(SendError::Resolve)?;
    }
    let Some(checked) = checked else {
        let seen = match api.history(peer, 0, 4).await {
            Ok(newest) => newest
                .iter()
                .map(|m| {
                    let name = crate::cover::message_file_name(m);
                    let size = m.document.as_ref().map(|d| d.size.to_string()).unwrap_or_else(|| "?".into());
                    format!("#{} {} {size}", m.id, py_repr_str(&name))
                })
                .collect::<Vec<_>>()
                .join("; "),
            Err(_) => "unavailable".into(),
        };
        return Err(SendError::Runtime(format!(
            "Telegram accepted the upload but the created video message could not be resolved (expected name {}, size {upload_size}, after message {baseline}; newest messages: {seen})",
            py_repr_str(&display)
        )));
    };
    let verified = up
        .sending
        .stage(api.messages(peer, &[checked.id]), "Verifying the Telegram video and its cover")
        .await
        .map_err(SendError::Telegram)?
        .into_iter()
        .flatten()
        .next();
    match verified {
        Some(v) if message_has_custom_cover(&v) => Ok(v),
        other => {
            let message = other.unwrap_or(checked);
            attach_local_video_cover(api, peer, &message, cover, &up.sending).await.map_err(SendError::Cover)
        }
    }
}

/// `verify_video_cover_message(client, target, message_id)`: the sent video, which must show its custom cover.
pub async fn verify_video_cover_message<T: TelegramApi>(api: &T, peer: i64, message_id: i64) -> Result<Message, SendError> {
    match first(api.messages(peer, &[message_id]).await.map_err(SendError::Telegram)?) {
        Some(m) if message_has_custom_cover(&m) => Ok(m),
        _ => Err(SendError::Runtime("Telegram video exists but the custom video cover was not persisted".into())),
    }
}

/// `send_existing_video_with_cover(client, target, source_message, thumb, caption, cover_upload=)`: a video Telegram has, sent again
/// with the cover (a sheet uploaded before when given). A message Telegram makes without the cover is deleted and the send fails.
#[allow(clippy::too_many_arguments)]
pub async fn send_existing_video_with_cover<T: TelegramApi, P: Pause>(
    api: &T,
    sending: &Sending<'_, P>,
    reuse: &CoverReuse,
    random_bits: &(dyn Fn() -> u64 + Sync),
    peer: i64,
    source: &Message,
    thumb: &[u8],
    caption: &str,
    cover_upload: Option<&InputFile>,
) -> Result<Message, SendError> {
    api.channel(peer).await.map_err(SendError::Telegram)?;
    send_existing_video_with_cover_to(api, sending, reuse, random_bits, peer, source, thumb, caption, cover_upload).await
}

/// `_send_existing_video_with_cover(client, target_entity, …)`: [`send_existing_video_with_cover`] to a channel already looked up.
#[allow(clippy::too_many_arguments)]
pub async fn send_existing_video_with_cover_to<T: TelegramApi, P: Pause>(
    api: &T,
    sending: &Sending<'_, P>,
    reuse: &CoverReuse,
    random_bits: &(dyn Fn() -> u64 + Sync),
    peer: i64,
    source: &Message,
    thumb: &[u8],
    caption: &str,
    cover_upload: Option<&InputFile>,
) -> Result<Message, SendError> {
    let Some(document) = &source.document else {
        return Err(SendError::Runtime("Source message has no Telegram document".into()));
    };
    let quiet = Sending { pause: sending.pause, timer: sending.timer, status: None, interval: sending.interval };
    let cover = upload_cover_photo(api, peer, thumb, cover_upload, reuse, &quiet).await.map_err(SendError::Fault)?;
    let media = OutgoingMedia::Existing { document, cover: Some(cover) };
    let caption = html::parse(caption);
    let id = retry(|| api.send_media(peer, &media, &caption, (random_bits() >> 1) as i64), 3, 1.0, 30.0, None, sending.pause, &mut |s| flood(sending.timer, s))
        .await
        .map_err(SendError::Telegram)?
        .ok_or_else(|| SendError::Runtime("Telegram did not return the sent video message".into()))?
        .id;
    let checked = match api.messages(peer, &[id]).await {
        Ok(found) => first(found),
        Err(e) => {
            let _ = api.delete(peer, &[id]).await;
            return Err(SendError::Telegram(e));
        }
    };
    match checked {
        Some(m) if message_has_custom_cover(&m) => Ok(m),
        _ => {
            let _ = api.delete(peer, &[id]).await;
            Err(SendError::Runtime("Telegram accepted the video but did not attach the custom video cover".into()))
        }
    }
}
