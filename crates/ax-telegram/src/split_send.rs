//! Sending a video too large for one Telegram file as playable parts (`engines/telegram_sender.py`, `send_split_local_video`): the
//! video cut with FFmpeg's lossless stream copy at keyframes ([`crate::split::split_video_into_playable_parts`]) into
//! `name.partNN.ext`, each part uploaded and sent as a streamable video, one after the other, and read back. A part that fails takes
//! the parts already posted with it.

use std::path::{Path, PathBuf};

use crate::cover::Sending;
use crate::html;
use crate::local_send::{path_name, SendError, Uploader, VideoMeta};
use crate::part_upload::{upload_file, PartPacing, ProgressFn, Report};
use crate::send_retry::{retry, Pause};
use crate::split::{guess_mime, SplitError, SplitVolumeSet};
use crate::{Message, OutgoingMedia, TelegramApi, VideoAttributes};

/// The tools a split upload runs: the split (FFmpeg), and the probe of each part (FFprobe), whose failure leaves the part's facts
/// unknown. Both may take long, so an implementation runs them off the async executor.
pub trait SplitTools: Sync {
    fn split(&self, source: &Path, staging: &Path, max_part_bytes: i64, logical_filename: &str) -> impl std::future::Future<Output = Result<SplitVolumeSet, SplitError>> + Send;
    fn probe(&self, part: &Path) -> impl std::future::Future<Output = Result<VideoMeta, String>> + Send;
}

/// `UploadedSplitPart`: one part on Telegram.
#[derive(Clone, Debug, PartialEq)]
pub struct UploadedSplitPart {
    pub part_index: i64,
    pub message_id: i64,
    pub logical_filename: String,
    pub telegram_filename: String,
    pub size_bytes: i64,
}

/// `SplitDeliveryResult`: every part, the first part's message, the group's id, and the whole video's name, size and type.
#[derive(Clone, Debug)]
pub struct SplitDelivery {
    pub primary_message: Message,
    pub parts: Vec<UploadedSplitPart>,
    pub group_id: String,
    pub logical_filename: String,
    pub total_size: i64,
    pub mime_type: String,
}

impl SplitDelivery {
    pub fn message_ids(&self) -> Vec<i64> {
        self.parts.iter().map(|p| p.message_id).collect()
    }
}

/// Told of each part once Telegram shows it; an error ends the upload.
pub type PartFn<'a> = dyn Fn(&UploadedSplitPart) -> Result<(), String> + Sync + 'a;

/// What a split upload is given besides the source.
pub struct SplitUpload<'a> {
    /// The caption of the first part, in HTML.
    pub caption: &'a str,
    pub file_name: Option<&'a str>,
    pub max_part_bytes: Option<i64>,
    /// A new one (32 hexadecimal digits, as `uuid4().hex`) when `None`.
    pub group_id: Option<&'a str>,
    /// Told of each part once Telegram shows it; an error ends the upload (and removes the parts posted).
    pub part_callback: Option<&'a PartFn<'a>>,
    /// `(bytes acknowledged, whole video's size)` across the parts (`progress_callback`).
    pub progress: Option<&'a ProgressFn<'a>>,
}

/// The practical MTProto ceiling of one Telegram file.
pub const MAX_VOLUME_BYTES: i64 = 1_800_000_000;

fn new_group_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let half = || {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
        h.finish()
    };
    format!("{:016x}{:016x}", half(), half())
}

fn status<P: Pause>(sending: &Sending<'_, P>, message: &str) {
    if let Some(say) = sending.status {
        say(message, 0);
    }
}

/// `send_split_local_video(client, target, video_path, …)`. Only a video above the account's safe upload limit is split; a part is at
/// most `max_part_bytes`, the safe limit, and [`MAX_VOLUME_BYTES`].
pub async fn send_split_local_video<T: TelegramApi, P: Pause, G: PartPacing, S: SplitTools>(
    api: &T,
    up: &Uploader<'_, P, G>,
    tools: &S,
    peer: i64,
    source: &Path,
    how: &SplitUpload<'_>,
) -> Result<SplitDelivery, SendError> {
    let shown = source.display().to_string();
    let total_size = match std::fs::metadata(source) {
        Ok(m) if m.is_file() && m.len() > 0 => m.len() as i64,
        _ => return Err(SendError::Runtime(format!("Split-upload source is missing or empty: {shown}"))),
    };
    let policy = up.policy.lock().await.get(api, up.profile, up.now).await;
    if total_size <= policy.safe_limit_bytes {
        return Err(SendError::Runtime("Split upload is only used when the source exceeds the configured Telegram safe upload limit".into()));
    }
    let asked = how.max_part_bytes.filter(|&b| b != 0).unwrap_or(policy.safe_limit_bytes);
    let volume_limit = asked.min(policy.safe_limit_bytes).min(MAX_VOLUME_BYTES);
    if volume_limit <= 0 {
        return Err(SendError::Runtime("Telegram upload policy has no positive per-volume size limit".into()));
    }
    let source_name = path_name(&source.to_string_lossy());
    let display = path_name(how.file_name.filter(|n| !n.is_empty()).unwrap_or(&source_name));
    if display.is_empty() || display == "." || display == ".." {
        return Err(SendError::Runtime("A safe original filename is required for split upload".into()));
    }
    api.channel(peer).await.map_err(SendError::Telegram)?;
    let group_id = how.group_id.filter(|g| !g.is_empty()).map(str::to_string).unwrap_or_else(new_group_id);
    let mut created: Vec<i64> = Vec::new();
    let outcome = deliver(api, up, tools, peer, source, how, &display, volume_limit, &mut created).await;
    match outcome {
        Ok((parts, combined_size)) => {
            let mime = guess_mime(&source_name).or_else(|| guess_mime(&display)).filter(|m| m.to_lowercase().starts_with("video/")).unwrap_or("video/mp4");
            let primary = match api.messages(peer, &[parts[0].message_id]).await {
                Ok(found) => found.into_iter().flatten().next(),
                Err(e) => {
                    let _ = api.delete(peer, &created).await;
                    return Err(SendError::Telegram(e));
                }
            };
            let Some(primary_message) = primary else {
                let _ = api.delete(peer, &created).await;
                return Err(SendError::Runtime("Telegram's first split volume disappeared before upload verification completed".into()));
            };
            Ok(SplitDelivery { primary_message, parts, group_id, logical_filename: display, total_size: combined_size, mime_type: mime.to_string() })
        }
        Err(e) => {
            if !created.is_empty() {
                let _ = api.delete(peer, &created).await;
            }
            Err(e)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn deliver<T: TelegramApi, P: Pause, G: PartPacing, S: SplitTools>(
    api: &T,
    up: &Uploader<'_, P, G>,
    tools: &S,
    peer: i64,
    source: &Path,
    how: &SplitUpload<'_>,
    display: &str,
    volume_limit: i64,
    created: &mut Vec<i64>,
) -> Result<(Vec<UploadedSplitPart>, i64), SendError> {
    let staging = tempfile::Builder::new().prefix("archive_x_split_upload_").tempdir().map_err(|e| SendError::Runtime(e.to_string()))?;
    status(&up.sending, "Splitting video into playable parts (FFmpeg lossless copy)…");
    let split = tools.split(source, staging.path(), volume_limit, display).await.map_err(SendError::Split)?;
    let caption = html::parse(how.caption);
    let part_count = split.volumes.len() as i64;
    let mut parts: Vec<UploadedSplitPart> = Vec::new();
    let mut sent_bytes = 0;
    for volume in &split.volumes {
        let telegram_filename = ax_core::split_names::playable_part_name(display, volume.index);
        status(&up.sending, &format!("Uploading part {}/{part_count}: {telegram_filename}", volume.index));
        let meta = tools.probe(&volume.path).await.unwrap_or_default();
        let attributes = VideoAttributes {
            duration: meta.duration.unwrap_or(0.0).round_ties_even().max(0.0) as i64,
            w: meta.width.unwrap_or(0).max(1),
            h: meta.height.unwrap_or(0).max(1),
            supports_streaming: true,
            nosound: meta.audio_codec.as_deref().unwrap_or("").is_empty(),
        };
        // `part_progress`: the whole video's bytes, the parts before this one counted in.
        let (base, combined) = (sent_bytes, split.total_size);
        let part_progress = move |part_sent: i64, _part_total: i64| {
            if let Some(progress) = how.progress {
                progress(combined.min(base + part_sent), combined);
            }
        };
        let report = Report { progress: how.progress.map(|_| &part_progress as &ProgressFn<'_>), status: up.sending.status };
        let volume_path: PathBuf = volume.path.clone();
        let file = upload_file(api, up.pacing, up.ledger, up.now, || (up.random_bits)(), up.sending.pause, &volume_path, Some(&telegram_filename), &report)
            .await
            .map_err(SendError::Upload)?;
        let mime = guess_mime(&telegram_filename).filter(|m| m.to_lowercase().starts_with("video/")).unwrap_or("video/mp4");
        let media = OutgoingMedia::Uploaded { file: &file, mime, name: &telegram_filename, video: Some(attributes), cover: None };
        let random_id = match (up.random_bits)() {
            0 => 1,
            r => r as i64,
        };
        let text = if volume.index == 1 { caption.clone() } else { html::Caption::default() };
        let answer = retry(|| api.send_media(peer, &media, &text, random_id), 3, 1.0, 30.0, None, up.sending.pause, &mut |s| {
            up.sending.timer.lock().unwrap_or_else(|p| p.into_inner()).flood(s as f64)
        })
        .await
        .map_err(SendError::Telegram)?;
        let mut sent = answer.filter(|m| m.id != 0 && message_file_name_raw(m) == telegram_filename);
        if sent.is_none() {
            let recent = api.history(peer, 0, (part_count + 5).min(20) as usize).await.map_err(SendError::Telegram)?;
            sent = recent.into_iter().find(|m| message_file_name_raw(m) == telegram_filename);
        }
        let Some(sent) = sent.filter(|m| m.id != 0) else {
            return Err(SendError::Runtime(format!("Telegram accepted {telegram_filename}, but its message ID could not be resolved")));
        };
        created.push(sent.id);
        let checked = api.messages(peer, &[sent.id]).await.map_err(SendError::Telegram)?.into_iter().flatten().next();
        let (actual_name, actual_size) = checked.as_ref().map(|m| (message_file_name_raw(m), m.document.as_ref().map_or(0, |d| d.size))).unwrap_or_default();
        if actual_name != telegram_filename || actual_size != volume.size {
            return Err(SendError::Runtime(format!(
                "Telegram volume verification failed for {telegram_filename}: name={}, size={actual_size}, expected_size={}",
                ax_config::pyfmt::py_repr_str(&actual_name),
                volume.size
            )));
        }
        let part = UploadedSplitPart {
            part_index: volume.index,
            message_id: checked.map_or(sent.id, |m| m.id),
            logical_filename: display.to_string(),
            telegram_filename,
            size_bytes: volume.size,
        };
        sent_bytes += volume.size;
        if let Some(callback) = how.part_callback {
            callback(&part).map_err(SendError::Runtime)?;
        }
        parts.push(part);
    }
    if sent_bytes != split.total_size || parts.len() as i64 != part_count {
        return Err(SendError::Runtime("Split upload completed with an inconsistent part count or byte total".into()));
    }
    Ok((parts, split.total_size))
}

/// `str(message.file.name or "")`: the document's name as Telegram has it.
fn message_file_name_raw(m: &Message) -> String {
    m.document.as_ref().map(|d| d.name.clone()).unwrap_or_default()
}
