"""Record the sender's public send operations (`engines/telegram_sender.py`: `send_local_thumbnail_document`, `send_local_video_with_cover`,
`verify_video_cover_message`, `send_existing_video_with_cover`) through the fake Telegram, for `ax_telegram::local_send`.

Each case builds a fake Telegram with its faults, writes the files it sends, and runs one operation, keeping the answer (the message:
its id, file name, size, type, video, caption and cover) or the error, the calls made, the status messages, the pauses (`asyncio.sleep`
records them and returns at once), what the transfer timer was told, the messages left in the channel and the ledger's size. The random
bits (`secrets.randbits`) come from a counter and the clock (`time.monotonic`) stands still; `mimetypes` uses Python's own table only,
as `ax_telegram::split::guess_mime` does.

`crates/ax-telegram/tests/local_send.rs` replays them on the Rust fake.

    python tools/parity/gen_local_send_vectors.py            # rewrite the cases
    python tools/parity/gen_local_send_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import itertools
import json
import mimetypes
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools" / "tests"))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "local_send_cases.json"

from fake_telegram import FakeTelegram, progress_shape  # noqa: E402

from telegram_archive.core import internal_media  # noqa: E402
from telegram_archive.engines import telegram_sender as ts  # noqa: E402
from telegram_archive.engines import transfer_timing  # noqa: E402

TARGET = -1001000000005
SOURCE = -1001000000006
VIDEO = {"w": 640, "h": 360, "duration": 9.0}
WORLD = {
    "channels": [
        {"id": TARGET, "title": "Uploads", "messages": [
            {"id": 1, "text": "", "document": {"id": 7101, "name": "old.mp4", "mime": "video/mp4", "size": 5000, "video": VIDEO}},
            {"id": 2, "text": "note"},
            {"id": 3, "text": "", "document": {"id": 7102, "name": "clip.mp4", "mime": "video/mp4", "size": 1_200_000, "video": VIDEO}},
            {"id": 4, "text": "later"},
            {"id": 5, "text": "later still"},
        ]},
        {"id": SOURCE, "title": "Source", "messages": [
            {"id": 50, "text": "src", "document": {"id": 7150, "name": "movie.mp4", "mime": "video/mp4", "size": 9_000_000, "video": VIDEO}},
            {"id": 51, "text": "text only"},
        ]},
    ],
}

THUMB_SIZE = 300 * 1024
CLIP_SIZE = 1_200_000
META = {"width": 1280, "height": 720, "duration": 12.5, "audio_codec": "aac"}
CAPTION = "<b>Clip</b> &amp; more"


def content(name: str, size: int) -> bytes:
    seed = sum(name.encode())
    return bytes((seed + i * 13 + (i >> 10)) & 0xFF for i in range(size))


def thumb_bytes() -> bytes:
    return bytes((i * 5 + 3) & 0xFF for i in range(40 * 1024))


def f(method: str, call: int, error: str, **extra) -> dict:
    return {"method": method, "call": call, "error": error, **extra}


THUMBS = [
    {"label": "a sheet sent", "baseline": 3},
    {"label": "the watermark asked", "baseline": None},
    {"label": "no request id", "baseline": 3, "random_id": 0},
    {"label": "the name from the path", "baseline": 3, "file_name": ""},
    {"label": "a name with a folder", "baseline": 3, "file_name": "dir/other.jpg"},
    {"label": "the answer lost", "baseline": 3, "faults": [f("send_media", 1, "lost")]},
    {"label": "no id answered", "baseline": 3, "faults": [f("send_media", 1, "no_id")]},
    {"label": "nothing posted, no id", "baseline": 3, "faults": [f("send_media", 1, "phantom")]},
    {"label": "the send failing", "baseline": 3, "faults": [f("send_media", c, "connection") for c in (1, 2, 3)]},
    {"label": "the reconciliation failing", "baseline": 3,
     "faults": [f("send_media", c, "connection") for c in (1, 2, 3)] + [f("get_history", 1, "connection")]},
    {"label": "a missing file", "baseline": 3, "file": "absent.jpg"},
    {"label": "an unknown channel", "baseline": 3, "peer": -1009999999999},
    {"label": "a FloodWait", "baseline": 3, "faults": [f("send_media", 1, "flood_wait", seconds=4)]},
]

VIDEOS = [
    {"label": "a video sent"},
    {"label": "Telegram drops the cover", "faults": [f("send_media", 1, "uncovered")]},
    {"label": "the repaired cover not kept", "faults": [f("send_media", 1, "uncovered"), f("edit_media", 1, "unpersisted")]},
    {"label": "an expired upload", "faults": [f("send_media", 1, "file_part_missing")]},
    {"label": "expired twice", "faults": [f("send_media", c, "file_part_missing") for c in (1, 2)]},
    {"label": "the answer lost", "faults": [f("send_media", 1, "lost")]},
    {"label": "no id answered", "faults": [f("send_media", 1, "no_id")]},
    {"label": "nothing posted, no id", "faults": [f("send_media", 1, "phantom")]},
    {"label": "the send failing", "faults": [f("send_media", c, "connection") for c in (1, 2, 3)]},
    {"label": "no cover bytes", "thumb": False},
    {"label": "a missing file", "file": "absent.mp4"},
    {"label": "the watermark asked", "baseline": None},
    {"label": "the watermark unknown", "baseline": None, "faults": [f("get_history", 1, "connection")]},
    {"label": "a length probed", "meta": {"width": 1280, "height": 720}, "probe": {"duration": 7.5, "audio_codec": ""}},
    {"label": "a zero width given", "meta": {"width": 0, "height": 720, "duration": 3.5}, "probe": {"width": 1920, "duration": 99.0}},
    {"label": "the probe failing", "meta": {}, "probe": "ffprobe is missing"},
    {"label": "the cover upload failing", "faults": [f("upload_file", 1, "connection")]},
    {"label": "a FloodWait", "faults": [f("send_media", 1, "flood_wait", seconds=5)]},
    {"label": "a new request id", "random_id": None},
    {"label": "a negative request id", "random_id": -5},
    {"label": "a name given", "override": "  Renamed.mkv  "},
    {"label": "a blank name given", "override": "   "},
    {"label": "an older twin, no id", "baseline": 0, "faults": [f("send_media", 1, "no_id")]},
    {"label": "an avi", "file": "film.avi"},
    {"label": "plain caption", "caption": "plain"},
    {"label": "a width probed", "meta": {"height": 720, "duration": 3.5}, "probe": {"width": 1920}},
    {"label": "no sound, no streaming", "meta": {"width": 2, "height": 2, "duration": 2.5, "audio_codec": ""}, "streaming": False},
    {"label": "a type that is not video", "file": "clip.3gp"},
    {"label": "a name given with another type", "override": "other.avi"},
    {"label": "a FloodWait on a part", "faults": [{"method": "save_file_part", "part": 1, "call": 1, "error": "flood_wait", "seconds": 3}]},
    {"label": "a request id drawn as 0", "random_id": None, "bits": [5000, 0]},
    {"label": "a watermark ahead", "baseline": 10},
    {"label": "the send timing out, the lookup failing",
     "faults": [f("send_media", c, "timeout") for c in (1, 2, 3)] + [f("get_history", 1, "connection")]},
    {"label": "a lost answer and a new caption", "caption": "<i>new</i>", "faults": [f("send_media", 1, "lost")]},
]

EXISTING = [
    {"label": "sent again with its cover"},
    {"label": "Telegram drops the cover", "faults": [f("send_file", 1, "uncovered")]},
    {"label": "a message without a video", "source": 51},
    {"label": "a shared sheet refused", "shared": True, "faults": [f("upload_media", 1, "file_parts_invalid")]},
    {"label": "a shared sheet used", "shared": True},
    {"label": "the send failing", "faults": [f("send_file", c, "connection") for c in (1, 2, 3)]},
    {"label": "the check failing", "faults": [f("get_messages", 2, "connection")]},
]

VERIFY = [{"label": "with a cover", "message": 20, "cover": True}, {"label": "without", "message": 20, "cover": False},
          {"label": "not there", "message": 99, "cover": False}]


def shown(m) -> dict | None:
    if m is None:
        return None
    d = m.document
    cover = getattr(m.media, "video_cover", None)
    return {"id": m.id, "text": m.message, "name": ts._telegram_message_file_name(m), "size": int(m.file.size) if m.file else None,
            "mime": m.file.mime_type if m.file else None, "video": [m.file.width, m.file.height, m.file.duration] if m.video else None,
            "cover": cover.id if cover is not None else None, "document": d.id if d is not None else None}


def error(exc: BaseException, folder: Path) -> dict:
    return {"error": type(exc).__name__, "text": str(exc).replace(str(folder), "<folder>"),
            "message_id": getattr(exc, "message_id", None)}


async def run(step: str, case: dict, folder: Path) -> dict:
    world = {**WORLD, "faults": case.get("faults", [])}
    fake = FakeTelegram(world)
    bits = iter(case["bits"]) if case.get("bits") else itertools.count(1001)
    sleeps: list[float] = []
    told: list[list] = []
    statuses: list[list] = []

    async def sleep(seconds, *args, **kwargs):
        sleeps.append(float(seconds))

    class Timer:
        def flood(self, seconds):
            told.append(["flood", int(seconds)])

        def reuse(self, ok):
            told.append(["reuse", bool(ok)])

    def status(message, seconds):
        statuses.append([message, int(seconds)])

    progress: list[list] = []

    def on_progress(sent, total):
        progress.append([int(sent), int(total)])

    def probe(path):
        p = case.get("probe")
        if isinstance(p, str):
            raise RuntimeError(p)
        return dict(p or {})

    builtin = mimetypes.MimeTypes()
    saved = asyncio.sleep, transfer_timing.TIMER, time.monotonic, ts.secrets.randbits, mimetypes.guess_type, internal_media.probe
    asyncio.sleep, transfer_timing.TIMER, time.monotonic = sleep, Timer(), (lambda: 100.0)
    ts.secrets.randbits, mimetypes.guess_type, internal_media.probe = (lambda n: next(bits)), builtin.guess_type, probe
    ts._UPLOAD_LEDGER.clear()
    ts.CoverReuse.reset()
    before = {}
    try:
        peer = case.get("peer", TARGET)
        if step == "thumb":
            name = case.get("file", "sheet.jpg")
            if name != "absent.jpg":
                (folder / name).write_bytes(content(name, THUMB_SIZE))
            m = await ts.send_local_thumbnail_document(
                fake, peer, folder / name, file_name=case.get("file_name", "sheet.jpg"), message_random_id=case.get("random_id", 777),
                baseline_message_id=case.get("baseline"), progress_callback=on_progress)
        elif step == "video":
            name = case.get("file", "clip.mp4")
            if name != "absent.mp4":
                (folder / name).write_bytes(content(name, CLIP_SIZE))
            m = await ts.send_local_video_with_cover(
                fake, peer, folder / name, thumb_bytes() if case.get("thumb", True) else b"", caption=case.get("caption", CAPTION),
                status_callback=status, progress_callback=on_progress, video_meta=case.get("meta", META), file_name_override=case.get("override"),
                supports_streaming=case.get("streaming", True),
                message_random_id=case.get("random_id", 4242), baseline_message_id=case.get("baseline", 3))
        elif step == "existing":
            source = await fake.get_messages(SOURCE, ids=case.get("source", 50))
            shared = await ts.preupload_cover_file(fake, thumb_bytes()) if case.get("shared") else None
            before = dict(fake.calls)
            m = await ts.send_existing_video_with_cover(fake, TARGET, source, thumb_bytes(), "<b>Again</b>", cover_upload=shared)
        else:
            if case["cover"]:
                fake.photos.add(800999)
            fake.channels[TARGET]["messages"][20] = {"id": 20, "peer": TARGET, "date": "2026-01-02T00:00:00+00:00", "text": "",
                                                    "document": 7102, "forwarded_from": None, "cover": 800999 if case["cover"] else None}
            m = await ts.verify_video_cover_message(fake, await fake.get_input_entity(TARGET), case["message"])
        result = {"ok": shown(m)}
    except Exception as exc:  # noqa: BLE001 - the error is what is recorded
        result = error(exc, folder)
    finally:
        asyncio.sleep, transfer_timing.TIMER, time.monotonic, ts.secrets.randbits, mimetypes.guess_type, internal_media.probe = saved
    calls = {k: v - before.get(k, 0) for k, v in sorted(fake.calls.items()) if v - before.get(k, 0)}
    out = {**case, "result": result, "calls": calls, "sent": fake.sent, "statuses": statuses, "progress": progress_shape(progress), "sleeps": sleeps, "told": told,
           "left": sorted(fake.channels[TARGET]["messages"]), "kept": len(ts._UPLOAD_LEDGER), "reuse": ts.CoverReuse.enabled}
    ts._UPLOAD_LEDGER.clear()
    ts.CoverReuse.reset()
    return out


async def record() -> dict:
    out: dict[str, list] = {}
    for step, cases in (("thumb", THUMBS), ("video", VIDEOS), ("existing", EXISTING), ("verify", VERIFY)):
        out[step] = []
        for case in cases:
            with tempfile.TemporaryDirectory() as tmp:
                out[step].append(await run(step, case, Path(tmp)))
    return {"world": WORLD, "thumb_size": THUMB_SIZE, "clip_size": CLIP_SIZE, "meta": META, "caption": CAPTION, **out}


def main() -> int:
    text = json.dumps(asyncio.run(record()), sort_keys=True, indent=1, ensure_ascii=False) + "\n"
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
