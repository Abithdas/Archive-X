"""A fake Telegram for tests: one world of channels, messages and documents, served through the Telethon calls Archive X makes.

It is the Python half of the fake Telegram of the migration plan (Phase 0.2). The Rust half is `ax_telegram::fake::FakeTelegram`; both read
the same world (a JSON object, below) and give the same answers, which `tools/parity/gen_fake_telegram_vectors.py` records from this one and
`crates/ax-telegram/tests/fake.rs` replays on the Rust one. Tests can then drive uploads, transfers and streams without a live account.

The objects returned are Telethon's own where Archive X reads their types (`types.Document`, its attributes, `MessageMediaDocument`), and the
errors raised are Telethon's (`FloodWaitError`, `FileReferenceExpiredError`, ...), so the code under test runs unpatched.

The world::

    {
      "me": {"id": 777, "username": "archive_test", "authorized": true, "premium": false},
      "channels": [{"id": -1001000000001, "title": "Source", "messages": [
          {"id": 10, "date": "2026-01-01T00:00:00+00:00", "text": "caption",
           "document": {"id": 7001, "name": "a.mp4", "mime": "video/mp4", "size": 3000000, "video": {"w": 1280, "h": 720, "duration": 30.0}}}
      ]}],
      "reference_lifetime": 3,      # reads a file reference serves before it expires (0: never)
      "faults": [{"method": "send_file", "call": 1, "error": "flood_wait", "seconds": 30}]
    }

What it models, as Telegram does:

* a document's bytes are computed (`byte_at`), so a 4 GB file costs nothing to hold;
* `upload.getFile` with `precise=True`: the offset a multiple of 1 KiB, the limit 1 KiB to 1 MiB in whole KiB, no request across a 1 MiB
  boundary (else `OFFSET_INVALID` / `LIMIT_INVALID`), the access hash and the current file reference checked;
* a file reference expires after `reference_lifetime` reads, or by a fault; reading the message again gives the new one;
* history newest first, `offset_id` exclusive, at most 100 a page;
* a fault is raised on the `call`-th call of its method (counted from 1, failing calls included: a call to an unknown channel counts), or
  with `part`, on the `call`-th call for that part of an upload, and never retried here: a FloodWait reaches the caller, who decides;
  `"refused"` makes the call answer False, `"timeout"` raises `TimeoutError`, `"unpersisted"` answers an edit without keeping it;
* `upload.saveFilePart` and `upload.saveBigFilePart` keep an upload's parts by file id (`uploads`); `upload_file` uploads bytes in
  512 KiB parts under ids from 700000;
* `messages.uploadMedia` makes a whole uploaded file a photo (ids from 800000), and `messages.editMessage` with `InputMediaDocument` gives
  a video message that photo as its custom cover (`video_cover`): the same cover again is `MESSAGE_NOT_MODIFIED`;
* `messages.sendMedia` posts a whole upload (`InputMediaUploadedDocument`: its name, type, video attributes and cover) and answers the
  new message's id for its `random_id` (`UpdateMessageID`) with the message (`UpdateNewChannelMessage`); a `random_id` used before is
  `RANDOM_ID_DUPLICATE`. Its soft faults:
  `"lost"` posts and then raises `TimeoutError` (the answer lost), `"no_id"` posts and answers no id, `"phantom"` answers no id and
  posts nothing, `"uncovered"` posts without the cover. `send_file` with `InputMediaDocument` posts that document again (with its cover,
  `"uncovered"` too); with a message's own media it posts that document without a cover; a file by path or in memory (`io.BytesIO`
  with a name) becomes a document of its name, size and type (guessed from the name); and an HTML caption is parsed as Telethon parses it.
"""
from __future__ import annotations

import datetime
import hashlib
import itertools
import mimetypes
import os
from types import SimpleNamespace
from typing import Any

from telethon import errors, functions, types
from telethon.extensions import html as telethon_html

ONE_KIB = 1024
ONE_MIB = 1024 * 1024
HISTORY_PAGE = 100
FIRST_DOCUMENT_ID = 90000
ACCESS_HASH = 0x5EED
FIRST_UPLOAD_ID = 700000
FIRST_PHOTO_ID = 800000
UPLOAD_PART = 512 * ONE_KIB
UPLOAD_SMALL_FILE = 10 * ONE_MIB
SOFT_FAULTS = ("refused", "unpersisted", "lost", "no_id", "phantom", "uncovered")


def byte_at(document_id: int, offset: int) -> int:
    """The byte at `offset` of document `document_id` (the same function as `ax_telegram::fake::byte_at`)."""
    return (document_id * 131 + offset * 7 + (offset >> 10) * 13) & 0xFF


def document_bytes(document_id: int, offset: int, length: int) -> bytes:
    return bytes(byte_at(document_id, i) for i in range(offset, offset + length))


def marked(channel_id: int) -> int:
    """The marked id (-100...) of a channel, from either form."""
    channel_id = int(channel_id)
    return channel_id if channel_id < 0 else -(10**12 + channel_id)


def bare(channel_id: int) -> int:
    """The id Telethon's `Channel.id` carries (no -100)."""
    channel_id = int(channel_id)
    return -channel_id - 10**12 if channel_id < -(10**12) else abs(channel_id)


class FakeUpload:
    """What a test hands to `send_file`: the file's name, size and type, without its bytes (they are computed like every document's)."""

    def __init__(self, name: str, size: int, mime: str = "video/mp4", video: dict | None = None):
        self.name, self.size, self.mime, self.video = str(name), int(size), str(mime), dict(video) if video else None


class FakeTelegram:
    """The Telethon client surface Archive X uses, over one world. `log` records each call as `(method, peer or None)`."""

    def __init__(self, world: dict):
        self.me = dict(world.get("me") or {"id": 777, "username": "archive_test", "authorized": True})
        self.reference_lifetime = int(world.get("reference_lifetime") or 0)
        self.faults = [dict(f) for f in world.get("faults") or []]
        self.channels: dict[int, dict] = {}
        self.documents: dict[int, dict] = {}
        for ch in world.get("channels") or []:
            peer = marked(ch["id"])
            messages = {}
            for m in ch.get("messages") or []:
                messages[int(m["id"])] = self._stored(peer, m)
            self.channels[peer] = {"title": str(ch.get("title") or ""), "messages": messages,
                                   "next_id": max(messages, default=0) + 1}
        top = max(self.documents, default=FIRST_DOCUMENT_ID - 1)
        self._document_ids = itertools.count(max(top + 1, FIRST_DOCUMENT_ID))
        self.calls: dict[str, int] = {}
        self.part_calls: dict[tuple[str, int], int] = {}
        self.uploads: dict[int, dict] = {}   # file id -> {"big", "total_parts", "parts": {part: bytes}}
        self._upload_ids = itertools.count(FIRST_UPLOAD_ID)
        self._photo_ids = itertools.count(FIRST_PHOTO_ID)
        self.photos: set[int] = set()
        self.random_ids: dict[tuple[int, int], int] = {}   # (peer, random_id) -> message id
        self.sent: list[dict] = []   # what each accepted messages.sendMedia asked for
        self.log: list[tuple] = []
        self.reads: list[tuple[int, int, int]] = []   # every upload.getFile as (document id, offset, limit), refused ones included
        self.connected = False

    # ------------------------------------------------------------------ the world
    def _stored(self, peer: int, m: dict) -> dict:
        doc = m.get("document")
        if doc is not None:
            doc_id = int(doc["id"])
            self.documents.setdefault(doc_id, {"name": str(doc.get("name") or ""), "mime": str(doc.get("mime") or "application/octet-stream"),
                                               "size": int(doc.get("size") or 0), "video": dict(doc["video"]) if doc.get("video") else None,
                                               "generation": 0, "reads": 0})
        return {"id": int(m["id"]), "peer": peer, "date": str(m.get("date") or "2026-01-01T00:00:00+00:00"), "text": str(m.get("text") or ""),
                "document": int(doc["id"]) if doc is not None else None, "forwarded_from": m.get("forwarded_from"), "cover": m.get("cover")}

    @staticmethod
    def _peer(entity) -> int:
        return marked(getattr(entity, "_archive_x_peer", None) or getattr(entity, "id", entity))

    def _channel(self, method: str, entity) -> tuple[int, dict]:
        """Count and log the call (with its scripted fault), then find the channel."""
        peer = self._peer(entity)
        self._enter(method, peer)
        return peer, self._lookup(peer)

    def _lookup(self, peer: int) -> dict:
        ch = self.channels.get(peer)
        if ch is None:
            raise errors.ChannelInvalidError(request=None)
        return ch

    def _enter(self, method: str, peer: int | None = None, part: int | None = None) -> str | None:
        """Count the call, log it, and raise the fault scripted for it. A fault with `part` counts that part's calls. A fault that is not
        an error (`"refused"`, `"unpersisted"`) is returned by its name."""
        n = self.calls[method] = self.calls.get(method, 0) + 1
        n_part = None
        if part is not None:
            n_part = self.part_calls[(method, part)] = self.part_calls.get((method, part), 0) + 1
        self.log.append((method, peer))
        for fault in self.faults:
            if fault.get("method") != method:
                continue
            if fault.get("part") is not None:
                hit = int(fault["part"]) == part and int(fault.get("call") or 0) == n_part
            else:
                hit = int(fault.get("call") or 0) == n
            if hit:
                if fault.get("error") in SOFT_FAULTS:
                    return fault["error"]
                raise self._error(fault)
        return None

    def _error(self, fault: dict) -> Exception:
        kind = fault.get("error")
        if kind == "flood_wait":
            return errors.FloodWaitError(request=None, capture=int(fault.get("seconds") or 0))
        if kind == "file_reference_expired":
            doc = self.documents.get(int(fault.get("document") or 0))
            if doc is not None:
                doc["generation"] += 1
                doc["reads"] = 0
            return errors.FileReferenceExpiredError(request=None)
        if kind == "channel_private":
            return errors.ChannelPrivateError(request=None)
        if kind == "connection":
            return ConnectionError("Connection to Telegram failed")
        if kind == "timeout":
            return TimeoutError()
        if kind == "file_part_missing":
            return errors.FilePartMissingError(request=None, capture=0)
        if kind == "random_id_duplicate":
            return errors.RandomIdDuplicateError(request=None)
        if kind == "file_parts_invalid":
            return errors.FilePartsInvalidError(request=None)
        if kind == "message_not_modified":
            return errors.MessageNotModifiedError(request=None)
        raise ValueError(f"unknown fault {kind!r}")

    @staticmethod
    def _photo(photo_id: int) -> types.Photo:
        return types.Photo(id=int(photo_id), access_hash=ACCESS_HASH, file_reference=b"", date=datetime.datetime(2026, 1, 1, tzinfo=datetime.timezone.utc),
                           sizes=[], dc_id=2)

    def reference(self, document_id: int) -> bytes:
        return f"ref-{document_id}-{self.documents[document_id]['generation']}".encode()

    def _document(self, document_id: int) -> types.Document:
        d = self.documents[document_id]
        attributes: list = [types.DocumentAttributeFilename(d["name"])]
        if d["video"]:
            v = d["video"]
            attributes.insert(0, types.DocumentAttributeVideo(duration=float(v.get("duration") or 0), w=int(v.get("w") or 0), h=int(v.get("h") or 0),
                                                              supports_streaming=True))
        return types.Document(id=document_id, access_hash=ACCESS_HASH, file_reference=self.reference(document_id),
                              date=datetime.datetime(2026, 1, 1, tzinfo=datetime.timezone.utc), mime_type=d["mime"], size=d["size"], dc_id=2,
                              attributes=attributes)

    def _message(self, stored: dict):
        doc = self._document(stored["document"]) if stored["document"] is not None else None
        d = self.documents.get(stored["document"]) if doc is not None else None
        video = (d or {}).get("video")
        return SimpleNamespace(
            id=stored["id"], chat_id=stored["peer"], peer_id=types.PeerChannel(bare(stored["peer"])), message=stored["text"], text=stored["text"],
            date=datetime.datetime.fromisoformat(stored["date"]), document=doc, video=doc if video else None, photo=None,
            media=types.MessageMediaDocument(document=doc, video_cover=self._photo(stored["cover"]) if stored.get("cover") else None)
            if doc is not None else None,
            file=SimpleNamespace(name=d["name"], size=d["size"], mime_type=d["mime"], width=int((video or {}).get("w") or 0),
                                 height=int((video or {}).get("h") or 0), duration=float((video or {}).get("duration") or 0)) if d else None,
            fwd_from=SimpleNamespace(from_id=types.PeerChannel(bare(stored["forwarded_from"]))) if stored.get("forwarded_from") else None,
        )

    # ------------------------------------------------------------------ connection and account
    async def connect(self):
        self.connected = True

    def disconnect(self):
        self.connected = False

    def is_connected(self) -> bool:
        return self.connected

    async def is_user_authorized(self) -> bool:
        return bool(self.me.get("authorized", True))

    async def get_me(self):
        self._enter("get_me")
        if not self.me.get("authorized", True):
            raise errors.AuthKeyUnregisteredError(request=None)
        return SimpleNamespace(id=int(self.me["id"]), username=str(self.me.get("username") or ""), bot=False,
                               premium=bool(self.me.get("premium", False)))

    async def get_entity(self, entity):
        peer = marked(getattr(entity, "id", entity))
        self._enter("get_entity", peer)
        ch = self.channels.get(peer)
        if ch is None:
            raise ValueError(f"Could not find the input entity for PeerChannel(channel_id={bare(peer)})")
        return SimpleNamespace(id=bare(peer), title=ch["title"], _archive_x_peer=peer)

    async def get_input_entity(self, entity):
        """An `InputPeerChannel`, as Telethon answers (`utils.get_peer_id` reads it), counted as `get_entity`."""
        found = await self.get_entity(entity)
        peer = types.InputPeerChannel(channel_id=found.id, access_hash=0)
        peer._archive_x_peer = found._archive_x_peer
        return peer

    # ------------------------------------------------------------------ messages
    async def get_messages(self, entity, limit: int | None = None, *, ids=None, offset_id: int = 0):
        if ids is not None:
            peer, ch = self._channel("get_messages", entity)
            single = not isinstance(ids, (list, tuple))
            wanted = [ids] if single else list(ids)
            found = [self._message(ch["messages"][int(i)]) if int(i) in ch["messages"] else None for i in wanted]
            return found[0] if single else found
        return await self._history(entity, offset_id=int(offset_id or 0), limit=HISTORY_PAGE if limit is None else int(limit))

    async def _history(self, entity, *, offset_id: int, limit: int):
        peer, ch = self._channel("get_history", entity)
        ids = sorted((i for i in ch["messages"] if offset_id <= 0 or i < offset_id), reverse=True)[:max(0, min(limit, HISTORY_PAGE))]
        return [self._message(ch["messages"][i]) for i in ids]

    async def iter_messages(self, entity, limit: int | None = None, *, offset_id: int = 0):
        """Newest first, in pages of 100 (each page one history call, as Telethon asks)."""
        left = None if limit is None else int(limit)
        cursor = int(offset_id or 0)
        while left is None or left > 0:
            page = await self._history(entity, offset_id=cursor, limit=HISTORY_PAGE if left is None else min(left, HISTORY_PAGE))
            for m in page:
                yield m
            if len(page) < HISTORY_PAGE:
                return
            cursor = page[-1].id
            if left is not None:
                left -= len(page)

    async def send_file(self, entity, file, *, caption: str = "", parse_mode=None, **_ignored):
        peer = self._peer(entity)
        soft = self._enter("send_file", peer)
        ch = self._lookup(peer)
        if parse_mode == "html":
            caption = telethon_html.parse(str(caption or ""))[0]
        if isinstance(file, types.InputMediaDocument):
            doc_id = int(file.id.id)
            if doc_id not in self.documents:
                raise errors.MediaInvalidError(request=None)
            cover = int(file.video_cover.id) if file.video_cover is not None else None
            if cover is not None and cover not in self.photos:
                raise errors.PhotoInvalidError(request=None)
            return self._message(self._post(peer, ch, caption, doc_id, None if soft == "uncovered" else cover))
        if isinstance(file, types.MessageMediaDocument):
            # a message's own media sent again: Telethon sends its document, not its cover
            doc_id = int(file.document.id)
            if doc_id not in self.documents:
                raise errors.MediaInvalidError(request=None)
            return self._message(self._post(peer, ch, caption, doc_id, None))
        if isinstance(file, FakeUpload):
            upload = file
        elif hasattr(file, "getvalue"):
            # an in-memory file (`io.BytesIO` with a name), as Telethon reads it
            name = os.path.basename(str(getattr(file, "name", "") or "file"))
            upload = FakeUpload(name, len(file.getvalue()), mimetypes.guess_type(name)[0] or "application/octet-stream")
        elif isinstance(file, (bytes, bytearray)):
            upload = FakeUpload("file", len(file), "application/octet-stream")
        else:
            name = os.path.basename(str(file))
            upload = FakeUpload(name, os.path.getsize(str(file)), mimetypes.guess_type(name)[0] or "application/octet-stream")
        doc_id = next(self._document_ids)
        self.documents[doc_id] = {"name": upload.name, "mime": upload.mime, "size": upload.size, "video": upload.video, "generation": 0, "reads": 0}
        mid = ch["next_id"]
        ch["next_id"] += 1
        ch["messages"][mid] = {"id": mid, "peer": peer, "date": "2026-01-02T00:00:00+00:00", "text": str(caption or ""), "document": doc_id,
                               "forwarded_from": None}
        return self._message(ch["messages"][mid])

    def _post(self, peer: int, ch: dict, text: str, doc_id: int, cover: int | None) -> dict:
        mid = ch["next_id"]
        ch["next_id"] += 1
        ch["messages"][mid] = {"id": mid, "peer": peer, "date": "2026-01-02T00:00:00+00:00", "text": str(text or ""), "document": doc_id,
                               "forwarded_from": None, "cover": cover}
        return ch["messages"][mid]

    def _send_media(self, request):
        """`messages.sendMedia` with an uploaded document."""
        peer = self._peer(request.peer)
        soft = self._enter("send_media", peer)
        ch = self._lookup(peer)
        key = (peer, int(request.random_id))
        if key in self.random_ids:
            raise errors.RandomIdDuplicateError(request=None)
        media = request.media
        f = media.file
        up = self.uploads.get(int(f.id))
        whole = up is not None and len(up["parts"]) == int(f.parts) and all(i in up["parts"] for i in range(int(f.parts)))
        if not whole:
            raise errors.FilePartsInvalidError(request=None)
        name, video, asked = "", None, None
        for a in media.attributes or []:
            if isinstance(a, types.DocumentAttributeFilename):
                name = a.file_name
            elif isinstance(a, types.DocumentAttributeVideo):
                video = {"w": int(a.w), "h": int(a.h), "duration": float(a.duration)}
                asked = {"w": int(a.w), "h": int(a.h), "duration": int(a.duration), "supports_streaming": bool(a.supports_streaming),
                         "nosound": bool(a.nosound)}
        cover = int(media.video_cover.id) if getattr(media, "video_cover", None) is not None else None
        if cover is not None and cover not in self.photos:
            raise errors.PhotoInvalidError(request=None)
        self.sent.append({"name": name, "mime": media.mime_type, "video": asked, "cover": cover, "text": request.message,
                          "random_id": int(request.random_id), "file": int(f.id), "parts": int(f.parts)})
        date = datetime.datetime(2026, 1, 2, tzinfo=datetime.timezone.utc)
        if soft == "phantom":
            return types.Updates(updates=[], users=[], chats=[], date=date, seq=0)
        doc_id = next(self._document_ids)
        self.documents[doc_id] = {"name": name, "mime": media.mime_type, "size": sum(len(b) for b in up["parts"].values()), "video": video,
                                  "generation": 0, "reads": 0}
        stored = self._post(peer, ch, request.message, doc_id, None if soft == "uncovered" else cover)
        self.random_ids[key] = stored["id"]
        if soft == "lost":
            raise TimeoutError()
        updates = [] if soft == "no_id" else [types.UpdateMessageID(id=stored["id"], random_id=int(request.random_id)),
                                              types.UpdateNewChannelMessage(message=self._message(stored), pts=1, pts_count=1)]
        return types.Updates(updates=updates, users=[], chats=[], date=date, seq=0)

    async def edit_message(self, entity, message, text: str | None = None, **_ignored):
        peer, ch = self._channel("edit_message", entity)
        mid = int(getattr(message, "id", message))
        stored = ch["messages"].get(mid)
        if stored is None:
            raise errors.MessageIdInvalidError(request=None)
        if text is None or str(text) == stored["text"]:
            raise errors.MessageNotModifiedError(request=None)
        stored["text"] = str(text)
        return self._message(stored)

    async def forward_messages(self, entity, messages, from_peer=None, **_ignored):
        peer, ch = self._channel("forward_messages", entity)
        source_peer = self._peer(from_peer)
        source = self._lookup(source_peer)
        single = not isinstance(messages, (list, tuple))
        out = []
        for m in ([messages] if single else list(messages)):
            stored = source["messages"].get(int(getattr(m, "id", m)))
            if stored is None:
                out.append(None)
                continue
            mid = ch["next_id"]
            ch["next_id"] += 1
            ch["messages"][mid] = {**stored, "id": mid, "peer": peer, "forwarded_from": source_peer}
            out.append(self._message(ch["messages"][mid]))
        return out[0] if single else out

    async def delete_messages(self, entity, message_ids, **_ignored):
        peer, ch = self._channel("delete_messages", entity)
        ids = [message_ids] if not isinstance(message_ids, (list, tuple)) else list(message_ids)
        gone = [i for i in dict.fromkeys(int(getattr(i, "id", i)) for i in ids) if i in ch["messages"]]   # an id given twice is one message
        for i in gone:
            del ch["messages"][i]
        return [types.messages.AffectedMessages(pts=1, pts_count=len(gone))]

    # ------------------------------------------------------------------ file bytes
    async def __call__(self, request, *_args, **_kwargs):
        if isinstance(request, functions.upload.GetFileRequest):
            return SimpleNamespace(bytes=self.get_file(request.location, int(request.offset), int(request.limit)))
        if isinstance(request, functions.messages.SendMediaRequest):
            return self._send_media(request)
        if isinstance(request, functions.messages.UploadMediaRequest):
            return self._upload_media(request)
        if isinstance(request, functions.messages.EditMessageRequest) and isinstance(request.media, types.InputMediaDocument):
            return self._edit_cover(request)
        if isinstance(request, functions.upload.SaveFilePartRequest):
            return self.save_part(int(request.file_id), int(request.file_part), None, bytes(request.bytes))
        if isinstance(request, functions.upload.SaveBigFilePartRequest):
            return self.save_part(int(request.file_id), int(request.file_part), int(request.file_total_parts), bytes(request.bytes))
        raise NotImplementedError(f"the fake Telegram does not answer {type(request).__name__}")

    async def upload_file(self, file, *, file_name: str | None = None, **_ignored):
        """Telethon's `upload_file` for bytes: 512 KiB parts under a new file id."""
        self._enter("upload_file")
        data = file.read() if hasattr(file, "read") else bytes(file)
        fid = next(self._upload_ids)
        big = len(data) > UPLOAD_SMALL_FILE
        chunks = [data[i:i + UPLOAD_PART] for i in range(0, len(data), UPLOAD_PART)] or [b""]
        self.uploads[fid] = {"big": big, "total_parts": len(chunks) if big else None, "parts": dict(enumerate(chunks))}
        name = file_name or "file"
        if big:
            return types.InputFileBig(id=fid, parts=len(chunks), name=name)
        return types.InputFile(id=fid, parts=len(chunks), name=name, md5_checksum=hashlib.md5(data).hexdigest())

    def _upload_media(self, request):
        """`messages.uploadMedia` with `InputMediaUploadedPhoto`: a whole uploaded file becomes a photo."""
        self._channel("upload_media", request.peer)
        f = request.media.file
        up = self.uploads.get(int(f.id))
        if up is None or len(up["parts"]) != int(f.parts) or any(i not in up["parts"] for i in range(int(f.parts))):
            raise errors.FilePartsInvalidError(request=None)
        pid = next(self._photo_ids)
        self.photos.add(pid)
        return types.MessageMediaPhoto(photo=self._photo(pid))

    def _edit_cover(self, request):
        """`messages.editMessage` with `InputMediaDocument(video_cover=…)`."""
        peer = self._peer(request.peer)
        soft = self._enter("edit_media", peer)
        ch = self._lookup(peer)
        stored = ch["messages"].get(int(request.id))
        if stored is None:
            raise errors.MessageIdInvalidError(request=None)
        if stored["document"] != int(request.media.id.id):
            raise errors.MediaInvalidError(request=None)
        cover = int(request.media.video_cover.id)
        if cover not in self.photos:
            raise errors.PhotoInvalidError(request=None)
        if stored.get("cover") == cover:
            raise errors.MessageNotModifiedError(request=None)
        if soft != "unpersisted":
            stored["cover"] = cover
        return types.Updates(updates=[], users=[], chats=[], date=datetime.datetime(2026, 1, 2, tzinfo=datetime.timezone.utc), seq=0)

    def save_part(self, file_id: int, part: int, total_parts: int | None, data: bytes) -> bool:
        """`upload.saveFilePart` (`total_parts` None) or `upload.saveBigFilePart`: keep the part under its file id."""
        method = "save_file_part" if total_parts is None else "save_big_file_part"
        if self._enter(method, part=part) is not None:
            return False
        up = self.uploads.setdefault(file_id, {"big": False, "total_parts": None, "parts": {}})
        if total_parts is not None:
            up["big"], up["total_parts"] = True, total_parts
        up["parts"][part] = data
        return True

    def get_file(self, location, offset: int, limit: int) -> bytes:
        """`upload.getFile` with `precise=True` on a document's location."""
        self._enter("get_file")
        self.reads.append((int(location.id), int(offset), int(limit)))
        if offset < 0 or offset % ONE_KIB:
            raise errors.OffsetInvalidError(request=None)
        if limit <= 0 or limit > ONE_MIB or limit % ONE_KIB or offset // ONE_MIB != (offset + limit - 1) // ONE_MIB:
            raise errors.LimitInvalidError(request=None)
        doc_id = int(location.id)
        d = self.documents.get(doc_id)
        if d is None or int(location.access_hash) != ACCESS_HASH:
            raise errors.MediaEmptyError(request=None)
        if bytes(location.file_reference or b"") != self.reference(doc_id):
            raise errors.FileReferenceExpiredError(request=None)
        data = document_bytes(doc_id, offset, max(0, min(limit, d["size"] - offset)))
        d["reads"] += 1
        if self.reference_lifetime and d["reads"] >= self.reference_lifetime:
            d["generation"] += 1
            d["reads"] = 0
        return data

    async def iter_download(self, media, *, offset: int = 0, limit: int | None = None, request_size: int = 128 * ONE_KIB, **_ignored):
        """Telethon's `iter_download` over `getFile`: `limit` counts requests of `request_size`."""
        doc = getattr(media, "document", media)
        location = types.InputDocumentFileLocation(id=doc.id, access_hash=doc.access_hash, file_reference=doc.file_reference, thumb_size="")
        size = self.documents[int(doc.id)]["size"]
        cursor, done = int(offset), 0
        while cursor < size and (limit is None or done < int(limit)):
            yield self.get_file(location, cursor, int(request_size))
            cursor += int(request_size)
            done += 1


def digest(data: bytes) -> dict[str, Any]:
    """How a read is recorded: its length and its SHA-256."""
    return {"len": len(data), "sha256": hashlib.sha256(data).hexdigest()}


def progress_shape(reports: list) -> dict[str, Any]:
    """How upload progress is recorded: the bytes each report adds (sorted), every report's total, and the last report.

    Parts are read on worker threads, so the order they are acknowledged in, and so each running total, changes from
    one run to the next; what each report adds, against which total, and where it ends do not. A count that falls is
    an upload begun again, whose first report adds what it says from nothing.
    """
    steps, before = [], 0
    for sent, _total in reports:
        before = 0 if int(sent) < before else before
        steps.append(int(sent) - before)
        before = int(sent)
    return {"steps": sorted(steps), "totals": [int(total) for _sent, total in reports], "last": list(reports[-1]) if reports else None}
