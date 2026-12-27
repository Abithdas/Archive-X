"""Record the Telegram half of the delivery facade (`engines/delivery_pipeline.py`, with `media_utils.upload_thumbnail_document` and
`verify_destination_pair`) through the fake Telegram, for `ax_telegram::delivery_pipeline`.

Four sections:

* `pairs`: `verify_destination_pair` (and `verify_delivery`) on a channel of videos, image documents and others, the answer and the calls;
* `splits`: `verify_split_delivery` of split checkpoints against volumes in the channel, and `split_verification_is_definite_failure`
  of each reason;
* `publishes`: `publish_snapshot` of a contact sheet, as a plain document or, with a request id, reconciled; the answer, the calls, the
  pauses and the messages left;
* `sends`: `send_local_video` by the oversized-file policy. The upload policy is the case's (a small safe limit); FFmpeg is stood in for:
  the split cuts the bytes into parts of the limit, the probe answers fixed facts, and the optimizer writes a file of the case's size,
  or fails.

`crates/ax-telegram/tests/delivery_pipeline.rs` replays them on the Rust fake.

    python tools/parity/gen_delivery_vectors.py            # rewrite the cases
    python tools/parity/gen_delivery_vectors.py --check    # fail when they are out of date (CI)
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

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "delivery_cases.json"

from fake_telegram import FakeTelegram, progress_shape  # noqa: E402

from telegram_archive.core import size_optimizer, split_files, upload_limits  # noqa: E402
from telegram_archive.engines import delivery_pipeline as dp  # noqa: E402
from telegram_archive.engines import telegram_sender as ts  # noqa: E402
from telegram_archive.engines import transfer_timing, uploader  # noqa: E402

DST = -1001000000010
VIDEO = {"w": 1920, "h": 1080, "duration": 60.0}
LONG = "A Very Long Holiday Film Title That Telegram Shortens [Site](720P) Part One.mp4"


def doc(i: int, name: str, mime: str, size: int = 1000, video: dict | None = None) -> dict:
    d = {"id": 9000 + i, "name": name, "mime": mime, "size": size}
    if video:
        d["video"] = video
    return d


WORLD = {"channels": [{"id": DST, "title": "Library", "messages": [
    {"id": 1, "text": "hello"},
    {"id": 2, "text": "", "document": doc(2, "Movie One.mp4", "video/mp4", 5000, VIDEO), "cover": 800500},
    {"id": 3, "text": "", "document": doc(3, "Movie One.mp4.jpg", "image/jpeg", 300)},
    {"id": 4, "text": "", "document": doc(4, "Movie One.mp4", "video/mp4", 5000, VIDEO)},
    {"id": 5, "text": "", "document": doc(5, "notes.pdf", "application/pdf")},
    {"id": 6, "text": "", "document": doc(6, "Other.jpg", "image/jpeg")},
    {"id": 7, "text": "", "document": doc(7, "A Very Long Holiday Film Title That Telegram Shortens Site720P", "video/mp4", 5000, VIDEO), "cover": 800501},
    {"id": 8, "text": "", "document": doc(8, "", "image/png")},
    {"id": 9, "text": "", "document": doc(9, "  Movie One.mp4  ", "application/octet-stream", 5000)},
    {"id": 10, "text": "", "document": doc(10, "A Very Long Holiday Film Title That Telegram.jpg", "image/jpeg")},
    {"id": 11, "text": "", "document": doc(11, "cover.webp", "application/octet-stream")},
    {"id": 20, "text": "", "document": doc(20, "Movie.part01.mp4", "video/mp4", 1000, VIDEO)},
    {"id": 21, "text": "", "document": doc(21, "Movie.part02.mp4", "video/mp4", 800, VIDEO)},
    {"id": 22, "text": "", "document": doc(22, "Movie.mp4.001", "application/octet-stream", 500)},
    {"id": 23, "text": "", "document": doc(23, "Movie.mp4.002", "application/octet-stream", 300)},
    {"id": 24, "text": "", "document": doc(24, "Other.part02.mp4", "video/mp4", 800, VIDEO)},
    {"id": 30, "text": "", "document": doc(30, "A Very Long Holiday Film", "video/mp4", 5000, VIDEO)},
    {"id": 31, "text": "", "document": doc(31, "A Very Long Holiday Fi.mp4", "video/mp4", 5000, VIDEO)},
]}]}


def f(method: str, call: int, error: str, **extra) -> dict:
    return {"method": method, "call": call, "error": error, **extra}


PAIRS = [
    {"label": "a good pair", "video": 2, "thumb": 3, "name": "Movie One.mp4"},
    {"label": "no name asked", "video": 2, "thumb": 6, "name": ""},
    {"label": "the video gone", "video": 99, "thumb": 3, "name": "Movie One.mp4"},
    {"label": "the thumbnail gone", "video": 2, "thumb": 98, "name": "Movie One.mp4"},
    {"label": "a text as the video", "video": 1, "thumb": 3, "name": "Movie One.mp4"},
    {"label": "a text allowed as the video", "video": 1, "thumb": 3, "name": "", "native": False},
    {"label": "no cover", "video": 4, "thumb": 5, "name": "Movie One.mp4", "cover": True},
    {"label": "no cover asked for", "video": 4, "thumb": 6, "name": "Movie One.mp4"},
    {"label": "another name", "video": 2, "thumb": 3, "name": "Movie Two.mp4"},
    {"label": "the name shortened", "video": 7, "thumb": 10, "name": LONG, "cover": True},
    {"label": "the thumbnail's name shortened too far", "video": 7, "thumb": 6, "name": LONG},
    {"label": "a thumbnail that is not an image", "video": 2, "thumb": 5, "name": "Movie One.mp4"},
    {"label": "a thumbnail before the video", "video": 4, "thumb": 3, "name": "Movie One.mp4"},
    {"label": "the same message", "video": 3, "thumb": 3, "name": "", "native": False},
    {"label": "a thumbnail without a name", "video": 2, "thumb": 8, "name": "Movie One.mp4"},
    {"label": "a thumbnail named by its extension", "video": 2, "thumb": 11, "name": "Movie One.mp4"},
    {"label": "the thumbnail's name another", "video": 2, "thumb": 6, "name": "Movie One.mp4"},
    {"label": "a name in spaces", "video": 9, "thumb": 10, "name": "Movie One.mp4", "native": False},
    {"label": "a name of punctuation", "video": 2, "thumb": 3, "name": "!!!"},
    {"label": "a name with a folder", "video": 2, "thumb": 3, "name": "dir/Movie One.mp4"},
    {"label": "a name with a folder, the thumbnail another", "video": 2, "thumb": 6, "name": "dir/Movie One.mp4"},
    {"label": "shortened to 24 letters", "video": 30, "thumb": 31, "name": LONG, "native": False},
    {"label": "shortened to 20 letters", "video": 31, "thumb": 30, "name": LONG, "native": False},
    {"label": "the video read failing", "video": 2, "thumb": 3, "name": "Movie One.mp4", "faults": [f("get_messages", 1, "connection")]},
    {"label": "the thumbnail read failing", "video": 2, "thumb": 3, "name": "Movie One.mp4", "faults": [f("get_messages", 2, "connection")]},
    {"label": "an unknown channel", "peer": -1009999999999, "video": 2, "thumb": 3, "name": ""},
    {"label": "verify_delivery", "kind": "delivery", "video": 2, "thumb": 3, "name": "Movie One.mp4"},
    {"label": "verify_delivery without a cover", "kind": "delivery", "video": 4, "thumb": 6, "name": "Movie One.mp4"},
]


def part(index, mid, name, size):
    return {"part_index": index, "message_id": mid, "telegram_filename": name, "size_bytes": size}


GOOD = [part(1, 20, "Movie.part01.mp4", 1000), part(2, 21, "Movie.part02.mp4", 800)]
SPLITS = [
    {"label": "two playable parts", "data": {"logical_filename": "Movie.mp4", "total_size": 1800, "parts": GOOD}},
    {"label": "the parts out of order", "data": {"logical_filename": "Movie.mp4", "total_size": 1800, "parts": GOOD[::-1]}},
    {"label": "older volumes", "data": {"logical_filename": "Movie.mp4", "total_size": 800,
                                        "parts": [part(1, 22, "Movie.mp4.001", 500), part(2, 23, "Movie.mp4.002", 300)]}},
    {"label": "the name with a folder", "data": {"logical_filename": "dir/Movie.mp4", "total_size": 1800, "parts": GOOD}},
    {"label": "no name", "data": {"total_size": 1800, "parts": GOOD}},
    {"label": "no parts", "data": {"logical_filename": "Movie.mp4", "total_size": 1800, "parts": []}},
    {"label": "no total", "data": {"logical_filename": "Movie.mp4", "parts": GOOD}},
    {"label": "nothing", "data": None},
    {"label": "a part missing", "data": {"logical_filename": "Movie.mp4", "total_size": 1800, "parts": GOOD[1:]}},
    {"label": "a part twice", "data": {"logical_filename": "Movie.mp4", "total_size": 1800, "parts": [GOOD[0], GOOD[0]]}},
    {"label": "a part without a number", "data": {"logical_filename": "Movie.mp4", "total_size": 1800,
                                                  "parts": [GOOD[0], {**GOOD[1], "part_index": None}]}},
    {"label": "numbers as text", "data": {"logical_filename": "Movie.mp4", "total_size": "1800",
                                          "parts": [{**GOOD[0], "part_index": "1", "message_id": "20"}, {**GOOD[1], "size_bytes": "800"}]}},
    {"label": "a number unreadable", "data": {"logical_filename": "Movie.mp4", "total_size": "lots", "parts": GOOD}},
    {"label": "a folder in the name, a part wrong", "data": {"logical_filename": "dir/Movie.mp4", "total_size": 1800,
                                                            "parts": [GOOD[0], {**GOOD[1], "telegram_filename": "x.bin"}]}},
    {"label": "a message id of empty text", "data": {"logical_filename": "Movie.mp4", "total_size": 1800, "parts": [GOOD[0], {**GOOD[1], "message_id": ""}]}},
    {"label": "no message id", "data": {"logical_filename": "Movie.mp4", "total_size": 1800, "parts": [GOOD[0], {**GOOD[1], "message_id": 0}]}},
    {"label": "no size", "data": {"logical_filename": "Movie.mp4", "total_size": 1800, "parts": [GOOD[0], {**GOOD[1], "size_bytes": 0}]}},
    {"label": "a part under another name", "data": {"logical_filename": "Movie.mp4", "total_size": 1800,
                                                    "parts": [GOOD[0], {**GOOD[1], "telegram_filename": "Other.part02.mp4"}]}},
    {"label": "a part gone", "data": {"logical_filename": "Movie.mp4", "total_size": 1800, "parts": [GOOD[0], {**GOOD[1], "message_id": 97}]}},
    {"label": "a part's name another in Telegram", "data": {"logical_filename": "Other.mp4", "total_size": 1800,
                                                            "parts": [part(1, 20, "Other.part01.mp4", 1000), part(2, 24, "Other.part02.mp4", 800)]}},
    {"label": "a part's size another", "data": {"logical_filename": "Movie.mp4", "total_size": 1800, "parts": [GOOD[0], {**GOOD[1], "size_bytes": 801}]}},
    {"label": "the total another", "data": {"logical_filename": "Movie.mp4", "total_size": 1801, "parts": GOOD}},
    {"label": "the read failing", "data": {"logical_filename": "Movie.mp4", "total_size": 1800, "parts": GOOD}, "faults": [f("get_messages", 2, "connection")]},
    {"label": "an unknown channel", "peer": -1009999999999, "data": {"logical_filename": "Movie.mp4", "total_size": 1800, "parts": GOOD}},
]
REASONS = ["", "  ", "All split volumes are present and verified", "  all split volumes are present and verified, twice",
           "Could not verify split volumes: ConnectionError: x", "could not verify split volumes: later", "Invalid split volume checkpoint for a",
           "Telegram split volume is missing: a (message 3)"]

PUBLISHES = [
    {"label": "a plain document"},
    {"label": "under the video's name", "file_name": "Movie One.jpg"},
    {"label": "under a name with a folder", "file_name": "dir/Movie One.jpg"},
    {"label": "a FloodWait waited out", "file_name": "Movie One.jpg", "faults": [f("send_file", 1, "flood_wait", seconds=30)]},
    {"label": "a FloodWait at the limit", "faults": [f("send_file", 1, "flood_wait", seconds=90)]},
    {"label": "a FloodWait too long", "faults": [f("send_file", 1, "flood_wait", seconds=91)]},
    {"label": "two FloodWaits", "faults": [f("send_file", 1, "flood_wait", seconds=3), f("send_file", 2, "flood_wait", seconds=3)]},
    {"label": "a failed send", "faults": [f("send_file", 1, "connection")]},
    {"label": "no sheet", "file_name": "Movie One.jpg", "file": None},
    {"label": "an unknown channel", "peer": -1009999999999},
    {"label": "with a request id", "file_name": "Movie One.jpg", "random_id": 4242, "baseline": 24},
    {"label": "with a request id and no name", "random_id": 4242, "baseline": 24},
    {"label": "with a request id and no baseline", "file_name": "Movie One.jpg", "random_id": 4242},
    {"label": "with a request id of 0", "file_name": "Movie One.jpg", "random_id": 0},
    {"label": "with a request id, the answer lost", "file_name": "Movie One.jpg", "random_id": 4242, "baseline": 24,
     "faults": [f("send_media", 1, "lost")]},
]

SAFE = 1_000_000
META = {"width": 1280, "height": 720, "duration": 12.5, "audio_codec": "aac"}
PROBE = {"width": 1920, "height": 1080, "duration": 600.4, "audio_codec": "aac"}
SENDS = [
    {"label": "within the limit"},
    {"label": "at the limit", "size": SAFE},
    {"label": "within the limit, Skip chosen", "policy": "skip"},
    {"label": "above the limit, Skip chosen", "size": 2_500_000, "policy": "skip"},
    {"label": "above the limit, Split chosen", "size": 2_500_000, "policy": "split"},
    {"label": "above the limit, Split by the old setting", "size": 2_500_000, "split_upload": True},
    {"label": "the old setting overruled", "size": 2_500_000, "split_upload": True, "policy": "Skip "},
    {"label": "above the limit, optimized", "size": 2_500_000, "optimized": 900_000},
    {"label": "optimized, Optimize chosen", "size": 2_500_000, "policy": "OPTIMIZE", "optimized": 700_000, "encoder": "h264_nvenc"},
    {"label": "optimized with no encoder named", "size": 2_500_000, "optimized": 900_000, "encoder": None},
    {"label": "optimized with the encoder unset", "size": 2_500_000, "optimized": 900_000, "encoder": "null"},
    {"label": "optimized still too large", "size": 2_500_000, "optimized": 1_200_000},
    {"label": "optimized to nothing", "size": 2_500_000, "optimized": 0},
    {"label": "the optimizer failing", "size": 2_500_000, "optimized": "x264 crashed"},
    {"label": "no FFmpeg", "size": 2_500_000, "ffmpeg": False},
    {"label": "an unknown policy", "policy": "shrink"},
    {"label": "no video", "file": None},
    {"label": "no sheet", "sheet": False},
    {"label": "an account with no safe limit", "safe": 0, "policy": "skip"},
    {"label": "a send failing", "faults": [f("send_media", c, "connection") for c in (1, 2, 3)]},
    {"label": "an unknown channel", "peer": -1009999999999},
    {"label": "the name chosen", "file_name": "Holiday.mp4"},
]


def content(name: str, size: int) -> bytes:
    seed = sum(name.encode())
    return bytes((seed + i * 7 + (i >> 8)) & 0xFF for i in range(size))


def shown(m) -> dict:
    d = getattr(m, "file", None)
    cover = getattr(getattr(m, "media", None), "video_cover", None)
    return {"id": int(m.id), "name": getattr(d, "name", None), "mime": getattr(d, "mime_type", None), "size": getattr(d, "size", None),
            "cover": int(cover.id) if cover is not None else None}


def error(exc: Exception, folder: Path) -> dict:
    return {"error": type(exc).__name__, "text": str(exc).replace(str(folder), "<folder>")}


def left(fake) -> list:
    out = []
    for k, v in sorted(fake.channels[DST]["messages"].items()):
        d = fake.documents.get(v["document"]) if v.get("document") is not None else None
        out.append([k, d["name"] if d else None, d["mime"] if d else None, d["size"] if d else None, v.get("cover")])
    return out


class Patched:
    """The clock, sleeps, request ids, timer, mime table and FFmpeg stand-ins of one case."""

    def __init__(self, case: dict, folder: Path):
        self.case, self.folder = case, folder
        self.sleeps: list[float] = []
        self.statuses: list[list] = []
        self.told: list[list] = []
        self.reports: list = []
        self.progress: list = []

    def __enter__(self):
        case, patched = self.case, self
        bits = itertools.count(1001)

        async def sleep(seconds, *args, **kwargs):
            patched.sleeps.append(float(seconds))

        class Timer:
            def flood(self, seconds):
                patched.told.append(["flood", int(seconds)])

            def reuse(self, ok):
                patched.told.append(["reuse", bool(ok)])

        async def policy(_client):
            safe = case.get("safe", SAFE)
            return upload_limits.UploadPolicy(premium=False, telegram_limit_bytes=safe + 100, safe_limit_bytes=safe)

        def split(source, staging, limit, logical_filename=None):
            data = Path(source).read_bytes()
            volumes = []
            for n, at in enumerate(range(0, len(data), int(limit)), start=1):
                p = Path(staging) / split_files._playable_part_telegram_name(logical_filename, n)
                p.write_bytes(data[at:at + int(limit)])
                volumes.append(split_files.SplitVolume(index=n, path=p, size=p.stat().st_size))
            return split_files.SplitVolumeSet(logical_filename=logical_filename, volumes=tuple(volumes), total_size=len(data))

        async def optimize(ffmpeg, src, out_dir, limit, probe, ffprobe=None, report=None):
            patched.reports.append([ffmpeg, Path(src).name, int(limit), ffprobe])
            if report is not None:
                await report(f"Compressing {Path(src).name}: pass 1/3")
            made = case.get("optimized")
            if isinstance(made, str):
                raise RuntimeError(made)
            out = Path(out_dir) / f"{Path(src).stem}.telegram_opt_1.mp4"
            out.write_bytes(content(out.name, int(made)))
            encoder = case.get("encoder", "libx264")
            return out, ({} if encoder is None else {"encoder": None if encoder == "null" else encoder})

        ffmpeg = (lambda: ("ffmpeg", "ffprobe")) if case.get("ffmpeg", True) else (lambda: (None, None))
        builtin = mimetypes.MimeTypes()
        self.saved = (asyncio.sleep, transfer_timing.TIMER, time.monotonic, ts.secrets.randbits, mimetypes.guess_type, upload_limits.get_upload_policy,
                      dp.get_upload_policy, split_files.split_video_into_playable_parts, uploader.probe, uploader.ffmpeg_tools,
                      size_optimizer.optimize_for_limit)
        asyncio.sleep, transfer_timing.TIMER, time.monotonic, ts.secrets.randbits = sleep, Timer(), (lambda: 100.0), (lambda n: next(bits))
        mimetypes.guess_type, upload_limits.get_upload_policy, dp.get_upload_policy = builtin.guess_type, policy, policy
        split_files.split_video_into_playable_parts, uploader.probe, uploader.ffmpeg_tools = split, (lambda _f, _p: dict(PROBE)), ffmpeg
        size_optimizer.optimize_for_limit = optimize
        ts._UPLOAD_LEDGER.clear()
        ts.CoverReuse.reset()
        return self

    def __exit__(self, *exc):
        (asyncio.sleep, transfer_timing.TIMER, time.monotonic, ts.secrets.randbits, mimetypes.guess_type, upload_limits.get_upload_policy,
         dp.get_upload_policy, split_files.split_video_into_playable_parts, uploader.probe, uploader.ffmpeg_tools,
         size_optimizer.optimize_for_limit) = self.saved
        ts._UPLOAD_LEDGER.clear()
        ts.CoverReuse.reset()
        return False


async def run(section: str, case: dict, folder: Path) -> dict:
    fake = FakeTelegram({**WORLD, "faults": case.get("faults", [])})
    peer = case.get("peer", DST)
    extra: dict = {}
    with Patched(case, folder) as p:
        try:
            if section == "pairs":
                if case.get("kind") == "delivery":
                    ok, why = await dp.verify_delivery(fake, peer, case["video"], case["thumb"], expected_name=case["name"])
                else:
                    ok, why = await verify_pair(fake, peer, case)
                result = {"ok": [ok, why]}
            elif section == "splits":
                ok, why = await dp.verify_split_delivery(fake, peer, case["data"])
                result = {"ok": [ok, why, dp.split_verification_is_definite_failure(why)]}
            elif section == "publishes":
                sheet = folder / "sheet_cache.jpg"
                if case.get("file", True) is not None:
                    sheet.write_bytes(content("sheet", 4000))
                kw = {"file_name": case["file_name"]} if "file_name" in case else {}
                if "random_id" in case:
                    kw.update(message_random_id=case["random_id"], baseline_message_id=case.get("baseline"))
                kw["progress_callback"] = lambda sent, total: p.progress.append([int(sent), int(total)])
                result = {"ok": shown(await dp.publish_snapshot(fake, peer, sheet, **kw))}
            else:
                name = case.get("file", "movie.mp4")
                source = folder / (name or "absent.mp4")
                if name:
                    source.write_bytes(content(name, case.get("size", 400_000)))
                sheet = folder / "movie.sheet.jpg"
                if case.get("sheet", True):
                    sheet.write_bytes(content("sheet", 3000))
                told_parts: list = []
                kw = {"oversized_file_policy": case["policy"]} if "policy" in case else {}
                r = await dp.send_local_video(
                    fake, peer, source, sheet, caption="<b>Movie</b>", video_meta=dict(META), file_name=case.get("file_name", "movie.mp4"),
                    status_callback=lambda m, s: p.statuses.append([m, int(s)]), split_upload=case.get("split_upload", False),
                    split_group_id="group-1", part_callback=lambda part: told_parts.append([part.part_index, part.message_id]),
                    message_random_id=5151, baseline_message_id=24, progress_callback=lambda sent, total: p.progress.append([int(sent), int(total)]),
                    **kw)
                if isinstance(r, split_files.SplitDeliveryResult):
                    result = {"split": {"parts": [[x.part_index, x.message_id, x.telegram_filename, x.size_bytes] for x in r.parts],
                                        "primary": r.primary_message.id, "logical_filename": r.logical_filename, "total_size": r.total_size}}
                else:
                    result = {"video": shown(r)}
                extra = {"told_parts": told_parts, "statuses": p.statuses, "reports": p.reports, "sent": fake.sent,
                         "kept": len(ts._UPLOAD_LEDGER)}
        except Exception as exc:  # noqa: BLE001 - the error is what is recorded
            result = error(exc, folder)
            if section == "sends":
                extra = {"told_parts": [], "statuses": p.statuses, "reports": p.reports, "sent": fake.sent, "kept": len(ts._UPLOAD_LEDGER)}
        floods = [t[1] for t in p.told if t[0] == "flood"]
        sleeps = p.sleeps
    out = {**case, "result": result, "calls": dict(sorted(fake.calls.items())), "sleeps": sleeps, "floods": floods, **extra}
    if section in ("publishes", "sends"):
        out["progress"] = progress_shape(p.progress)
    if section in ("publishes", "sends"):
        out["left"] = left(fake)
    return out


async def verify_pair(fake, peer, case):
    from telegram_archive.engines.media_utils import verify_destination_pair
    return await verify_destination_pair(fake, peer, case["video"], case["thumb"], expected_video_name=case["name"],
                                         require_native_video=case.get("native", True), require_native_cover=case.get("cover", False))


async def record() -> dict:
    out: dict = {"world": WORLD, "safe": SAFE, "meta": META, "probe": PROBE,
                 "reasons": [[r, dp.split_verification_is_definite_failure(r)] for r in REASONS]}
    for section, cases in (("pairs", PAIRS), ("splits", SPLITS), ("publishes", PUBLISHES), ("sends", SENDS)):
        out[section] = []
        for case in cases:
            with tempfile.TemporaryDirectory() as tmp:
                out[section].append(await run(section, case, Path(tmp)))
    return out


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
