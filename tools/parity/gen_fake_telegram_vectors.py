"""Record the fake Telegram's answers (`tools/tests/fake_telegram.py`) for `ax_telegram::fake`, so both halves of the fake answer alike.

Each case is a world and a list of calls. What each call answered is kept in a plain form: a message as its id, channel, text, date, the
channel it was forwarded from and its document (with the file reference as text), a read of file bytes as its length and SHA-256, an
error as its kind (and a FloodWait's seconds). The calls each method took are kept too. `crates/ax-telegram/tests/fake.rs` makes the same
calls on the Rust fake and compares.

    python tools/parity/gen_fake_telegram_vectors.py            # rewrite the cases
    python tools/parity/gen_fake_telegram_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools" / "tests"))
OUT = ROOT / "crates" / "ax-telegram" / "tests" / "fake_cases.json"

from telethon import errors, types  # noqa: E402

import fake_telegram as fake  # noqa: E402

KIB, MIB = fake.ONE_KIB, fake.ONE_MIB
SRC, DST = -1001000000001, -1001000000002


def video(doc_id, name, size, w=1280, h=720, duration=30.0):
    return {"id": doc_id, "name": name, "mime": "video/mp4", "size": size, "video": {"w": w, "h": h, "duration": duration}}


def two_channels(*messages, **extra):
    return {"channels": [{"id": SRC, "title": "Source", "messages": list(messages)}, {"id": DST, "title": "Destination", "messages": []}],
            **extra}


CASES = [
    {"name": "account and channels", "world": {**two_channels(), "me": {"id": 42, "username": "tester", "authorized": True}},
     "calls": [{"op": "me"}, {"op": "entity", "peer": SRC}, {"op": "entity", "peer": 1000000002}, {"op": "entity", "peer": -1009}]},
    {"name": "premium account", "world": {**two_channels(), "me": {"id": 43, "username": "paid", "premium": True}}, "calls": [{"op": "me"}]},
    {"name": "signed out", "world": {**two_channels(), "me": {"id": 42, "authorized": False}}, "calls": [{"op": "me"}]},
    {"name": "messages by id", "world": two_channels({"id": 10, "text": "a", "document": video(7001, "a.mp4", 5000)},
                                                     {"id": 11, "text": "no media", "date": "2025-05-05T05:05:05+00:00"}),
     "calls": [{"op": "messages", "peer": SRC, "ids": [11, 10, 99]}, {"op": "messages", "peer": -1009, "ids": [1]}]},
    {"name": "history pages", "world": {"channels": [{"id": SRC, "messages": [{"id": i, "text": f"m{i}"} for i in range(1, 231)]}]},
     "calls": [{"op": "history", "peer": SRC, "offset_id": 0, "limit": 100}, {"op": "history", "peer": SRC, "offset_id": 131, "limit": 100},
               {"op": "history", "peer": SRC, "offset_id": 31, "limit": 100}, {"op": "history", "peer": SRC, "offset_id": 0, "limit": 500},
               {"op": "history", "peer": SRC, "offset_id": 0, "limit": 0}]},
    {"name": "precise ranges", "world": two_channels({"id": 10, "document": video(7001, "a.mp4", 2 * MIB + 300)}),
     "calls": [{"op": "get_file", "document": 7001, "offset": 0, "limit": MIB}, {"op": "get_file", "document": 7001, "offset": 2 * MIB, "limit": MIB},
               {"op": "get_file", "document": 7001, "offset": MIB - KIB, "limit": KIB},
               {"op": "get_file", "document": 7001, "offset": 512, "limit": KIB}, {"op": "get_file", "document": 7001, "offset": -KIB, "limit": KIB},
               {"op": "get_file", "document": 7001, "offset": MIB - KIB, "limit": 2 * KIB},
               {"op": "get_file", "document": 7001, "offset": 0, "limit": 1000}, {"op": "get_file", "document": 7001, "offset": 0, "limit": 0},
               {"op": "get_file", "document": 7001, "offset": 0, "limit": 2 * MIB},
               {"op": "get_file", "document": 7001, "offset": 4 * MIB, "limit": KIB},
               {"op": "get_file", "document": 7002, "offset": 0, "limit": KIB},
               {"op": "get_file", "document": 7001, "offset": 0, "limit": KIB, "access_hash": 1}]},
    {"name": "file references expire", "world": two_channels({"id": 10, "document": video(7001, "a.mp4", 3 * MIB)}, reference_lifetime=2),
     "calls": [{"op": "get_file", "document": 7001, "offset": 0, "limit": MIB}, {"op": "get_file", "document": 7001, "offset": MIB, "limit": MIB},
               {"op": "get_file", "document": 7001, "offset": 2 * MIB, "limit": MIB, "reference": "ref-7001-0"},
               {"op": "messages", "peer": SRC, "ids": [10]},
               {"op": "get_file", "document": 7001, "offset": 2 * MIB, "limit": MIB, "reference": "ref-7001-1"}]},
    {"name": "faults on their call", "world": two_channels(
        {"id": 10, "document": video(7001, "a.mp4", MIB)},
        faults=[{"method": "get_file", "call": 2, "error": "flood_wait", "seconds": 30},
                {"method": "get_file", "call": 3, "error": "file_reference_expired", "document": 7001},
                {"method": "send_file", "call": 1, "error": "flood_wait", "seconds": 5},
                {"method": "get_messages", "call": 1, "error": "connection"},
                {"method": "get_history", "call": 1, "error": "channel_private"},
                {"method": "delete_messages", "call": 1, "error": "flood_wait", "seconds": 0}]),
     "calls": [{"op": "get_file", "document": 7001, "offset": 0, "limit": KIB}, {"op": "get_file", "document": 7001, "offset": 0, "limit": KIB},
               {"op": "get_file", "document": 7001, "offset": 0, "limit": KIB},
               {"op": "get_file", "document": 7001, "offset": 0, "limit": KIB, "reference": "ref-7001-1"},
               {"op": "send", "peer": DST, "name": "b.mp4", "size": 10, "mime": "video/mp4", "caption": ""},
               {"op": "send", "peer": DST, "name": "b.mp4", "size": 10, "mime": "video/mp4", "caption": ""},
               {"op": "messages", "peer": SRC, "ids": [10]}, {"op": "messages", "peer": SRC, "ids": [10]},
               {"op": "history", "peer": SRC, "offset_id": 0, "limit": 10},
               {"op": "delete", "peer": SRC, "ids": [10]}, {"op": "delete", "peer": SRC, "ids": [10]}]},
    {"name": "upload, move and delete", "world": two_channels({"id": 10, "text": "Film", "document": video(7001, "film.mkv", 4 * 1024**3)}),
     "calls": [{"op": "send", "peer": DST, "name": "clip.mp4", "size": 2 * MIB + 5, "mime": "video/mp4",
                "video": {"w": 720, "h": 1280, "duration": 12.5}, "caption": "Clip"},
               {"op": "send", "peer": DST, "name": "notes.txt", "size": 0, "mime": "text/plain", "caption": ""},
               {"op": "get_file", "document": 90000, "offset": 2 * MIB, "limit": KIB},
               {"op": "forward", "to": DST, "from": SRC, "ids": [10, 77]},
               {"op": "edit", "peer": DST, "id": 3, "text": "Film (2026)"}, {"op": "edit", "peer": DST, "id": 3, "text": "Film (2026)"},
               {"op": "edit", "peer": DST, "id": 99, "text": "x"},
               {"op": "delete", "peer": SRC, "ids": [10, 10, 55]},
               {"op": "messages", "peer": SRC, "ids": [10]}, {"op": "history", "peer": DST, "offset_id": 0, "limit": 100},
               {"op": "get_file", "document": 7001, "offset": 4 * 1024**3 - KIB, "limit": KIB},
               {"op": "send", "peer": -1009, "name": "x", "size": 1, "mime": "x/y", "caption": ""},
               {"op": "forward", "to": DST, "from": -1009, "ids": [1]}]},
]


def plain_message(m) -> dict | None:
    if m is None:
        return None
    doc = None
    if m.document is not None:
        d = m.document
        video_attr = next((a for a in d.attributes if isinstance(a, types.DocumentAttributeVideo)), None)
        name = next(a.file_name for a in d.attributes if isinstance(a, types.DocumentAttributeFilename))
        doc = {"id": d.id, "name": name, "mime": d.mime_type, "size": d.size, "file_reference": d.file_reference.decode(),
               "video": {"w": video_attr.w, "h": video_attr.h, "duration": video_attr.duration} if video_attr else None}
    forwarded = m.fwd_from.from_id.channel_id if m.fwd_from is not None else None
    return {"id": m.id, "peer": m.chat_id, "text": m.message, "date": m.date.isoformat(), "document": doc,
            "forwarded_from": fake.marked(forwarded) if forwarded is not None else None}


ERRORS = [(errors.FloodWaitError, "flood_wait"), (errors.FileReferenceExpiredError, "file_reference_expired"),
          (errors.OffsetInvalidError, "offset_invalid"), (errors.LimitInvalidError, "limit_invalid"),
          (errors.MessageIdInvalidError, "message_id_invalid"), (errors.MessageNotModifiedError, "message_not_modified"),
          (errors.ChannelInvalidError, "channel_invalid"), (errors.ChannelPrivateError, "channel_private"),
          (errors.AuthKeyUnregisteredError, "auth_key_unregistered"), (errors.MediaEmptyError, "media_empty"),
          (ConnectionError, "connection"), (ValueError, "not_found")]


def plain_error(exc: Exception) -> dict:
    kind = next(k for cls, k in ERRORS if isinstance(exc, cls))
    return {"error": kind, "seconds": exc.seconds} if kind == "flood_wait" else {"error": kind}


async def call(tg: fake.FakeTelegram, c: dict):
    op = c["op"]
    if op == "me":
        me = await tg.get_me()
        return {"id": me.id, "username": me.username, "premium": me.premium}
    if op == "entity":
        e = await tg.get_entity(c["peer"])
        return {"id": e.id, "title": e.title}
    if op == "messages":
        return [plain_message(m) for m in await tg.get_messages(c["peer"], ids=list(c["ids"]))]
    if op == "history":
        return [plain_message(m) for m in await tg.get_messages(c["peer"], c["limit"], offset_id=c["offset_id"])]
    if op == "send":
        upload = fake.FakeUpload(c["name"], c["size"], c["mime"], c.get("video"))
        return plain_message(await tg.send_file(c["peer"], upload, caption=c["caption"]))
    if op == "edit":
        return plain_message(await tg.edit_message(c["peer"], c["id"], c["text"]))
    if op == "forward":
        return [plain_message(m) for m in await tg.forward_messages(c["to"], list(c["ids"]), from_peer=c["from"])]
    if op == "delete":
        return {"deleted": sum(r.pts_count for r in await tg.delete_messages(c["peer"], list(c["ids"])))}
    if op == "get_file":
        doc_id = int(c["document"])
        reference = c["reference"].encode() if "reference" in c else (tg.reference(doc_id) if doc_id in tg.documents else b"")
        location = types.InputDocumentFileLocation(id=doc_id, access_hash=int(c.get("access_hash", fake.ACCESS_HASH)), file_reference=reference,
                                                   thumb_size="")
        return fake.digest(tg.get_file(location, int(c["offset"]), int(c["limit"])))
    raise ValueError(op)


def run_case(case: dict) -> dict:
    tg = fake.FakeTelegram(json.loads(json.dumps(case["world"])))

    async def go():
        out = []
        for c in case["calls"]:
            try:
                out.append({"call": c, "answer": await call(tg, c)})
            except Exception as exc:  # every error the fake raises is one Telegram (or Telethon) raises
                out.append({"call": c, "answer": plain_error(exc)})
        return out

    results = asyncio.run(go())
    return {"name": case["name"], "world": case["world"], "results": results, "calls": dict(sorted(tg.calls.items()))}


def build() -> str:
    names = [c["name"] for c in CASES]
    assert len(names) == len(set(names)), "case names must be unique"
    return json.dumps({"cases": [run_case(c) for c in CASES]}, indent=1, sort_keys=True) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text() != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_fake_telegram_vectors.py")
        print("up to date")
        return
    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(text)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
