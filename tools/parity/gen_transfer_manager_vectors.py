"""Record the transfer manager (`engines/transfer_manager.py`) for `ax_telegram::transfer_manager`.

Three sections:

* `sources`: `transfer_source` of job rows, the source or the error;
* `runs`: `run` of transfer jobs, with every workflow, `resolve_destination` and `deliver_prepared_local_media` stood in: the
  events (logs, reports, job updates, the workflows run, the destination resolved, the delivery asked for) and the result;
* `deliveries`: `deliver_prepared_local_media` against the fake Telegram. The asset preparation, the video's send (which reports
  the case's progress and statuses and answers a video, split volumes or an error) and every store the delivery writes are
  stood in; the checks of the saved checkpoint and of the pair, and the contact sheet's publish, are the real ones. The clock
  moves a quarter second at each reading (and as the case says). One ordered list of events: the job's activity, reports,
  logs, heartbeats, checkpoints and detail updates, and each store's call.

`crates/ax-telegram/tests/transfer_manager.rs` replays them on the Rust fake.

    python tools/parity/gen_transfer_manager_vectors.py            # rewrite the cases
    python tools/parity/gen_transfer_manager_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import hashlib
import json
import os
import sys
import tempfile
import threading
import types as pytypes
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools" / "tests"))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "transfer_manager_cases.json"

from fake_telegram import FakeTelegram  # noqa: E402

from telegram_archive import config  # noqa: E402
from telegram_archive.core import split_files, telegram_registry  # noqa: E402
from telegram_archive.engines import caption_sync, delivery_ledger, thumbnail_cache, transfer_progress  # noqa: E402
from telegram_archive.engines import delivery_pipeline as dp  # noqa: E402
from telegram_archive.engines import transfer_manager as tm  # noqa: E402
from telegram_archive.operations import automation  # noqa: E402

DST = -1001000000010
HOME = "/home/tester"
NOW = "2026-12-26T10:00:00+00:00"
VIDEO = {"w": 1920, "h": 1080, "duration": 60.0}


def doc(i: int, name: str, mime: str, size: int = 1000, video: dict | None = None) -> dict:
    d = {"id": 9000 + i, "name": name, "mime": mime, "size": size}
    if video:
        d["video"] = video
    return d


MESSAGES = [
    {"id": 30, "text": "a note"},
    {"id": 40, "text": "<b>Movie</b>", "document": doc(40, "Movie One.mp4", "video/mp4", 5000, VIDEO), "cover": 800500},
    {"id": 41, "text": "", "document": doc(41, "Other.mp4", "video/mp4", 5000, VIDEO), "cover": 800501},
    {"id": 42, "text": "", "document": doc(42, "Movie One.mp4", "", 5000, VIDEO), "cover": 800502},
    {"id": 43, "text": "", "document": doc(43, "Movie One.mp4", "video/mp4", 0, VIDEO), "cover": 800503},
    {"id": 45, "text": "", "document": doc(45, "Movie One.jpg", "image/jpeg", 300)},
    {"id": 46, "text": "", "document": doc(46, "notes.pdf", "application/pdf", 300)},
    {"id": 50, "text": "<b>Movie</b>", "document": doc(50, "Movie One.part01.mp4", "video/mp4", 1000, VIDEO)},
    {"id": 51, "text": "", "document": doc(51, "Movie One.part02.mp4", "video/mp4", 800, VIDEO)},
    {"id": 53, "text": "", "document": doc(53, "Movie One.jpg", "image/jpeg", 300)},
]
WORLD = {"channels": [{"id": DST, "title": "Library", "messages": MESSAGES}]}
META = {"audio_codec": "aac", "bitrate": 2500000, "duration": 60.0, "fps": 25.0, "height": 1080, "video_codec": "h264", "video_phash": "ab12",
        "width": 1920}


def part(index: int, mid: int, size: int) -> dict:
    return {"part_index": index, "message_id": mid, "logical_filename": "Movie One.mp4", "telegram_filename": f"Movie One.part0{index}.mp4",
            "size_bytes": size}


SPLIT = {"group_id": "group-1", "logical_filename": "Movie One.mp4", "total_size": 1800, "mime_type": "video/mp4",
         "parts": [part(1, 50, 1000), part(2, 51, 800)]}
UP = [["progress", 524288, 1000000], ["tick", 3.0], ["progress", 1000000, 1000000]]

DELIVERIES = [
    {"label": "a new video delivered", "upload": UP},
    {"label": "the bytes reported at many points", "upload": [["progress", 0, 1000000], ["progress", 40000, 1000000], ["tick", 2.5],
                                                             ["progress", 300000, 1000000], ["progress", 310000, 1000000], ["tick", 0.1],
                                                             ["progress", 320000, 1000000], ["tick", 5.0], ["progress", 990000, 1000000],
                                                             ["progress", 1000000, 1000000], ["progress", 1000000, 1000000]]},
    {"label": "a FloodWait during the upload", "upload": [["progress", 524288, 1000000], ["status", "Telegram asked to wait 30 s", 30],
                                                         ["tick", 31.0], ["progress", 1000000, 1000000]]},
    {"label": "a retry status", "upload": [["status", "Retrying upload part 2/2", 0], ["progress", 1000000, 1000000]]},
    {"label": "an upload begun again", "upload": [["progress", 524288, 1000000], ["progress", 0, 1000000], ["tick", 2.0],
                                                 ["progress", 1000000, 1000000]]},
    {"label": "a total of nothing", "upload": [["progress", 10, 0]]},
    {"label": "bytes beyond the total", "upload": [["progress", 2000000, 1000000]]},
    {"label": "no progress at all", "upload": []},
    {"label": "a saved pair still good", "detail": {"video_message_id": 40, "thumbnail_message_id": 45, "transfer_stage": "PAIR_SENT"}},
    {"label": "a saved video gone", "detail": {"video_message_id": 99, "thumbnail_message_id": 0}, "upload": UP},
    {"label": "a saved video that is a note", "detail": {"video_message_id": 30}, "upload": UP},
    {"label": "a saved video id below zero", "detail": {"video_message_id": -5}, "upload": UP},
    {"label": "a saved video without its sheet", "detail": {"video_message_id": 40}},
    {"label": "a saved pair whose sheet is not an image", "detail": {"video_message_id": 40, "thumbnail_message_id": 46}},
    {"label": "a saved pair whose sheet is gone", "detail": {"video_message_id": 40, "thumbnail_message_id": 98}},
    {"label": "a saved checkpoint as text numbers", "detail": {"video_message_id": "40", "thumbnail_message_id": "45"}},
    {"label": "a saved number unreadable", "detail": {"video_message_id": "forty"}},
    {"label": "a saved number of another kind", "detail": {"video_message_id": [40]}},
    {"label": "the saved checkpoint unreadable", "detail_raw": "{not json", "upload": UP},
    {"label": "the stored job unreadable", "detail": {"video_message_id": 40, "thumbnail_message_id": 45}, "fail": {"get_job": ["RuntimeError", "locked"]},
     "upload": UP},
    {"label": "a saved split still good", "detail": {"video_message_id": 50, "thumbnail_message_id": 53, "split_delivery": SPLIT}},
    {"label": "a saved split with a volume gone", "detail": {"video_message_id": 50, "thumbnail_message_id": 53,
                                                           "split_delivery": {**SPLIT, "parts": [part(1, 50, 1000), part(2, 97, 800)]}},
     "sent": {"split": [50, 51]}},
    {"label": "a saved split whose group cannot be hidden", "detail": {"video_message_id": 50, "split_delivery": {**SPLIT, "parts": [part(1, 50, 1000), part(2, 97, 800)]}},
     "fail": {"finalize_split_group": ["RuntimeError", "busy"]}, "sent": {"split": [50, 51]}},
    {"label": "a saved split not definitely gone", "detail": {"video_message_id": 50, "split_delivery": SPLIT},
     "faults": [{"method": "get_messages", "call": 1, "error": "connection"}], "sent": {"split": [50, 51]}},
    {"label": "a saved split without its sheet", "detail": {"video_message_id": 50, "thumbnail_message_id": 98, "split_delivery": SPLIT}},
    {"label": "a saved split, the sheet before a volume", "detail": {"video_message_id": 50, "thumbnail_message_id": 51, "split_delivery": SPLIT}},
    {"label": "a saved split empty", "detail": {"video_message_id": 40, "thumbnail_message_id": 45, "split_delivery": {}}},
    {"label": "a split upload", "sent": {"split": [50, 51]}, "upload": [["progress", 1000, 1800], ["progress", 1800, 1800]]},
    {"label": "a split upload with no library media", "sent": {"split": [50, 51]}, "ledger": {}},
    {"label": "Telegram not connected", "connected": False},
    {"label": "the preparation failing", "fail": {"prepare": ["RuntimeError", "Contact-sheet generation did not produce a valid file"]}},
    {"label": "the send failing", "sent": {"error": ["ConnectionError", "the network went away"]}},
    {"label": "the video answered without an id", "sent": {"no_id": True}},
    {"label": "the pair under another name", "sent": {"video": 41}},
    {"label": "the ledger failing", "fail": {"record_verified_delivery": ["IntegrityError", "UNIQUE constraint failed"]}},
    {"label": "a probe value unreadable", "meta": {**META, "duration": "long"}},
    {"label": "a probe value of another kind", "meta": {**META, "width": {"px": 1}}},
    {"label": "the playback assets failing", "fail": {"register_playback_assets": ["OSError", "disk full"]}},
    {"label": "the caption sync failing", "fail": {"sync_caption": ["RuntimeError", "edit refused"]}},
    {"label": "no library media", "ledger": {"library_media_id": 0}},
    {"label": "the library media as text", "ledger": {"library_media_id": "77"}},
    {"label": "the library media unreadable", "ledger": {"library_media_id": "many"}},
    {"label": "the registry failing", "fail": {"register_known_message": ["RuntimeError", "registry locked"]}},
    {"label": "the registry's read failing", "faults": [{"method": "get_messages", "call": 4, "error": "connection"}]},
    {"label": "the prepared mark failing", "fail": {"mark_prepared": ["RuntimeError", "no row"]}},
    {"label": "the channel row failing", "fail": {"remember_channel": ["OperationalError", "database is locked"]}},
    {"label": "the high-water mark failing", "fail": {"advance_high_water": ["RuntimeError", "stale"]}},
    {"label": "the clean-up failing", "fail": {"cleanup": ["PermissionError", "in use"]}},
    {"label": "the thumbnail cache failing", "fail": {"store_thumb": ["RuntimeError", "cache full"]}},
    {"label": "the split group failing", "sent": {"split": [50, 51]}, "fail": {"store_split_group": ["RuntimeError", "dup"]}},
    {"label": "the split group not finalized", "sent": {"split": [50, 51]}, "fail": {"finalize_split_group": ["RuntimeError", "gone"]}},
    {"label": "the still missing", "still": False},
    {"label": "the contact sheet missing", "sheet": False},
    {"label": "the source missing", "source": False},
    {"label": "the source gone after a saved pair", "source": False, "detail": {"video_message_id": 40, "thumbnail_message_id": 45}},
    {"label": "cancelled after the video", "fail": {"checkpoint": ["RuntimeError", "Job cancelled"]}},
    {"label": "the job update failing", "fail": {"update_job": ["OperationalError", "database is locked"]}},
    {"label": "a resume check timing out", "detail": {"video_message_id": 40}, "jump": {"5": 200.0}},
    {"label": "the pair check timing out", "jump": {"14": 200.0}},
    {"label": "the sheet's publish timing out", "jump": {"12": 400.0}},
    {"label": "a name with a folder", "file_name": "dir/Movie One.mp4", "sent": {"video": 40}},
    {"label": "a name without a suffix", "file_name": "Movie One", "sent": {"video": 40}},
    {"label": "a destination named by its username", "title": None, "username": "library_bot"},
    {"label": "a destination with no name", "title": None},
    {"label": "a Telegram copy's source", "source_channel": "-1009999", "source_message_id": 12, "source_media_id": 5, "identity_key": "os-1",
     "action": "COPY"},
    {"label": "no source channel or action", "source_channel": "", "action": ""},
    {"label": "no probe", "meta": {}},
    {"label": "the probe's other names", "meta": {"codec": "hevc", "phash": "cd34", "duration": "61.5", "width": "1280", "height": True}},
    {"label": "a long caption", "caption": "x" * 2100},
    {"label": "a long name whose saved pair fails", "detail": {"video_message_id": 40, "thumbnail_message_id": 45}, "file_name": "x" * 520 + ".mp4"},
    {"label": "the probe naming both codecs and hashes", "meta": {**META, "codec": "hevc", "phash": "cd34"}},
    {"label": "the clean-up failing for a name with a folder", "file_name": "dir/Movie One.mp4", "fail": {"cleanup": ["PermissionError", "in use"]}},
    {"label": "a name ending in a dot", "file_name": "Movie One.", "sent": {"video": 40}},
    {"label": "a saved split without its video", "detail": {"split_delivery": SPLIT}},
    {"label": "Telegram's document without a type", "sent": {"video": 42}},
    {"label": "Telegram's document without a size", "sent": {"video": 43}},
    {"label": "a saved split checked slowly", "detail": {"video_message_id": 50, "thumbnail_message_id": 53, "split_delivery": SPLIT}, "jump": {"5": 250.0}},
    {"label": "the policy and split chosen", "split_upload": True, "policy": "split", "sent": {"split": [50, 51]}},
]


def norm(value, folder: Path):
    """Paths in the case's folder as `<folder>`, separators as `/`."""
    if isinstance(value, str):
        return value.replace(str(folder), "<folder>").replace("\\", "/")
    if isinstance(value, Path):
        return norm(str(value), folder)
    if isinstance(value, dict):
        return {k: norm(v, folder) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [norm(v, folder) for v in value]
    return value


def raised(spec):
    cls = {"IntegrityError": type("IntegrityError", (Exception,), {}), "OperationalError": type("OperationalError", (Exception,), {})}.get(spec[0])
    return (cls or getattr(builtins, spec[0]))(spec[1])


def digest(data: bytes) -> dict:
    return {"len": len(data), "sha256": hashlib.sha256(data).hexdigest()[:16]}


class Clock:
    """A quarter second at each reading, the case's jumps at the readings it names, and the send's ticks."""

    def __init__(self, jumps: dict):
        self.t, self.n, self.jumps = 1000.0, 0, {int(k): float(v) for k, v in jumps.items()}

    def monotonic(self) -> float:
        self.n += 1
        self.t += 0.25 + self.jumps.get(self.n, 0.0)
        return self.t


class Channel(SimpleNamespace):
    """A resolved channel as Telethon gives it (`canonical_peer_id` reads it as a channel)."""


async def deliver_case(case: dict, folder: Path) -> dict:
    fake = FakeTelegram({**WORLD, "faults": case.get("faults", [])})
    events: list = []
    fail = case.get("fail", {})
    clock = Clock(case.get("jump", {}))
    store = {"detail": case["detail_raw"] if "detail_raw" in case else json.dumps(case.get("detail", {}))}
    initial = store["detail"]

    def failing(name):
        if name in fail:
            raise raised(fail[name])

    class Db:
        lock = threading.Lock()

        class conn:  # noqa: N801 - the connection's stand-in
            @staticmethod
            def execute(sql, params):
                failing("remember_channel")
                events.append(["remember_channel", [params[0], params[1], params[2]]])

            @staticmethod
            def commit():
                return None

        def get_job(self, job_id):
            failing("get_job")
            return {"detail": store["detail"]}

        def update_job(self, job_id, detail):
            failing("update_job")
            events.append(["update_job", detail])
            store["detail"] = detail

        def log(self, message, level="INFO", event=None, job_id=None, details=None):
            events.append(["log", {"message": message, "level": level, "event": event, "job": job_id is not None, "details": details}])

    class Watchdog:
        def heartbeat(self, job_id, progress=False, activity=False, reason="", metadata=None):
            events.append(["heartbeat", {"progress": progress, "reason": reason, "metadata": metadata}])

    class Ctx:
        job_id = "job-1"
        job = {"detail": store["detail"]}
        db = Db()
        telegram = SimpleNamespace(client=fake, connected=case.get("connected", True))
        watchdog = Watchdog()
        pipeline = None

        def activity(self, message, *, operation=None, current_item=None, event=None, details=None, progress=False):
            events.append(["activity", {"message": message, "operation": operation, "current_item": current_item, "event": event,
                                        "details": details}])

        def report(self, **kw):
            events.append(["report", {"current_item": kw.get("current_item"), "operation": kw.get("operation"), "force": kw.get("force", False)}])

        async def checkpoint(self):
            events.append(["checkpoint"])
            failing("checkpoint")

    ctx = Ctx()
    video = folder / "Movie One.mp4"
    if case.get("source", True):
        video.write_bytes(b"v" * 4000)
    still, sheet = folder / "still.jpg", folder / "sheet.jpg"

    async def prepare(db, video_path, *, video_meta=None, ctx=None, **_kw):
        events.append(["prepare", {"video": str(video_path), "meta": video_meta}])
        failing("prepare")
        if case.get("still", True):
            still.write_bytes(b"s" * 700)
        if case.get("sheet", True):
            sheet.write_bytes(b"c" * 900)
        return still, sheet

    async def send(client, destination, video_path, snapshot_path, *, caption="", video_meta=None, file_name=None, progress_callback=None,
                   status_callback=None, split_upload=False, oversized_file_policy=None, **_kw):
        events.append(["send_video", {"video": str(video_path), "sheet": str(snapshot_path), "caption": caption, "meta": video_meta,
                                      "file_name": file_name, "split_upload": split_upload, "policy": oversized_file_policy}])
        for step in case.get("upload", UP):
            if step[0] == "progress":
                progress_callback(step[1], step[2])
            elif step[0] == "status":
                status_callback(step[1], step[2])
            else:
                clock.t += step[1]
        sent = case.get("sent", {"video": 40})
        if "error" in sent:
            raise raised(sent["error"])
        if sent.get("no_id"):
            return SimpleNamespace(id=0)
        if "split" in sent:
            msgs = await client.get_messages(destination, ids=list(sent["split"]))
            parts = tuple(split_files.UploadedSplitPart(part_index=i + 1, message_id=m.id, logical_filename="Movie One.mp4",
                                                        telegram_filename=m.file.name, size_bytes=m.file.size) for i, m in enumerate(msgs))
            return split_files.SplitDeliveryResult(primary_message=msgs[0], parts=parts, group_id="group-1", logical_filename="Movie One.mp4",
                                                   total_size=sum(p.size_bytes for p in parts), mime_type="video/mp4")
        return await client.get_messages(destination, ids=sent["video"])

    async def register(db, client, destination, destination_key, video_id, *, source_channel, source_message_id, file_path, original_oshash,
                       video_meta, destination_message=None):
        events.append(["register_playback_assets", {"destination": destination._archive_x_peer, "destination_channel": destination_key,
                                                    "destination_message_id": video_id, "source_channel": source_channel,
                                                    "source_message_id": source_message_id, "file_path": str(file_path),
                                                    "original_oshash": original_oshash, "video_meta": video_meta,
                                                    "message": getattr(destination_message, "id", None)}])
        failing("register_playback_assets")

    def store_thumb(db, channel, video_id, thumb_id, mime, w, h, image, kind, flag):
        failing("store_thumb")
        events.append(["store_thumb", {"channel": channel, "video": video_id, "thumb": thumb_id, "image": digest(image)}])

    def store_split_group(db, **kw):
        failing("store_split_group")
        events.append(["store_split_group", kw])

    def finalize(db, group_id, status=""):
        events.append(["finalize_split_group", [group_id, status]])
        failing("finalize_split_group")

    def ledger(db, **kw):
        events.append(["record_verified_delivery", {**kw, "file_path": str(kw["file_path"])}])
        failing("record_verified_delivery")
        return dict(case.get("ledger", {"library_media_id": 77}))

    async def sync_caption(db, telegram, media_id):
        events.append(["sync_caption", media_id])
        failing("sync_caption")

    def known(db, *, channel_id, message_id, record, media_id=None, thumbnail_message_id=None):
        failing("register_known_message")
        events.append(["register_known_message", {"channel": channel_id, "message_id": message_id, "record": record, "media_id": media_id,
                                                  "thumb": thumbnail_message_id}])

    def prepared(db, *, channel_id, message_id, prepared, oshash="", phash=""):
        failing("mark_prepared")
        events.append(["mark_prepared", {"channel": channel_id, "message_id": message_id, "prepared": prepared, "oshash": oshash, "phash": phash}])

    def high_water(db, channel_id, message_id, status=""):
        failing("advance_high_water")
        events.append(["advance_high_water", [channel_id, message_id, status]])

    def cleanup(path):
        events.append(["cleanup", str(path)])
        failing("cleanup")

    saved = (dp.prepare_local_delivery_assets, dp.send_local_video, dp.register_verified_playback_assets, thumbnail_cache._store_thumb_sync,
             split_files.store_split_group, split_files.finalize_split_group, delivery_ledger.record_verified_delivery,
             caption_sync.sync_verified_delivery_caption, telegram_registry.register_known_message, telegram_registry.mark_prepared,
             telegram_registry.advance_channel_high_water, thumbnail_cache.cleanup_local_delivery_artifacts, config.now_iso, tm.time,
             transfer_progress.time)
    (dp.prepare_local_delivery_assets, dp.send_local_video, dp.register_verified_playback_assets, thumbnail_cache._store_thumb_sync,
     split_files.store_split_group, split_files.finalize_split_group, delivery_ledger.record_verified_delivery,
     caption_sync.sync_verified_delivery_caption, telegram_registry.register_known_message, telegram_registry.mark_prepared,
     telegram_registry.advance_channel_high_water, thumbnail_cache.cleanup_local_delivery_artifacts, config.now_iso, tm.time,
     transfer_progress.time) = (prepare, send, register, store_thumb, store_split_group, finalize, ledger, sync_caption, known, prepared,
                                high_water, cleanup, (lambda: NOW), SimpleNamespace(monotonic=clock.monotonic),
                                SimpleNamespace(monotonic=clock.monotonic))
    destination = Channel(id=1000000010, title=case.get("title", "Library"), username=case.get("username"), _archive_x_peer=DST)
    try:
        result = {"ok": list(await tm._deliver_prepared_local_media_impl(
            ctx, destination=destination, video_path=video, snapshot_path=folder / "given.jpg", caption=case.get("caption", "<b>Movie</b>"),
            video_meta=dict(case.get("meta", META)), file_name=case.get("file_name", "Movie One.mp4"),
            source_channel=case.get("source_channel", "local"), source_message_id=case.get("source_message_id", 0),
            source_media_id=case.get("source_media_id"), identity_key=case.get("identity_key", ""), action=case.get("action", "TRANSFER"),
            split_upload=case.get("split_upload", False), oversized_file_policy=case.get("policy")))}
    except Exception as exc:  # noqa: BLE001 - the error is what is recorded
        result = {"error": type(exc).__name__, "text": str(exc)}
    finally:
        (dp.prepare_local_delivery_assets, dp.send_local_video, dp.register_verified_playback_assets, thumbnail_cache._store_thumb_sync,
         split_files.store_split_group, split_files.finalize_split_group, delivery_ledger.record_verified_delivery,
         caption_sync.sync_verified_delivery_caption, telegram_registry.register_known_message, telegram_registry.mark_prepared,
         telegram_registry.advance_channel_high_water, thumbnail_cache.cleanup_local_delivery_artifacts, config.now_iso, tm.time,
         transfer_progress.time) = saved
    return norm({**case, "result": result, "events": events, "initial": initial, "stored": store["detail"], "calls": dict(sorted(fake.calls.items())),
                 "clock_reads": clock.n}, folder)


SOURCES = [
    {"label": "an upload job", "job": {"job_type": "UPLOAD_LOCAL", "detail": "not json"}},
    {"label": "a media manager job", "job": {"job_type": "MEDIA_MANAGER"}},
    {"label": "a local source", "job": {"job_type": "TELEGRAM_TRANSFER", "detail": json.dumps({"source": "local"})}},
    {"label": "local files", "job": {"job_type": "TELEGRAM_TRANSFER", "detail": json.dumps({"source": " Local_Files "})}},
    {"label": "an upload_local source", "job": {"job_type": "TELEGRAM_TRANSFER", "detail": json.dumps({"source": "UPLOAD_LOCAL"})}},
    {"label": "a Telegram source", "job": {"job_type": "TELEGRAM_TRANSFER", "detail": json.dumps({"source": "telegram"})}},
    {"label": "telegram media by its type", "job": {"job_type": "TELEGRAM_TRANSFER", "detail": json.dumps({"source_type": "telegram_media"})}},
    {"label": "the media manager by its type", "job": {"job_type": "TELEGRAM_TRANSFER", "detail": json.dumps({"source": "", "source_type": "Media_Manager"})}},
    {"label": "a source of another kind", "job": {"job_type": "TELEGRAM_TRANSFER", "detail": json.dumps({"source": "ftp"})}},
    {"label": "no source", "job": {"job_type": "TELEGRAM_TRANSFER", "detail": json.dumps({})}},
    {"label": "a source that is a number", "job": {"job_type": "TELEGRAM_TRANSFER", "detail": json.dumps({"source": 7})}},
    {"label": "a source casefolded", "job": {"job_type": "TELEGRAM_TRANSFER", "detail": json.dumps({"source": "LOCAL_FILEſ"})}},
    {"label": "no detail", "job": {"job_type": "TELEGRAM_TRANSFER"}},
    {"label": "a detail unreadable", "job": {"job_type": "TELEGRAM_TRANSFER", "detail": "{"}},
    {"label": "a detail that is a list", "job": {"job_type": "TELEGRAM_TRANSFER", "detail": "[1]"}},
    {"label": "no type", "job": {"detail": json.dumps({"source": "local"})}},
]

LOCAL = {"source": "local"}
AUTOMATION = {**LOCAL, "workflow": "Content_Automation", "prepared_video_path": "~/Videos/Movie One.mp4", "prepared_snapshot_path": "~/Videos/sheet.jpg",
              "destination_channel": "-1001000000010", "file_name": "Movie One.mp4", "video_meta_json": json.dumps({"duration": 60.0}),
              "caption": "<b>Movie</b>", "media_id": 12, "identity_key": "os-1"}
RUNS = [
    {"label": "the photo scan", "detail": {**LOCAL, "workflow": "photo_channel_scan"}},
    {"label": "the photo reconciliation", "detail": {"source": "telegram", "workflow": " PHOTO_RECONCILE "}},
    {"label": "the photo scan and reconciliation", "detail": {**LOCAL, "workflow": "PHOTO_SCAN_AND_RECONCILE"}},
    {"label": "the scan failing before the reconciliation", "detail": {**LOCAL, "workflow": "PHOTO_SCAN_AND_RECONCILE"},
     "fail": {"photo_channel_scanner": ["RuntimeError", "no photos channel"]}},
    {"label": "the look tags", "detail": {**LOCAL, "workflow": "PHOTO_LOOK_TAGS"}},
    {"label": "the content tags", "detail": {**LOCAL, "workflow": "PHOTO_CONTENT_TAGS"}},
    {"label": "the face analysis", "detail": {**LOCAL, "workflow": "PHOTO_FACE_ANALYSIS", "parent_job_id": "parent-9"}},
    {"label": "a photo upload", "detail": {**LOCAL, "media_type": " photos "}},
    {"label": "a video upload", "detail": {**LOCAL, "media_type": "VIDEO", "preparation": "FAST", "destination_channel": "-1001000000010"}},
    {"label": "an upload job's own type", "job_type": "UPLOAD_LOCAL", "detail": {}, "job_destination": "-1001000000011"},
    {"label": "the media manager", "detail": {"source": "telegram"}},
    {"label": "the media manager by the job's type", "job_type": "MEDIA_MANAGER", "detail": {"preparation": None}},
    {"label": "a workflow failing", "detail": {"source": "telegram"}, "fail": {"media_manager": ["ConnectionError", "lost"]}},
    {"label": "no source", "detail": {}},
    {"label": "a detail that is a list", "job_type": "UPLOAD_LOCAL", "detail_raw": "[1]"},
    {"label": "a detail unreadable", "job_type": "UPLOAD_LOCAL", "detail_raw": "{"},
    {"label": "a content automation delivery", "detail": AUTOMATION},
    {"label": "a content automation without a prepared video", "detail": {**AUTOMATION, "prepared_video_path": ""}},
    {"label": "a content automation split by the old setting", "detail": {**AUTOMATION, "split_upload": True, "parent_job_id": 5}},
    {"label": "a content automation with its policy", "detail": {**AUTOMATION, "oversized_file_policy": "skip", "split_upload": 0}},
    {"label": "a content automation named by its file", "detail": {**AUTOMATION, "file_name": "", "video_meta_json": "not json", "media_id": None,
                                                                    "identity_key": None, "caption": None}},
    {"label": "a content automation with its probe not text", "detail": {**AUTOMATION, "video_meta_json": {"duration": 5}}},
    {"label": "a content automation without paths", "detail": {**AUTOMATION, "prepared_video_path": "clip.mp4", "prepared_snapshot_path": None,
                                                                "file_name": None}},
    {"label": "a content automation to the job's destination", "detail": {**AUTOMATION, "destination_channel": ""}, "job_destination": "-1001000000011"},
    {"label": "a content automation's destination not found", "detail": AUTOMATION,
     "fail": {"resolve_destination": ["RuntimeError", "Telegram destination channel -1001000000010 was not found for this account"]}},
    {"label": "a content automation's delivery failing", "detail": AUTOMATION, "fail": {"deliver": ["RuntimeError", "Destination verification failed: x"]}},
    {"label": "a content automation's media id unreadable", "detail": {**AUTOMATION, "media_id": "twelve"}},
    {"label": "a content automation's job update failing", "detail": AUTOMATION, "fail": {"update_job": ["OperationalError", "database is locked"]}},
]
WORKFLOWS = {"photo_channel_scanner": "telegram_archive.engines.photo_channel_scanner", "photo_reconcile": "telegram_archive.engines.photo_reconcile",
             "photo_look_tags": "telegram_archive.engines.photo_look_tags", "photo_content_tags": "telegram_archive.engines.photo_content_tags",
             "photo_face_clustering": "telegram_archive.engines.photo_face_clustering", "photo_uploader": "telegram_archive.engines.photo_uploader"}


async def run_case(case: dict) -> dict:
    events: list = []
    fail = case.get("fail", {})

    def failing(name):
        if name in fail:
            raise raised(fail[name])

    def workflow(name):
        async def ran(ctx):
            events.append(["workflow", name])
            failing(name)
            return {"ran": name}
        return ran

    class Db:
        def log(self, message, level="INFO", event=None, job_id=None, details=None):
            events.append(["log", {"message": message, "level": level, "event": event, "details": details}])

        def update_job(self, job_id, detail):
            failing("update_job")
            events.append(["update_job", detail])

    job = {"job_type": case.get("job_type", "TELEGRAM_TRANSFER"), "detail": case.get("detail_raw", json.dumps(case.get("detail", {})))}
    if "job_destination" in case:
        job["destination_channel"] = case["job_destination"]

    class Ctx:
        job_id = "job-1"
        db = Db()
        telegram = SimpleNamespace(client=object())

        def report(self, **kw):
            events.append(["report", kw])

    ctx = Ctx()
    ctx.job = job

    async def resolve(client, value):
        events.append(["resolve_destination", value])
        failing("resolve_destination")
        return Channel(id=1000000010, title="Library", username=None, _archive_x_peer=DST)

    async def deliver(ctx, **kw):
        events.append(["deliver", {**{k: (str(v) if isinstance(v, Path) else v) for k, v in kw.items()}, "destination": kw["destination"]._archive_x_peer}])
        failing("deliver")
        return 40, 45

    stubs = {}
    saved_modules = {}
    package = sys.modules["telegram_archive.engines"]
    for name, module in WORKFLOWS.items():
        stub = pytypes.ModuleType(module)
        stub.run = workflow(name)
        stubs[name] = stub
        saved_modules[name] = (sys.modules.get(module), getattr(package, name, None))
        sys.modules[module] = stub
        setattr(package, name, stub)
    saved = (tm.uploader.run, tm.media_manager.run_job, automation.resolve_destination, tm.deliver_prepared_local_media, os.environ.get("HOME"))
    tm.uploader.run, tm.media_manager.run_job, automation.resolve_destination, tm.deliver_prepared_local_media = (
        workflow("uploader"), workflow("media_manager"), resolve, deliver)
    os.environ["HOME"] = HOME
    try:
        result = {"ok": await tm.run(ctx)}
    except Exception as exc:  # noqa: BLE001 - the error is what is recorded
        result = {"error": type(exc).__name__, "text": str(exc)}
    finally:
        tm.uploader.run, tm.media_manager.run_job, automation.resolve_destination, tm.deliver_prepared_local_media, home = saved
        os.environ["HOME"] = home if home is not None else ""
        for name, module in WORKFLOWS.items():
            before, attr = saved_modules[name]
            if before is None:
                sys.modules.pop(module, None)
            else:
                sys.modules[module] = before
            if attr is None:
                delattr(package, name)
            else:
                setattr(package, name, attr)
    return {**case, "job": job, "result": result, "events": events}


def source_case(case: dict) -> dict:
    try:
        result = {"ok": tm.transfer_source(case["job"])}
    except Exception as exc:  # noqa: BLE001 - the error is what is recorded
        result = {"error": type(exc).__name__, "text": str(exc)}
    return {**case, "result": result}


async def record() -> dict:
    out: dict = {"world": WORLD, "meta": META, "split": SPLIT, "up": UP, "home": HOME, "now": NOW,
                 "sources": [source_case(c) for c in SOURCES], "runs": [await run_case(c) for c in RUNS], "deliveries": []}
    for case in DELIVERIES:
        with tempfile.TemporaryDirectory() as tmp:
            out["deliveries"].append(await deliver_case(case, Path(tmp)))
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
