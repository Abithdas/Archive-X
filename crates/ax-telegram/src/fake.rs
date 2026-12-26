//! A fake Telegram: one world of channels, messages and documents in memory, behind [`TelegramApi`].
//!
//! It is the Rust half of the fake. The Python half (`tools/tests/fake_telegram.py`) reads the same world and gives the same answers:
//! `tools/parity/gen_fake_telegram_vectors.py` records them from Python and `tests/fake.rs` replays them here. See the Python file
//! for the world's JSON form. In short, as Telegram does:
//! - a document's bytes are computed ([`byte_at`]), so a 4 GB file costs nothing to hold;
//! - `get_file` takes precise ranges only ([`check_precise`]) and checks the access hash and the current file reference;
//! - a file reference expires after `reference_lifetime` reads (0: never), or by a fault; reading the message again gives the new one;
//! - history comes newest first, older than `offset_id`, at most 100 a page;
//! - a fault is raised on the `call`-th call of its method, counting from 1 and counting failed calls too, or with `part`, on the
//!   `call`-th call for that part of an upload. It is never retried here;
//! - an upload's parts are kept by file id ([`FakeTelegram::uploaded`]).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, MutexGuard};

use serde_json::Value;

use crate::html::Caption;
use crate::{bare, check_precise, marked, Channel, Document, FileLocation, InputFile, Me, Message, OutgoingMedia, Result, TelegramApi, TelegramError, Upload, Video, HISTORY_PAGE};

/// The access hash of every fake document.
pub const ACCESS_HASH: i64 = 0x5EED;
/// The id of the first document the fake creates, unless the world already has higher ones.
pub const FIRST_DOCUMENT_ID: i64 = 90000;
/// The faults that are not errors: `refused` (a part answered false), `unpersisted` (an edit answered, not kept), and of `send_media`
/// `lost` (posted, then the answer lost), `no_id` (posted, no id answered), `phantom` (nothing posted, no id answered), `uncovered`
/// (posted without its cover).
const SOFT_FAULTS: [&str; 6] = ["refused", "unpersisted", "lost", "no_id", "phantom", "uncovered"];

/// The file id of the first file the fake's `upload_bytes` makes.
pub const FIRST_UPLOAD_ID: i64 = 700000;
/// The id of the first photo the fake makes of an upload.
pub const FIRST_PHOTO_ID: i64 = 800000;
const DEFAULT_DATE: &str = "2026-01-01T00:00:00+00:00";
const SENT_DATE: &str = "2026-01-02T00:00:00+00:00";

/// The byte at `offset` of document `document_id` (the same function as `byte_at` in `fake_telegram.py`).
pub fn byte_at(document_id: i64, offset: i64) -> u8 {
    let (d, o) = (document_id as u64, offset as u64);
    (d.wrapping_mul(131).wrapping_add(o.wrapping_mul(7)).wrapping_add((o >> 10).wrapping_mul(13)) & 0xFF) as u8
}

/// `length` bytes of document `document_id` from `offset`.
pub fn document_bytes(document_id: i64, offset: i64, length: i64) -> Vec<u8> {
    (offset..offset + length.max(0)).map(|i| byte_at(document_id, i)).collect()
}

#[derive(Clone, Debug)]
struct StoredDocument {
    name: String,
    mime: String,
    size: i64,
    video: Option<Video>,
    generation: u64,
    reads: u64,
}

#[derive(Clone, Debug)]
struct StoredMessage {
    id: i64,
    peer: i64,
    date: String,
    text: String,
    document: Option<i64>,
    forwarded_from: Option<i64>,
    /// The photo id of the video's custom cover.
    cover: Option<i64>,
}

#[derive(Debug)]
struct StoredChannel {
    title: String,
    messages: BTreeMap<i64, StoredMessage>,
    next_id: i64,
}

#[derive(Clone, Debug)]
struct Fault {
    method: String,
    call: u64,
    error: String,
    seconds: u32,
    document: i64,
    part: Option<i64>,
}

/// `progress_shape` of the fake's Python twin: the bytes each upload report adds (sorted), every report's total, and the
/// last report. Parts are taken concurrently, so their order, and so each running total, is the scheduler's; what each
/// report adds, against which total, and where it ends are the upload's. A count that falls is an upload begun again,
/// whose first report adds what it says from nothing.
pub fn progress_shape(reports: &[(i64, i64)]) -> serde_json::Value {
    let mut before = 0;
    let mut steps: Vec<i64> = reports
        .iter()
        .map(|(sent, _)| {
            if *sent < before {
                before = 0;
            }
            let step = sent - before;
            before = *sent;
            step
        })
        .collect();
    steps.sort_unstable();
    let totals: Vec<i64> = reports.iter().map(|(_, total)| *total).collect();
    serde_json::json!({"steps": steps, "totals": totals, "last": reports.last().map(|(s, t)| vec![*s, *t])})
}

/// A file being uploaded: whether it goes as a big file, the total its parts gave (big files only), and each part's bytes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Uploaded {
    pub big: bool,
    pub total_parts: Option<i64>,
    pub parts: BTreeMap<i64, Vec<u8>>,
}

#[derive(Debug)]
struct World {
    me: (i64, String, bool, bool),
    reference_lifetime: u64,
    faults: Vec<Fault>,
    channels: HashMap<i64, StoredChannel>,
    documents: HashMap<i64, StoredDocument>,
    next_document: i64,
    calls: BTreeMap<String, u64>,
    part_calls: BTreeMap<(String, i64), u64>,
    log: Vec<(String, Option<i64>)>,
    reads: Vec<(i64, i64, i64)>,
    uploads: BTreeMap<i64, Uploaded>,
    next_upload: i64,
    photos: std::collections::BTreeSet<i64>,
    next_photo: i64,
    /// `(peer, random_id)` of each message `send_media` posted.
    random_ids: std::collections::BTreeSet<(i64, i64)>,
    sent: Vec<Value>,
}

/// The fake Telegram. Every call is counted ([`FakeTelegram::calls`]) and logged with its channel ([`FakeTelegram::log`]).
#[derive(Debug)]
pub struct FakeTelegram {
    world: Mutex<World>,
}

fn int(v: &Value, key: &str) -> i64 {
    match &v[key] {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(0),
        _ => 0,
    }
}

fn text(v: &Value, key: &str) -> String {
    match &v[key] {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Python's `str(x or default)`: a missing, empty or null value gives the default.
fn text_or(v: &Value, key: &str, default: &str) -> String {
    let t = text(v, key);
    if t.is_empty() {
        default.to_string()
    } else {
        t
    }
}

fn video(v: &Value) -> Option<Video> {
    match v {
        Value::Object(m) if !m.is_empty() => Some(Video { w: int(v, "w"), h: int(v, "h"), duration: v["duration"].as_f64().unwrap_or(0.0) }),
        _ => None,
    }
}

impl World {
    fn reference(&self, document_id: i64) -> Vec<u8> {
        format!("ref-{document_id}-{}", self.documents[&document_id].generation).into_bytes()
    }

    fn enter(&mut self, method: &str, peer: Option<i64>) -> Result<()> {
        self.enter_part(method, peer, None).map(|_| ())
    }

    /// [`World::enter_part`] for a call that is not about a part.
    fn enter_soft(&mut self, method: &str, peer: Option<i64>) -> Result<Option<String>> {
        self.enter_part(method, peer, None)
    }

    /// [`World::enter`] for a call about one part of an upload: a fault with `part` counts that part's calls. A fault that is not an
    /// error (`"refused"`: the call answers false; `"unpersisted"`: an edit is answered but not kept) is returned by its name.
    fn enter_part(&mut self, method: &str, peer: Option<i64>, part: Option<i64>) -> Result<Option<String>> {
        let n = {
            let count = self.calls.entry(method.to_string()).or_insert(0);
            *count += 1;
            *count
        };
        let n_part = part.map(|p| {
            let count = self.part_calls.entry((method.to_string(), p)).or_insert(0);
            *count += 1;
            *count
        });
        self.log.push((method.to_string(), peer));
        let hit = |f: &&Fault| f.method == method && if f.part.is_some() { f.part == part && Some(f.call) == n_part } else { f.call == n };
        let Some(fault) = self.faults.iter().find(hit).cloned() else {
            return Ok(None);
        };
        if SOFT_FAULTS.contains(&fault.error.as_str()) {
            return Ok(Some(fault.error));
        }
        Err(match fault.error.as_str() {
            "flood_wait" => TelegramError::FloodWait { seconds: fault.seconds },
            "file_reference_expired" => {
                if let Some(d) = self.documents.get_mut(&fault.document) {
                    d.generation += 1;
                    d.reads = 0;
                }
                TelegramError::FileReferenceExpired
            }
            "channel_private" => TelegramError::ChannelPrivate,
            "connection" => TelegramError::Connection("Connection to Telegram failed".into()),
            "timeout" => TelegramError::Timeout,
            "file_parts_invalid" => TelegramError::Rpc("FILE_PARTS_INVALID".into()),
            "file_part_missing" => TelegramError::Rpc("FILE_PART_0_MISSING".into()),
            "random_id_duplicate" => TelegramError::Rpc("RANDOM_ID_DUPLICATE".into()),
            "message_not_modified" => TelegramError::MessageNotModified,
            other => panic!("unknown fault {other:?}"),
        })
    }

    /// Count and log the call (with its scripted fault), then find the channel.
    fn channel(&mut self, method: &str, peer: i64) -> Result<i64> {
        let peer = marked(peer);
        self.enter(method, Some(peer))?;
        self.lookup(peer)
    }

    fn lookup(&self, peer: i64) -> Result<i64> {
        if self.channels.contains_key(&peer) {
            Ok(peer)
        } else {
            Err(TelegramError::ChannelInvalid)
        }
    }

    fn document(&self, id: i64, cover: Option<i64>) -> Document {
        let d = &self.documents[&id];
        Document { id, access_hash: ACCESS_HASH, file_reference: self.reference(id), name: d.name.clone(), mime: d.mime.clone(), size: d.size, video: d.video.clone(), cover }
    }

    fn message(&self, m: &StoredMessage) -> Message {
        Message {
            id: m.id,
            peer: m.peer,
            text: m.text.clone(),
            date: m.date.clone(),
            document: m.document.map(|id| self.document(id, m.cover)),
            photo: None,
            forwarded_from: m.forwarded_from,
        }
    }

    fn post(&mut self, peer: i64, mut stored: StoredMessage) -> Message {
        let ch = self.channels.get_mut(&peer).expect("looked up");
        stored.id = ch.next_id;
        stored.peer = peer;
        ch.next_id += 1;
        ch.messages.insert(stored.id, stored.clone());
        self.message(&stored)
    }
}

impl FakeTelegram {
    /// A fake Telegram over `world` (the JSON form described in `fake_telegram.py`).
    pub fn new(world: &Value) -> Self {
        let me = &world["me"];
        let me = if me.is_object() {
            (
                int(me, "id"),
                text(me, "username"),
                me.get("authorized").and_then(Value::as_bool).unwrap_or(true),
                me.get("premium").and_then(Value::as_bool).unwrap_or(false),
            )
        } else {
            (777, "archive_test".to_string(), true, false)
        };
        let mut documents = HashMap::new();
        let mut channels = HashMap::new();
        for ch in world["channels"].as_array().into_iter().flatten() {
            let peer = marked(int(ch, "id"));
            let mut messages = BTreeMap::new();
            for m in ch["messages"].as_array().into_iter().flatten() {
                let doc = &m["document"];
                let document = if doc.is_null() {
                    None
                } else {
                    let id = int(doc, "id");
                    documents.entry(id).or_insert_with(|| StoredDocument {
                        name: text(doc, "name"),
                        mime: text_or(doc, "mime", "application/octet-stream"),
                        size: int(doc, "size"),
                        video: video(&doc["video"]),
                        generation: 0,
                        reads: 0,
                    });
                    Some(id)
                };
                let id = int(m, "id");
                let forwarded_from = m["forwarded_from"].as_i64().map(marked);
                messages.insert(
                    id,
                    StoredMessage { id, peer, date: text_or(m, "date", DEFAULT_DATE), text: text(m, "text"), document, forwarded_from, cover: m["cover"].as_i64() },
                );
            }
            let next_id = messages.keys().next_back().copied().unwrap_or(0) + 1;
            channels.insert(peer, StoredChannel { title: text(ch, "title"), messages, next_id });
        }
        let faults = world["faults"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|f| Fault {
                method: text(f, "method"),
                call: int(f, "call").max(0) as u64,
                error: text(f, "error"),
                seconds: int(f, "seconds").max(0) as u32,
                document: int(f, "document"),
                part: f["part"].as_i64(),
            })
            .collect();
        let top = documents.keys().max().copied().unwrap_or(FIRST_DOCUMENT_ID - 1);
        let world = World {
            me,
            reference_lifetime: int(world, "reference_lifetime").max(0) as u64,
            faults,
            channels,
            documents,
            next_document: (top + 1).max(FIRST_DOCUMENT_ID),
            calls: BTreeMap::new(),
            part_calls: BTreeMap::new(),
            log: Vec::new(),
            reads: Vec::new(),
            uploads: BTreeMap::new(),
            next_upload: FIRST_UPLOAD_ID,
            photos: Default::default(),
            next_photo: FIRST_PHOTO_ID,
            random_ids: Default::default(),
            sent: Vec::new(),
        };
        Self { world: Mutex::new(world) }
    }

    fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// What each `send_media` Telegram took asked for (name, type, video attributes, cover, text, `random_id`, file id and parts).
    pub fn sent(&self) -> Vec<Value> {
        self.world().sent.clone()
    }

    /// How many times each method was called, failed calls included.
    pub fn calls(&self) -> BTreeMap<String, u64> {
        self.world().calls.clone()
    }

    /// Forget the calls counted so far (`fake.calls.clear()`): a scripted fault counts its method's calls from here.
    pub fn reset_calls(&self) {
        self.world().calls.clear();
    }

    /// Every call in order, with the marked channel id it was for.
    pub fn log(&self) -> Vec<(String, Option<i64>)> {
        self.world().log.clone()
    }

    /// Every `get_file` in order as (document id, offset, limit), refused ones included.
    pub fn reads(&self) -> Vec<(i64, i64, i64)> {
        self.world().reads.clone()
    }

    /// What a channel holds now, oldest first: (message id, document id, the channel it was forwarded from). Not a call: nothing is
    /// counted or logged. Empty for a channel the world does not have.
    pub fn held(&self, peer: i64) -> Vec<(i64, Option<i64>, Option<i64>)> {
        let w = self.world();
        w.channels.get(&peer).map(|ch| ch.messages.values().map(|m| (m.id, m.document, m.forwarded_from)).collect()).unwrap_or_default()
    }

    /// The parts uploaded under `file_id` so far.
    pub fn uploaded(&self, file_id: i64) -> Option<Uploaded> {
        self.world().uploads.get(&file_id).cloned()
    }

    /// How many times each part of an upload was sent, by method and part.
    pub fn part_calls(&self) -> BTreeMap<(String, i64), u64> {
        self.world().part_calls.clone()
    }

    /// The file ids of every upload, in order.
    pub fn uploads(&self) -> Vec<i64> {
        self.world().uploads.keys().copied().collect()
    }

    /// The file reference a document has now.
    pub fn reference(&self, document_id: i64) -> Option<Vec<u8>> {
        let w = self.world();
        w.documents.contains_key(&document_id).then(|| w.reference(document_id))
    }
}

impl TelegramApi for FakeTelegram {
    async fn me(&self) -> Result<Me> {
        let mut w = self.world();
        w.enter("get_me", None)?;
        let (id, username, authorized, premium) = w.me.clone();
        if !authorized {
            return Err(TelegramError::AuthKeyUnregistered);
        }
        Ok(Me { id, username, premium })
    }

    async fn channel(&self, peer: i64) -> Result<Channel> {
        let peer = marked(peer);
        let mut w = self.world();
        w.enter("get_entity", Some(peer))?;
        match w.channels.get(&peer) {
            Some(ch) => Ok(Channel { id: bare(peer), title: ch.title.clone() }),
            None => Err(TelegramError::NotFound(format!("PeerChannel(channel_id={})", bare(peer)))),
        }
    }

    async fn messages(&self, peer: i64, ids: &[i64]) -> Result<Vec<Option<Message>>> {
        let mut w = self.world();
        let peer = w.channel("get_messages", peer)?;
        let ch = &w.channels[&peer];
        Ok(ids.iter().map(|id| ch.messages.get(id).map(|m| w.message(m))).collect())
    }

    async fn history(&self, peer: i64, offset_id: i64, limit: usize) -> Result<Vec<Message>> {
        let mut w = self.world();
        let peer = w.channel("get_history", peer)?;
        let ch = &w.channels[&peer];
        Ok(ch.messages.values().rev().filter(|m| offset_id <= 0 || m.id < offset_id).take(limit.min(HISTORY_PAGE)).map(|m| w.message(m)).collect())
    }

    async fn send_file(&self, peer: i64, upload: &Upload, caption: &str) -> Result<Message> {
        let mut w = self.world();
        let peer = w.channel("send_file", peer)?;
        let doc_id = w.next_document;
        w.next_document += 1;
        w.documents.insert(
            doc_id,
            StoredDocument { name: upload.name.clone(), mime: upload.mime.clone(), size: upload.size, video: upload.video.clone(), generation: 0, reads: 0 },
        );
        let stored = StoredMessage { id: 0, peer, date: SENT_DATE.into(), text: caption.into(), document: Some(doc_id), forwarded_from: None, cover: None };
        Ok(w.post(peer, stored))
    }

    async fn send_document(&self, peer: i64, name: &str, bytes: &[u8], caption: &str) -> Result<Message> {
        let mime = crate::split::guess_mime(name).unwrap_or("application/octet-stream");
        self.send_file(peer, &Upload { name: name.into(), size: bytes.len() as i64, mime: mime.into(), video: None }, caption).await
    }

    async fn edit_text(&self, peer: i64, id: i64, text: &str) -> Result<Message> {
        let mut w = self.world();
        let peer = w.channel("edit_message", peer)?;
        let stored = w.channels.get_mut(&peer).expect("looked up").messages.get_mut(&id).ok_or(TelegramError::MessageIdInvalid)?;
        if stored.text == text {
            return Err(TelegramError::MessageNotModified);
        }
        stored.text = text.to_string();
        let stored = stored.clone();
        Ok(w.message(&stored))
    }

    async fn forward(&self, to: i64, from: i64, ids: &[i64]) -> Result<Vec<Option<Message>>> {
        let mut w = self.world();
        let to = w.channel("forward_messages", to)?;
        let from = w.lookup(marked(from))?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(original) = w.channels[&from].messages.get(id).cloned() else {
                out.push(None);
                continue;
            };
            out.push(Some(w.post(to, StoredMessage { forwarded_from: Some(from), ..original })));
        }
        Ok(out)
    }

    async fn delete(&self, peer: i64, ids: &[i64]) -> Result<usize> {
        let mut w = self.world();
        let peer = w.channel("delete_messages", peer)?;
        let messages = &mut w.channels.get_mut(&peer).expect("looked up").messages;
        Ok(ids.iter().filter(|id| messages.remove(id).is_some()).count())
    }

    async fn save_file_part(&self, file_id: i64, part: i64, bytes: &[u8]) -> Result<bool> {
        let mut w = self.world();
        if w.enter_part("save_file_part", None, Some(part))?.is_some() {
            return Ok(false);
        }
        let up = w.uploads.entry(file_id).or_default();
        up.parts.insert(part, bytes.to_vec());
        Ok(true)
    }

    async fn save_big_file_part(&self, file_id: i64, part: i64, total_parts: i64, bytes: &[u8]) -> Result<bool> {
        let mut w = self.world();
        if w.enter_part("save_big_file_part", None, Some(part))?.is_some() {
            return Ok(false);
        }
        let up = w.uploads.entry(file_id).or_default();
        up.big = true;
        up.total_parts = Some(total_parts);
        up.parts.insert(part, bytes.to_vec());
        Ok(true)
    }

    async fn send_media(&self, peer: i64, media: &OutgoingMedia<'_>, caption: &Caption, random_id: i64) -> Result<Option<Message>> {
        let mut w = self.world();
        let peer = marked(peer);
        let method = match media {
            OutgoingMedia::Uploaded { .. } => "send_media",
            OutgoingMedia::Existing { .. } => "send_file",
        };
        let soft = w.enter_soft(method, Some(peer))?;
        w.lookup(peer)?;
        let (doc_id, cover) = match media {
            OutgoingMedia::Existing { document, cover } => {
                if !w.documents.contains_key(&document.id) {
                    return Err(TelegramError::Rpc("MEDIA_INVALID".into()));
                }
                (document.id, *cover)
            }
            OutgoingMedia::Uploaded { file, mime, name, video, cover } => {
                if w.random_ids.contains(&(peer, random_id)) {
                    return Err(TelegramError::Rpc("RANDOM_ID_DUPLICATE".into()));
                }
                let size = match w.uploads.get(&file.id) {
                    Some(u) if u.parts.len() as i64 == file.parts && (0..file.parts).all(|i| u.parts.contains_key(&i)) => u.parts.values().map(|b| b.len() as i64).sum::<i64>(),
                    _ => return Err(TelegramError::Rpc("FILE_PARTS_INVALID".into())),
                };
                if cover.is_some_and(|c| !w.photos.contains(&c)) {
                    return Err(TelegramError::Rpc("PHOTO_INVALID".into()));
                }
                let asked = video.map(|v| serde_json::json!({"w": v.w, "h": v.h, "duration": v.duration, "supports_streaming": v.supports_streaming, "nosound": v.nosound}));
                w.sent.push(serde_json::json!({"name": name, "mime": mime, "video": asked, "cover": cover, "text": caption.text, "random_id": random_id, "file": file.id, "parts": file.parts}));
                if soft.as_deref() == Some("phantom") {
                    return Ok(None);
                }
                let doc_id = w.next_document;
                w.next_document += 1;
                let video = video.map(|v| Video { w: v.w, h: v.h, duration: v.duration as f64 });
                w.documents.insert(doc_id, StoredDocument { name: name.to_string(), mime: mime.to_string(), size, video, generation: 0, reads: 0 });
                (doc_id, *cover)
            }
        };
        if let OutgoingMedia::Existing { cover: Some(c), .. } = media {
            if !w.photos.contains(c) {
                return Err(TelegramError::Rpc("PHOTO_INVALID".into()));
            }
        }
        let cover = if soft.as_deref() == Some("uncovered") { None } else { cover };
        let stored = StoredMessage { id: 0, peer, date: SENT_DATE.into(), text: caption.text.clone(), document: Some(doc_id), forwarded_from: None, cover };
        let message = w.post(peer, stored);
        if matches!(media, OutgoingMedia::Existing { .. }) {
            return Ok(Some(message));
        }
        w.random_ids.insert((peer, random_id));
        match soft.as_deref() {
            Some("lost") => Err(TelegramError::Timeout),
            Some("no_id") => Ok(None),
            _ => Ok(Some(message)),
        }
    }

    async fn upload_bytes(&self, name: &str, bytes: &[u8]) -> Result<InputFile> {
        let mut w = self.world();
        w.enter("upload_file", None)?;
        let id = w.next_upload;
        w.next_upload += 1;
        let part = crate::send_retry::UPLOAD_PART_BYTES as usize;
        let big = bytes.len() as i64 > crate::send_retry::UPLOAD_SMALL_FILE_BYTES;
        let parts: BTreeMap<i64, Vec<u8>> =
            if bytes.is_empty() { BTreeMap::from([(0, Vec::new())]) } else { bytes.chunks(part).enumerate().map(|(i, c)| (i as i64, c.to_vec())).collect() };
        let count = parts.len() as i64;
        w.uploads.insert(id, Uploaded { big, total_parts: big.then_some(count), parts });
        let name = if name.is_empty() { "file".to_string() } else { name.to_string() };
        let md5 = (!big).then(|| format!("{:x}", md5::compute(bytes)));
        Ok(InputFile { id, parts: count, name, md5 })
    }

    async fn upload_photo(&self, peer: i64, file: &InputFile) -> Result<i64> {
        let mut w = self.world();
        w.channel("upload_media", peer)?;
        let whole = w.uploads.get(&file.id).is_some_and(|u| u.parts.len() as i64 == file.parts && (0..file.parts).all(|i| u.parts.contains_key(&i)));
        if !whole {
            return Err(TelegramError::Rpc("FILE_PARTS_INVALID".into()));
        }
        let id = w.next_photo;
        w.next_photo += 1;
        w.photos.insert(id);
        Ok(id)
    }

    async fn edit_cover(&self, peer: i64, id: i64, document: &Document, cover: i64) -> Result<Message> {
        let mut w = self.world();
        let peer = marked(peer);
        let soft = w.enter_soft("edit_media", Some(peer))?;
        w.lookup(peer)?;
        let known_photo = w.photos.contains(&cover);
        let stored = w.channels.get_mut(&peer).expect("looked up").messages.get_mut(&id).ok_or(TelegramError::MessageIdInvalid)?;
        if stored.document != Some(document.id) {
            return Err(TelegramError::Rpc("MEDIA_INVALID".into()));
        }
        if !known_photo {
            return Err(TelegramError::Rpc("PHOTO_INVALID".into()));
        }
        if stored.cover == Some(cover) {
            return Err(TelegramError::MessageNotModified);
        }
        if soft.as_deref() != Some("unpersisted") {
            stored.cover = Some(cover);
        }
        let stored = stored.clone();
        Ok(w.message(&stored))
    }

    async fn get_file(&self, location: &FileLocation, offset: i64, limit: i64) -> Result<Vec<u8>> {
        let mut w = self.world();
        w.enter("get_file", None)?;
        w.reads.push((location.id, offset, limit));
        check_precise(offset, limit)?;
        let id = location.id;
        if location.access_hash != ACCESS_HASH || !w.documents.contains_key(&id) {
            return Err(TelegramError::MediaEmpty);
        }
        if location.file_reference != w.reference(id) {
            return Err(TelegramError::FileReferenceExpired);
        }
        let lifetime = w.reference_lifetime;
        let d = w.documents.get_mut(&id).expect("checked");
        let data = document_bytes(id, offset, limit.min(d.size - offset));
        d.reads += 1;
        if lifetime > 0 && d.reads >= lifetime {
            d.generation += 1;
            d.reads = 0;
        }
        Ok(data)
    }
}
