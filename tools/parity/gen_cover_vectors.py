"""Record a video's custom cover and the search for an upload's message (`engines/telegram_sender.py`: `upload_was_refused`,
`preupload_cover_file`, `_register_cover_photo`, `_upload_cover_photo`, `_message_has_custom_cover`, `_telegram_message_file_name`,
`_matches_local_upload_message`, `_resolve_local_upload_message`, `_latest_message_id`, `_attach_local_video_cover`,
`ensure_local_video_cover`) through the fake Telegram, for `ax_telegram::cover`.

- `messages`: what Python reads off each message of a channel (its file name, a video, an image, a custom cover), and which of a set of
  expectations it matches;
- `resolve`: which message is the upload's, or the error when two are;
- `covers`: each case builds a fake Telegram with its faults and runs one cover step, keeping the answer (or the error), the calls made,
  the status messages, the pauses (`asyncio.sleep` records them and returns at once), the FloodWaits and refused reuses told to the timer,
  and whether reuse is still on.

`crates/ax-telegram/tests/cover.rs` replays them on the Rust fake.

    python tools/parity/gen_cover_vectors.py            # rewrite the cases
    python tools/parity/gen_cover_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools" / "tests"))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "cover_cases.json"

from fake_telegram import FakeTelegram  # noqa: E402

from telegram_archive.engines import telegram_sender as ts  # noqa: E402
from telegram_archive.engines import transfer_timing  # noqa: E402

PEER = -1001000000001
VIDEO = {"w": 1280, "h": 720, "duration": 30.0}


def doc(i: int, name: str, mime: str, size: int, video=None) -> dict:
    return {"id": i, "name": name, "mime": mime, "size": size, "video": video}


MESSAGES = [
    {"id": 10, "text": "caption A", "document": doc(7001, "clip.mp4", "video/mp4", 3000, VIDEO)},
    {"id": 11, "text": "", "document": doc(7002, "clip.mp4", "video/mp4", 4000, VIDEO)},
    {"id": 12, "text": "x", "document": doc(7003, "Holiday Clip.MKV", "application/octet-stream", 5555)},
    {"id": 13, "text": "", "document": doc(7004, "picture.JPG", "image/jpeg", 100)},
    {"id": 14, "text": "", "document": doc(7005, "sheet.webp", "application/octet-stream", 200)},
    {"id": 15, "text": "only text"},
    {"id": 16, "text": "  caption B  ", "document": doc(7006, "other.ts", "video/mp2t", 6000)},
    {"id": 17, "text": "", "cover": 555, "document": doc(7007, "clip.mp4", "video/mp4", 7000, VIDEO)},
    {"id": 18, "text": "", "document": doc(7008, "noext", " VIDEO/MP4 ", 8000)},
    {"id": 19, "text": "", "document": doc(7009, "C:\\dir\\clip.mp4", "application/octet-stream", 9000)},
    {"id": 20, "text": "", "document": doc(7010, "folder/clip.mp4", "application/octet-stream", 3000)},
    {"id": 21, "text": "", "document": doc(7011, " spaced.MOV ", "", 9100)},
    {"id": 22, "text": "", "document": doc(7012, "cover.png", "", 50)},
    {"id": 23, "text": "", "document": doc(7013, "clip.mp4.jpg", "image/jpeg", 60)},
    {"id": 24, "text": "", "document": doc(7014, "", "video/mp4", 3000, VIDEO)},
    {"id": 25, "text": "", "document": doc(7015, "dir/trailing/", "video/mp4", 9200)},
    {"id": 26, "text": "", "document": doc(7016, "attribute only", "application/octet-stream", 9300, VIDEO)},
    {"id": 27, "text": "", "document": doc(7017, "Straße.mp4", "video/mp4", 9400)},
    {"id": 28, "text": "", "document": doc(7018, "日本", "video/mp4", 9500)},
    {"id": 29, "text": "", "document": doc(7019, " pic.jpg ", "application/octet-stream", 9600)},
]

WORLD = {"channels": [{"id": PEER, "title": "Uploads", "messages": MESSAGES}, {"id": -1001000000002, "title": "Empty", "messages": []}]}

EXPECTATIONS = [
    {"file_name": "clip.mp4", "baseline": 0}, {"file_name": "CLIP.MP4", "baseline": 0}, {"file_name": "clip.mp4", "baseline": 17},
    {"file_name": "/tmp/up/clip.mp4", "baseline": 0}, {"file_name": "clip.ts", "baseline": 0}, {"file_name": "holiday clip.mp4", "baseline": 0},
    {"file_name": "elsewhere.mp4", "baseline": 0, "size": 3000}, {"file_name": "elsewhere.mp4", "baseline": 0, "size": 0},
    {"file_name": "clip.mp4", "baseline": 0, "caption": "caption A"}, {"file_name": "clip.mp4", "baseline": 0, "caption": "other"},
    {"file_name": "other.ts", "baseline": 0, "caption": "caption B"}, {"file_name": "picture.jpg", "baseline": 0, "image": True},
    {"file_name": "picture.jpg", "baseline": 0}, {"file_name": "sheet.webp", "baseline": 0, "image": True},
    {"file_name": "cover.png", "baseline": 0, "image": True}, {"file_name": "clip.mp4.jpg", "baseline": 0, "image": True},
    {"file_name": "clip.mp4", "baseline": 0, "image": True}, {"file_name": "noext", "baseline": 0}, {"file_name": "spaced.mov", "baseline": 0},
    {"file_name": "C:\\dir\\clip.mp4", "baseline": 0}, {"file_name": "", "baseline": 0}, {"file_name": "", "baseline": 0, "size": 3000},
    {"file_name": "only text", "baseline": 0}, {"file_name": "clip.mp4", "baseline": -5},
    {"file_name": "trailing", "baseline": 0}, {"file_name": "attribute only", "baseline": 0}, {"file_name": "STRASSE.MP4", "baseline": 0},
    {"file_name": "中文", "baseline": 0}, {"file_name": "pic.jpg", "baseline": 0, "image": True},
]

RESOLVE = [
    {"file_name": "clip.mp4", "baseline": 9}, {"file_name": "clip.mp4", "baseline": 17}, {"file_name": "clip.mp4", "baseline": 20},
    {"file_name": "/x/Holiday Clip.mkv", "baseline": 0}, {"file_name": "picture.jpg", "baseline": 0, "image": True},
    {"file_name": "nothing.mp4", "baseline": 0}, {"file_name": "clip.mp4", "baseline": 0, "caption": "caption A", "size": 3000},
    {"file_name": "x.mp4", "baseline": 0, "size": 3000},
]

THUMB_SIZE = 700 * 1024


def thumb() -> bytes:
    return bytes((i * 7 + (i >> 8)) & 0xFF for i in range(THUMB_SIZE))


COVERS = [
    {"label": "a cover already there", "step": "ensure", "message": 17, "faults": []},
    {"label": "a cover made", "step": "ensure", "message": 11, "faults": []},
    {"label": "a message that is not there", "step": "ensure", "message": 99, "faults": []},
    {"label": "a FloodWait while registering", "step": "ensure", "message": 11,
     "faults": [{"method": "upload_media", "call": 1, "error": "flood_wait", "seconds": 5}]},
    {"label": "Telegram does not keep the cover", "step": "ensure", "message": 11, "faults": [{"method": "edit_media", "call": 1, "error": "unpersisted"}]},
    {"label": "not modified, and no cover", "step": "ensure", "message": 11,
     "faults": [{"method": "edit_media", "call": 1, "error": "message_not_modified"}]},
    {"label": "the upload refused three times", "step": "ensure", "message": 11,
     "faults": [{"method": "upload_media", "call": c, "error": "file_parts_invalid"} for c in (1, 2, 3)]},
    {"label": "a message without a video", "step": "ensure", "message": 15, "faults": []},
    {"label": "the edit retried", "step": "ensure", "message": 11,
     "faults": [{"method": "edit_media", "call": c, "error": "connection"} for c in (1, 2)]},
    {"label": "an unknown channel", "step": "ensure", "message": 11, "peer": -1009999999999, "faults": []},
    {"label": "a shared sheet used", "step": "upload_shared", "faults": []},
    {"label": "a shared sheet refused", "step": "upload_shared", "faults": [{"method": "upload_media", "call": 1, "error": "file_parts_invalid"}]},
    {"label": "a shared sheet's other fault", "step": "upload_shared",
     "faults": [{"method": "upload_media", "call": c, "error": "connection"} for c in (1, 2, 3)]},
    {"label": "no sharing when reuse is off", "step": "preupload_off", "faults": []},
    {"label": "no sheet to share", "step": "preupload_empty", "faults": []},
    {"label": "the sheet upload fails", "step": "preupload", "faults": [{"method": "upload_file", "call": 1, "error": "connection"}]},
]

REFUSALS = [
    ("FilePartsInvalidError", "The number of file parts is invalid"), ("RPCError", "FILE_ID_INVALID"), ("RPCError", "file part 3 missing"),
    ("BadRequestError", "MEDIA_INVALID"), ("RPCError", "Image process failed"), ("RPCError", "the file was ALREADY USED"),
    ("FileReferenceExpiredError", ""), ("ConnectionError", "reset"), ("FloodWaitError", "A wait of 5 seconds is required"),
    ("RPCError", "FILE_REFERENCE_EMPTY"), ("RPCError", "file reference"), ("MessageNotModifiedError", ""), ("ImageProcessFailedError", ""),
]


def facts(m) -> dict:
    return {"file_name": ts._telegram_message_file_name(m), "cover": ts._message_has_custom_cover(m)}


def expectation_args(e: dict) -> dict:
    return {"file_name": e["file_name"], "baseline_message_id": e["baseline"], "caption_text": e.get("caption", ""),
            "image": e.get("image", False), "expected_size": e.get("size")}


def error(exc: BaseException) -> dict:
    return {"error": type(exc).__name__, "text": str(exc)}


async def run_cover(case: dict) -> dict:
    fake = FakeTelegram({**WORLD, "faults": case["faults"]})
    sleeps: list[float] = []
    told: list[list] = []
    statuses: list[str] = []

    async def sleep(seconds, *args, **kwargs):
        sleeps.append(float(seconds))

    class Timer:
        def flood(self, seconds):
            told.append(["flood", int(seconds)])

        def reuse(self, ok):
            told.append(["reuse", bool(ok)])

    def status(message, seconds):
        statuses.append(message)

    saved = asyncio.sleep, transfer_timing.TIMER
    asyncio.sleep, transfer_timing.TIMER = sleep, Timer()
    ts.CoverReuse.reset()
    sheet = thumb()
    try:
        peer = case.get("peer", PEER)
        if case["step"] == "ensure":
            try:
                m = await ts.ensure_local_video_cover(fake, peer, case["message"], sheet, status_callback=status)
                result = {"ok": {"id": m.id, "cover": m.media.video_cover.id}}
            except Exception as exc:  # noqa: BLE001 - the error is what is recorded
                result = {**error(exc), "message_id": getattr(exc, "message_id", None)}
        else:
            entity = await fake.get_input_entity(peer)
            fake.calls.clear()
            if case["step"] == "preupload_off":
                ts.CoverReuse.enabled = False
            uploaded = await ts.preupload_cover_file(fake, b"" if case["step"] == "preupload_empty" else sheet)
            result = {"preuploaded": None if uploaded is None else {"id": uploaded.id, "parts": uploaded.parts, "name": uploaded.name,
                                                                    "md5": uploaded.md5_checksum}}
            if case["step"] == "upload_shared":
                try:
                    photo = await ts._upload_cover_photo(fake, entity, sheet, status_callback=status, uploaded=uploaded)
                    result["ok"] = {"photo": photo.id}
                except Exception as exc:  # noqa: BLE001
                    result.update(error(exc))
    finally:
        asyncio.sleep, transfer_timing.TIMER = saved
    out = {**case, "result": result, "calls": dict(sorted(fake.calls.items())), "statuses": statuses, "sleeps": sleeps, "told": told,
           "reuse": ts.CoverReuse.enabled}
    ts.CoverReuse.reset()
    return out


async def record() -> dict:
    fake = FakeTelegram(WORLD)
    found = await fake.get_messages(PEER, ids=[m["id"] for m in MESSAGES])
    messages = []
    for m in found:
        matches = [ts._matches_local_upload_message(m, **expectation_args(e)) for e in EXPECTATIONS]
        messages.append({"id": m.id, **facts(m), "matches": matches})
    resolve = []
    for r in RESOLVE:
        try:
            got = await ts._resolve_local_upload_message(fake, PEER, **{k: v for k, v in expectation_args(r).items()})
            resolve.append({**r, "found": None if got is None else got.id})
        except RuntimeError as exc:
            resolve.append({**r, **error(exc)})
    latest = {"uploads": await ts._latest_message_id(fake, PEER), "empty": await ts._latest_message_id(fake, -1001000000002)}
    return {
        "world": WORLD,
        "expectations": EXPECTATIONS,
        "messages": messages,
        "resolve": resolve,
        "latest": latest,
        "refusals": [{"class": c, "text": t, "refused": ts.upload_was_refused(type(c, (Exception,), {})(t))} for c, t in REFUSALS],
        "thumb_size": THUMB_SIZE,
        "covers": [await run_cover(c) for c in COVERS],
    }


def main() -> int:
    cases = asyncio.run(record())
    text = json.dumps(cases, sort_keys=True, indent=1, ensure_ascii=False) + "\n"
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            print(f"{OUT.relative_to(ROOT)} is out of date: run python {Path(__file__).relative_to(ROOT)}")
            return 1
        print("up to date")
        return 0
    OUT.write_text(text, encoding="utf-8")
    print(f"wrote {OUT}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
