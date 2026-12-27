//! Telegram for the Rust backend (migration plan, Phase 0.2 and Phase 4).
//!
//! Every Telegram call the backend makes goes through [`TelegramApi`]. Two things implement it:
//! - the real client chosen in the Telegram spike (D2), not written yet;
//! - [`fake::FakeTelegram`], a whole Telegram in memory, so uploads, transfers and streams can be tested without an account.
//!
//! The trait has the calls Archive X makes through Telethon today, and nothing else. A call answers what Telegram answers, or one of
//! Telegram's errors ([`TelegramError`]). A FloodWait is returned to the caller and never waited out here: the governor is the only
//! place that decides how long to wait (lesson of `governed_client.py`).

pub mod caption;
pub mod channel_cleanup;
pub mod channels;
pub mod cover;
pub mod delivery_assets;
pub mod delivery_pipeline;
pub mod duplicate_finder;
pub mod duplicate_scan;
pub mod fake;
pub mod html;
pub mod limits;
pub mod local_convert;
pub mod local_prepare;
pub mod local_scan;
pub mod local_send;
pub mod local_upload;
pub mod local_videos;
pub mod manager_console;
pub mod manager_login;
pub mod manager_progress;
pub mod media_manager;
pub mod media_names;
pub mod media_range;
pub mod move_cleanup;
pub mod mover_scan;
pub mod mp4_index;
pub mod optimize;
pub mod organizer;
pub mod organizer_run;
pub mod part_upload;
pub mod photo_upload;
pub mod range;
pub mod range_bridge;
pub mod range_cache;
pub mod router_convert;
pub mod router_delivery;
pub mod router_main;
pub mod router_native;
pub mod router_prepare;
pub mod router_verify;
pub mod runner_host;
pub mod runner_loop;
pub mod safe_move;
pub mod send_copy;
pub mod send_retry;
pub mod send_settings;
pub mod send_video;
pub mod smart_auto;
pub mod smart_router;
pub mod smart_thumbnail;
pub mod snapshot_frames;
pub mod snapshot_tools;
pub mod source_download;
pub mod split;
pub mod split_send;
pub mod thumbnail_capture;
pub mod thumbnail_entry;
pub mod transfer;
pub mod transfer_candidates;
pub mod transfer_copy;
pub mod transfer_dedupe;
pub mod transfer_destination;
pub mod transfer_finish;
pub mod transfer_job;
pub mod transfer_manager;
pub mod transfer_post;
pub mod transfer_prefetch;
pub mod transfer_preparation;
pub mod transfer_prepare;
pub mod transfer_rules;
pub mod transfer_run;
pub mod transfer_scan;
pub mod transfer_setup;
pub mod transfer_verified;
pub mod transport;
pub mod uploader;
pub mod vertical_archiver;
pub mod vertical_mover;

use std::fmt;
use std::future::Future;

/// 1 KiB: a precise `upload.getFile` offset and limit are whole KiB.
pub const ONE_KIB: i64 = 1024;
/// 1 MiB: the most one precise `upload.getFile` returns, and the boundary none may cross.
pub const ONE_MIB: i64 = 1024 * 1024;
/// The most messages one history call returns.
pub const HISTORY_PAGE: usize = 100;

const CHANNEL_MARK: i64 = 1_000_000_000_000;

/// The marked id (`-100…`) of a channel, given either form. An id that is already negative is kept.
pub fn marked(channel_id: i64) -> i64 {
    if channel_id < 0 {
        channel_id
    } else {
        -(CHANNEL_MARK + channel_id)
    }
}

/// The bare id of a channel (what Telegram's `Channel.id` carries), given either form.
pub fn bare(channel_id: i64) -> i64 {
    if channel_id < -CHANNEL_MARK {
        -channel_id - CHANNEL_MARK
    } else {
        channel_id.abs()
    }
}

/// Whether `upload.getFile` with `precise=True` accepts this range: the offset a whole number of KiB, the limit 1 KiB to 1 MiB in whole
/// KiB, and the range inside one MiB. The same rule as `_assert_precise_request` in `core/aligned_telegram_range.py`, and the error
/// Telegram answers when it is broken.
pub fn check_precise(offset: i64, limit: i64) -> Result<()> {
    if offset < 0 || offset % ONE_KIB != 0 {
        return Err(TelegramError::OffsetInvalid);
    }
    if limit <= 0 || limit > ONE_MIB || limit % ONE_KIB != 0 || offset / ONE_MIB != (offset + limit - 1) / ONE_MIB {
        return Err(TelegramError::LimitInvalid);
    }
    Ok(())
}

/// The signed-in account.
#[derive(Clone, Debug, PartialEq)]
pub struct Me {
    pub id: i64,
    pub username: String,
    /// A Telegram Premium account (larger uploads, more parallel reads).
    pub premium: bool,
}

/// A channel, by its bare id.
#[derive(Clone, Debug, PartialEq)]
pub struct Channel {
    pub id: i64,
    pub title: String,
}

/// What a video document says about its picture.
#[derive(Clone, Debug, PartialEq)]
pub struct Video {
    pub w: i64,
    pub h: i64,
    pub duration: f64,
}

/// A file on Telegram. `file_reference` changes from time to time: a read with an old one is refused ([`TelegramError::FileReferenceExpired`])
/// and reading the message again gives the new one.
#[derive(Clone, Debug, PartialEq)]
pub struct Document {
    pub id: i64,
    pub access_hash: i64,
    pub file_reference: Vec<u8>,
    pub name: String,
    pub mime: String,
    pub size: i64,
    pub video: Option<Video>,
    /// The photo id of the video's custom cover (`MessageMediaDocument.video_cover`), when it has one.
    pub cover: Option<i64>,
}

impl Document {
    /// Where to read this document's bytes from.
    pub fn location(&self) -> FileLocation {
        FileLocation { id: self.id, access_hash: self.access_hash, file_reference: self.file_reference.clone() }
    }
}

/// A message in a channel. `peer` is the channel's marked id; `forwarded_from` the marked id of the channel it was forwarded from.
#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub id: i64,
    pub peer: i64,
    pub text: String,
    pub date: String,
    pub document: Option<Document>,
    /// The photo's Telegram id, when the message is a photo (the fake has none).
    pub photo: Option<i64>,
    pub forwarded_from: Option<i64>,
}

/// `InputDocumentFileLocation`: what `upload.getFile` reads.
#[derive(Clone, Debug, PartialEq)]
pub struct FileLocation {
    pub id: i64,
    pub access_hash: i64,
    pub file_reference: Vec<u8>,
}

/// A file uploaded in parts, for the request that uses it (`InputFile` with its MD5 for a file of up to 10 MiB, `InputFileBig` above).
#[derive(Clone, Debug, PartialEq)]
pub struct InputFile {
    pub id: i64,
    pub parts: i64,
    pub name: String,
    /// The file's MD5 (hex) for a small file; `None` for a big one.
    pub md5: Option<String>,
}

impl InputFile {
    pub fn big(&self) -> bool {
        self.md5.is_none()
    }
}

/// The video attributes a sent document carries (`DocumentAttributeVideo`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoAttributes {
    pub duration: i64,
    pub w: i64,
    pub h: i64,
    pub supports_streaming: bool,
    pub nosound: bool,
}

/// What `messages.sendMedia` posts.
#[derive(Clone, Copy, Debug)]
pub enum OutgoingMedia<'a> {
    /// A file uploaded in parts (`InputMediaUploadedDocument`), with its type, its file name and, for a video, its attributes and cover
    /// (a photo id).
    Uploaded { file: &'a InputFile, mime: &'a str, name: &'a str, video: Option<VideoAttributes>, cover: Option<i64> },
    /// A document Telegram already has (`InputMediaDocument`), with a cover. Python sends it through `send_file`.
    Existing { document: &'a Document, cover: Option<i64> },
}

/// A file to send. The real client reads its bytes from `path`; the fake only needs the name, size and type.
#[derive(Clone, Debug, PartialEq)]
pub struct Upload {
    pub name: String,
    pub size: i64,
    pub mime: String,
    pub video: Option<Video>,
}

/// Telegram's answers that are not a result. The names are Telegram's (`FLOOD_WAIT_X`, `FILE_REFERENCE_EXPIRED`, …).
#[derive(Clone, Debug, PartialEq)]
pub enum TelegramError {
    /// Telegram asks the caller to wait this long before the next request of this kind.
    FloodWait {
        seconds: u32,
    },
    FileReferenceExpired,
    OffsetInvalid,
    LimitInvalid,
    MessageIdInvalid,
    MessageNotModified,
    ChannelInvalid,
    ChannelPrivate,
    /// The session was signed out (or never signed in).
    AuthKeyUnregistered,
    MediaEmpty,
    /// The connection failed; what failed is in the text.
    Connection(String),
    /// No answer came in time (Python's `TimeoutError`).
    Timeout,
    /// Another of Telegram's refusals, by its name (`FILE_PARTS_INVALID`, `MEDIA_INVALID`, `PHOTO_INVALID`, …).
    Rpc(String),
    /// No such channel or user is known to this account.
    NotFound(String),
}

impl TelegramError {
    /// A short name for the error, the same as the fake Telegram's cases use.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::FloodWait { .. } => "flood_wait",
            Self::FileReferenceExpired => "file_reference_expired",
            Self::OffsetInvalid => "offset_invalid",
            Self::LimitInvalid => "limit_invalid",
            Self::MessageIdInvalid => "message_id_invalid",
            Self::MessageNotModified => "message_not_modified",
            Self::ChannelInvalid => "channel_invalid",
            Self::ChannelPrivate => "channel_private",
            Self::AuthKeyUnregistered => "auth_key_unregistered",
            Self::MediaEmpty => "media_empty",
            Self::Connection(_) => "connection",
            Self::Timeout => "timeout",
            Self::Rpc(_) => "rpc",
            Self::NotFound(_) => "not_found",
        }
    }
}

impl fmt::Display for TelegramError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FloodWait { seconds } => write!(f, "Telegram asked to wait {seconds} s (FLOOD_WAIT)"),
            Self::Connection(what) => write!(f, "Connection to Telegram failed: {what}"),
            Self::NotFound(what) => write!(f, "Not found on Telegram: {what}"),
            Self::Timeout => write!(f, "Telegram did not answer in time"),
            Self::Rpc(name) => write!(f, "Telegram refused the request ({name})"),
            other => write!(f, "Telegram refused the request ({})", other.kind().to_uppercase()),
        }
    }
}

impl std::error::Error for TelegramError {}

pub type Result<T> = std::result::Result<T, TelegramError>;

/// The Telegram calls Archive X makes. A channel may be given by its marked or its bare id.
pub trait TelegramApi: Send + Sync {
    /// The signed-in account (`get_me`).
    fn me(&self) -> impl Future<Output = Result<Me>> + Send;

    /// A channel this account can see (`get_entity`).
    fn channel(&self, peer: i64) -> impl Future<Output = Result<Channel>> + Send;

    /// Messages by id, in the order asked; `None` where there is no such message (`get_messages(ids=…)`).
    fn messages(&self, peer: i64, ids: &[i64]) -> impl Future<Output = Result<Vec<Option<Message>>>> + Send;

    /// A page of history, newest first: the messages older than `offset_id` (all when it is 0), at most `limit` and at most
    /// [`HISTORY_PAGE`] (`messages.getHistory`).
    fn history(&self, peer: i64, offset_id: i64, limit: usize) -> impl Future<Output = Result<Vec<Message>>> + Send;

    /// Post a file with a caption (`send_file`).
    fn send_file(&self, peer: i64, upload: &Upload, caption: &str) -> impl Future<Output = Result<Message>> + Send;

    /// Change a message's text or caption (`edit_message`). The same text is refused ([`TelegramError::MessageNotModified`]).
    fn edit_text(&self, peer: i64, id: i64, text: &str) -> impl Future<Output = Result<Message>> + Send;

    /// Forward messages from one channel to another, in the order given; `None` for an id the source does not have
    /// (`forward_messages`).
    fn forward(&self, to: i64, from: i64, ids: &[i64]) -> impl Future<Output = Result<Vec<Option<Message>>>> + Send;

    /// Delete messages; answers how many there were (`delete_messages`).
    fn delete(&self, peer: i64, ids: &[i64]) -> impl Future<Output = Result<usize>> + Send;

    /// A precise byte range of a document (`upload.getFile` with `precise=True`; see [`check_precise`]). Past the end of the file the
    /// answer is shorter, or empty.
    fn get_file(&self, location: &FileLocation, offset: i64, limit: i64) -> impl Future<Output = Result<Vec<u8>>> + Send;

    /// One part of a file of up to 10 MiB being uploaded (`upload.saveFilePart`); `true` when Telegram took it. A client that does not
    /// upload need not answer it.
    fn save_file_part(&self, file_id: i64, part: i64, bytes: &[u8]) -> impl Future<Output = Result<bool>> + Send {
        let _ = (file_id, part, bytes);
        std::future::ready(Err(TelegramError::NotFound("upload.saveFilePart".into())))
    }

    /// Post media with a caption (`messages.sendMedia`; the caption's text and entities, see [`html::parse`]). `random_id` makes the
    /// request safe to send again: a `random_id` used before is refused (`RANDOM_ID_DUPLICATE`). Answers the new message when
    /// Telegram's answer carries it (`UpdateMessageID` and `UpdateNewChannelMessage`).
    fn send_media(&self, peer: i64, media: &OutgoingMedia<'_>, caption: &html::Caption, random_id: i64) -> impl Future<Output = Result<Option<Message>>> + Send {
        let _ = (peer, media, caption, random_id);
        std::future::ready(Err(TelegramError::NotFound("messages.sendMedia".into())))
    }

    /// Upload bytes held in memory, in 512 KiB parts (Telethon's `upload_file`, used for covers).
    fn upload_bytes(&self, name: &str, bytes: &[u8]) -> impl Future<Output = Result<InputFile>> + Send {
        let _ = (name, bytes);
        std::future::ready(Err(TelegramError::NotFound("upload_file".into())))
    }

    /// Send bytes held in memory as a document of this name (Telethon's `send_file` of an `io.BytesIO`: uploaded, then sent; its type
    /// from the name).
    fn send_document(&self, peer: i64, name: &str, bytes: &[u8], caption: &str) -> impl Future<Output = Result<Message>> + Send {
        let _ = (peer, name, bytes, caption);
        std::future::ready(Err(TelegramError::NotFound("send_file".into())))
    }

    /// Make an uploaded file a photo of this account (`messages.uploadMedia` with `InputMediaUploadedPhoto`); answers the photo's id.
    fn upload_photo(&self, peer: i64, file: &InputFile) -> impl Future<Output = Result<i64>> + Send {
        let _ = (peer, file);
        std::future::ready(Err(TelegramError::NotFound("messages.uploadMedia".into())))
    }

    /// Give a video message a custom cover, keeping its document (`messages.editMessage` with `InputMediaDocument(video_cover=…)`).
    /// The same cover again is refused ([`TelegramError::MessageNotModified`]).
    fn edit_cover(&self, peer: i64, id: i64, document: &Document, cover: i64) -> impl Future<Output = Result<Message>> + Send {
        let _ = (peer, id, document, cover);
        std::future::ready(Err(TelegramError::NotFound("messages.editMessage".into())))
    }

    /// One part of a larger file (`upload.saveBigFilePart`), which also says how many parts the file has.
    fn save_big_file_part(&self, file_id: i64, part: i64, total_parts: i64, bytes: &[u8]) -> impl Future<Output = Result<bool>> + Send {
        let _ = (file_id, part, total_parts, bytes);
        std::future::ready(Err(TelegramError::NotFound("upload.saveBigFilePart".into())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_ids_in_either_form() {
        assert_eq!(marked(1000000001), -1001000000001);
        assert_eq!(marked(-1001000000001), -1001000000001);
        assert_eq!(bare(-1001000000001), 1000000001);
        assert_eq!(bare(1000000001), 1000000001);
        assert_eq!(bare(-1009), 1009);
    }

    #[test]
    fn precise_ranges() {
        assert_eq!(check_precise(0, ONE_MIB), Ok(()));
        assert_eq!(check_precise(ONE_MIB - ONE_KIB, ONE_KIB), Ok(()));
        assert_eq!(check_precise(512, ONE_KIB), Err(TelegramError::OffsetInvalid));
        assert_eq!(check_precise(-ONE_KIB, ONE_KIB), Err(TelegramError::OffsetInvalid));
        assert_eq!(check_precise(ONE_MIB - ONE_KIB, 2 * ONE_KIB), Err(TelegramError::LimitInvalid));
        assert_eq!(check_precise(0, 1000), Err(TelegramError::LimitInvalid));
        assert_eq!(check_precise(0, 0), Err(TelegramError::LimitInvalid));
        assert_eq!(check_precise(0, 2 * ONE_MIB), Err(TelegramError::LimitInvalid));
    }

    #[test]
    fn errors_read_as_telegram_names_them() {
        assert_eq!(TelegramError::FloodWait { seconds: 30 }.to_string(), "Telegram asked to wait 30 s (FLOOD_WAIT)");
        assert_eq!(TelegramError::FileReferenceExpired.to_string(), "Telegram refused the request (FILE_REFERENCE_EXPIRED)");
    }
}
