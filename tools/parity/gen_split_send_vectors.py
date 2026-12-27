"""Record the split upload (`engines/telegram_sender.py`, `send_split_local_video`) through the fake Telegram, for
`ax_telegram::split_send`.

FFmpeg and FFprobe are stood in for: the split cuts the source's bytes into parts of the volume limit (named as FFmpeg's parts are,
`stem.partNN.ext`), and the probe answers each part's facts from the case, or fails. The upload policy is the case's (a small safe
limit, so a few megabytes are "too large"). Each case keeps the answer (the parts, the first part's message, the group's id, the
whole video's name, size and type) or the error, the calls made, what each send asked for, the status messages, the pauses, what the
timer was told, the parts told to the callback and the messages left in the channel.

`crates/ax-telegram/tests/split_send.rs` replays them on the Rust fake.

    python tools/parity/gen_split_send_vectors.py            # rewrite the cases
    python tools/parity/gen_split_send_vectors.py --check    # fail when they are out of date (CI)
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

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "split_send_cases.json"

from fake_telegram import FakeTelegram, progress_shape  # noqa: E402

from telegram_archive.core import split_files, upload_limits  # noqa: E402
from telegram_archive.engines import telegram_sender as ts  # noqa: E402
from telegram_archive.engines import transfer_timing, uploader  # noqa: E402

TARGET = -1001000000007
WORLD = {"channels": [{"id": TARGET, "title": "Big", "messages": [{"id": 1, "text": "first"}]}]}
SAFE = 1_000_000
SIZE = 2_600_000
PROBE = {"width": 1920, "height": 1080, "duration": 600.4, "audio_codec": "aac"}


def content(name: str, size: int) -> bytes:
    seed = sum(name.encode())
    return bytes((seed + i * 11 + (i >> 9)) & 0xFF for i in range(size))


def f(method: str, call: int, error: str, **extra) -> dict:
    return {"method": method, "call": call, "error": error, **extra}


CASES = [
    {"label": "three parts"},
    {"label": "smaller parts asked", "max_part": 700_000},
    {"label": "parts larger than the limit asked", "max_part": 5_000_000},
    {"label": "not too large", "size": 900_000},
    {"label": "no source", "file": None},
    {"label": "an empty source", "size": 0},
    {"label": "a negative part size", "max_part": -1},
    {"label": "the name from the path", "file_name": ""},
    {"label": "an unsafe name", "file_name": "dir/.."},
    {"label": "a name with a folder", "file_name": "folder/Holiday.MOV"},
    {"label": "an unknown channel", "peer": -1009999999999},
    {"label": "the split failing", "split": "FFmpeg could not cut the video"},
    {"label": "the probe failing", "probe": None},
    {"label": "a probe without sound", "probe": {"width": 640, "height": 0, "duration": 2.5}},
    {"label": "no id for part 2", "faults": [f("send_media", 2, "no_id")]},
    {"label": "part 2 never posted", "faults": [f("send_media", 2, "phantom")]},
    {"label": "part 3 failing", "faults": [f("send_media", c, "connection") for c in (3, 4, 5)]},
    {"label": "the answer to part 1 lost", "faults": [f("send_media", 1, "lost")]},
    {"label": "a FloodWait on part 1", "faults": [f("send_media", 1, "flood_wait", seconds=7)]},
    {"label": "the callback failing on part 2", "callback_fails": 2},
    {"label": "a part's size misreported", "misreport_part": 2},
    {"label": "the total misreported", "misreport_total": True},
    {"label": "an avi", "file": "film.avi"},
    {"label": "a caption with markup", "caption": "<b>Big</b> one &amp; only"},
    {"label": "a request id drawn as 0", "bits": [5000, 0, 5001, 9, 5002, 10]},
    {"label": "the check failing on part 2", "faults": [f("get_messages", 2, "connection")]},
    {"label": "a new group id", "group": None},
    {"label": "exactly the safe limit", "size": SAFE},
    {"label": "no part size asked", "max_part": 0},
    {"label": "an account with no safe limit", "safe": 0},
    {"label": "the first part gone at the end", "faults": [f("get_messages", 4, "connection")]},
    {"label": "a probe without width", "probe": {"width": 0, "height": 720, "duration": 9.5, "audio_codec": "opus"}},
    {"label": "a FloodWait on an upload part", "faults": [f("save_file_part", 2, "flood_wait", seconds=5)]},
    {"label": "a source that is not a video", "file": "raw.txt"},
]


async def run(case: dict, folder: Path) -> dict:
    fake = FakeTelegram({**WORLD, "faults": case.get("faults", [])})
    bits = iter(case["bits"] + list(range(20000, 20100))) if case.get("bits") else itertools.count(1001)
    sleeps: list[float] = []
    told: list[list] = []
    statuses: list[list] = []
    told_parts: list[dict] = []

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

    async def policy(_client):
        safe = case.get("safe", SAFE)
        return upload_limits.UploadPolicy(premium=False, telegram_limit_bytes=safe + 100, safe_limit_bytes=safe)

    def split(source, staging, limit, logical_filename=None):
        if case.get("split"):
            raise split_files.SplitFileError(case["split"])
        data = Path(source).read_bytes()
        volumes = []
        for n, at in enumerate(range(0, len(data), int(limit)), start=1):
            p = Path(staging) / split_files._playable_part_telegram_name(logical_filename, n)
            p.write_bytes(data[at:at + int(limit)])
            size = p.stat().st_size + (1 if case.get("misreport_part") == n else 0)
            volumes.append(split_files.SplitVolume(index=n, path=p, size=size))
        total = len(data) + (1 if case.get("misreport_total") else 0)
        return split_files.SplitVolumeSet(logical_filename=logical_filename, volumes=tuple(volumes), total_size=total)

    def probe(_ffprobe, _path):
        if "probe" in case and case["probe"] is None:
            raise RuntimeError("ffprobe failed")
        return dict(case.get("probe") or PROBE)

    def callback(part):
        told_parts.append({"part_index": part.part_index, "message_id": part.message_id, "logical_filename": part.logical_filename,
                           "telegram_filename": part.telegram_filename, "size_bytes": part.size_bytes})
        if case.get("callback_fails") == part.part_index:
            raise RuntimeError("the delivery could not be saved")

    builtin = mimetypes.MimeTypes()
    saved = (asyncio.sleep, transfer_timing.TIMER, time.monotonic, ts.secrets.randbits, mimetypes.guess_type, upload_limits.get_upload_policy,
             split_files.split_video_into_playable_parts, uploader.probe, uploader.ffmpeg_tools)
    asyncio.sleep, transfer_timing.TIMER, time.monotonic, ts.secrets.randbits = sleep, Timer(), (lambda: 100.0), (lambda n: next(bits))
    mimetypes.guess_type, upload_limits.get_upload_policy = builtin.guess_type, policy
    split_files.split_video_into_playable_parts, uploader.probe, uploader.ffmpeg_tools = split, probe, (lambda: ("ffmpeg", "ffprobe"))
    ts._UPLOAD_LEDGER.clear()
    try:
        name = case.get("file", "movie.mp4")
        source = folder / (name or "absent.mp4")
        if name:
            source.write_bytes(content(name, case.get("size", SIZE)))
        r = await ts.send_split_local_video(
            fake, case.get("peer", TARGET), source, caption=case.get("caption", "Movie"), file_name=case.get("file_name", name),
            status_callback=status, progress_callback=on_progress, max_part_bytes=case.get("max_part", SAFE), group_id=case.get("group", "group-1"),
            part_callback=callback)
        group = r.group_id if case.get("group", "group-1") else {"length": len(r.group_id), "hex": all(c in "0123456789abcdef" for c in r.group_id)}
        result = {"ok": {"parts": [{"part_index": p.part_index, "message_id": p.message_id, "logical_filename": p.logical_filename,
                                    "telegram_filename": p.telegram_filename, "size_bytes": p.size_bytes} for p in r.parts],
                         "primary": r.primary_message.id, "group_id": group, "logical_filename": r.logical_filename, "total_size": r.total_size,
                         "mime_type": r.mime_type}}
    except Exception as exc:  # noqa: BLE001 - the error is what is recorded
        result = {"error": type(exc).__name__, "text": str(exc).replace(str(folder), "<folder>")}
    finally:
        (asyncio.sleep, transfer_timing.TIMER, time.monotonic, ts.secrets.randbits, mimetypes.guess_type, upload_limits.get_upload_policy,
         split_files.split_video_into_playable_parts, uploader.probe, uploader.ffmpeg_tools) = saved
    out = {**case, "result": result, "calls": dict(sorted(fake.calls.items())), "sent": fake.sent, "statuses": statuses, "progress": progress_shape(progress),
           "sleeps": sleeps,
           "told": told, "told_parts": told_parts, "left": sorted(fake.channels[TARGET]["messages"]), "kept": len(ts._UPLOAD_LEDGER)}
    ts._UPLOAD_LEDGER.clear()
    return out


async def record() -> dict:
    out = []
    for case in CASES:
        with tempfile.TemporaryDirectory() as tmp:
            out.append(await run(case, Path(tmp)))
    return {"world": WORLD, "safe": SAFE, "size": SIZE, "probe": PROBE, "cases": out}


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
