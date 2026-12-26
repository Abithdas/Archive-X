"""Record the asset half of the delivery facade (`engines/delivery_pipeline.py`: `prepare_local_delivery_assets` and
`register_verified_playback_assets`), for `ax_telegram::delivery_assets`.

What the app does around it is stood in for, by the case: the still and contact sheet (`thumbnail_cache`), the frame checks
(`preview_prefetch`), the playback index cache (`playback_index_cache`), the fingerprint and perceptual hash, the job's activity and
the log; each call is kept with its arguments. The clock is fixed. The destination message is read from the fake Telegram, and the
fingerprints and probe go into the tables of Python's `Database()` (`media`, `resource_state`), in memory.

Each case keeps the answer or the error, the calls to the app, the activity, the log, the manifests written or whether the one given is left,
and the rows. `names` keeps the manifest name Python gives fixed paths, sizes and times, for the Rust one to be checked against.

`crates/ax-telegram/tests/delivery_assets.rs` replays them.

    python tools/parity/gen_delivery_assets_vectors.py            # rewrite the cases
    python tools/parity/gen_delivery_assets_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import datetime as datetime_module
import json
import sqlite3
import sys
import tempfile
import threading
import time
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools" / "tests"))
sys.path.insert(0, str(ROOT / "tools" / "parity"))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "delivery_assets_cases.json"

import gen_send_caption_vectors as caption_vectors  # noqa: E402
from fake_telegram import FakeTelegram  # noqa: E402

from telegram_archive import config  # noqa: E402
from telegram_archive.core import playback_index_cache as pic  # noqa: E402
from telegram_archive.engines import delivery_pipeline as dp  # noqa: E402
from telegram_archive.engines import preview_prefetch, thumbnail_cache  # noqa: E402
from telegram_archive.metadata import fingerprint, perceptual  # noqa: E402

DST = -1001000000011
SRC = -1001000000012
NOW = "2026-12-26T10:00:00+00:00"
CLOCK = 1767000000.25
SIZE = 400_000
VIDEO = {"w": 1280, "h": 720, "duration": 12.5}
# in the order of their names: the recording sorts keys, and the probe JSON keeps the order it was given
META = {"audio_codec": "aac", "duration": 12.5, "height": 720, "width": 1280}
WORLD = {"channels": [{"id": DST, "title": "Library", "messages": [
    {"id": 25, "text": "", "document": {"id": 9500, "name": "movie.mp4", "mime": "video/mp4", "size": SIZE, "video": VIDEO}, "cover": 800700},
    {"id": 26, "text": "", "document": {"id": 9501, "name": "copy.mp4", "mime": "video/mp4", "size": 5000, "video": VIDEO}},
    {"id": 27, "text": "a note"},
]}]}
TABLES = ["media", "resource_state"]
ROWS = [
    f"INSERT INTO media (id, source_channel, source_message_id, filename, oshash) VALUES (1, '{DST}', 25, 'movie.mp4', 'orig-hash')",
    f"INSERT INTO media (id, source_channel, source_message_id, filename, oshash, video_phash) VALUES (2, '{DST}', 26, 'copy.mp4', '', 'old-ph')",
    f"INSERT INTO media (id, source_channel, source_message_id, filename, oshash, uploaded_oshash, uploaded_probe_json, video_phash, width, height,"
    f" duration, fps, bitrate, codec, audio_codec, size, streamable) VALUES (3, '{SRC}', 10, 'copy.mp4', 'src-hash', '', '', 'src-ph', 640, 360,"
    " 9.5, 29.97, 800000, 'h264', 'aac', 5000, 1)",
    f"INSERT INTO media (id, source_channel, source_message_id, filename, oshash, uploaded_oshash, uploaded_probe_json) VALUES (4, '{SRC}', 11,"
    " 'copy.mp4', 'src2', 'up-src2', '{\"width\": 1}')",
    "INSERT INTO resource_state (media_id, catalogue_state, fingerprint_state, last_reason, updated_at) VALUES (1, 'PARTIAL', 'PENDING', '', 'old')",
    "INSERT INTO resource_state (media_id, catalogue_state, fingerprint_state, last_reason, updated_at) VALUES (2, 'PARTIAL', 'PENDING', 'KEPT', 'old')",
]
GOOD = {"ready": True, "frame_count": 36, "corrupt_frames": []}
STAGE = {"source_channel": -5, "message_id": 77, "source_size": SIZE}

PREPARES = [
    {"label": "without a job"},
    {"label": "with a job", "ctx": True},
    {"label": "forced, with a shown name", "ctx": True, "force": True, "display": "Shown Name.mp4", "oshash": "abc"},
    {"label": "no source", "ctx": True, "source": None},
    {"label": "an empty source", "source": 0},
    {"label": "the still failing", "still": "raise"},
    {"label": "no still", "still": None},
    {"label": "an empty contact sheet", "sheet": 0},
    {"label": "the frames not ready", "quality": {**GOOD, "ready": False}},
    {"label": "35 frames", "quality": {**GOOD, "frame_count": 35}},
    {"label": "no frame count", "quality": {"ready": True}},
    {"label": "a corrupt frame", "quality": {**GOOD, "corrupt_frames": ["f07.jpg"]}},
    {"label": "the count as text", "quality": {**GOOD, "frame_count": "36"}},
    {"label": "the frame check failing", "quality": "raise"},
    {"label": "the receipt not saved", "receipt": False},
    {"label": "no grid sprite", "sprite": False},
    {"label": "the fingerprint failing, with a job", "ctx": True, "hash": "raise"},
    {"label": "the fingerprint failing, without a job", "hash": "raise"},
    {"label": "the index failing", "ctx": True, "stage": "raise"},
    {"label": "no index staged", "stage": None},
    {"label": "no perceptual hash", "phash": None},
    {"label": "the duration as text", "meta": {**META, "duration": "7.25"}},
    {"label": "no facts", "meta": None, "ctx": True},
    {"label": "a name in capitals", "name": "Movie.MP4"},
]

MANIFEST = {"path": "<path>", "size": "<size>", "mtime_ns": "<mtime>", "uploaded_oshash": "up-hash", "video_phash": "up-ph",
            "video_meta": {"height": 1080, "width": 1920}, "index_stage": STAGE, "prepared_at": 1.5}
REGISTERS = [
    {"label": "a local upload, the index copied", "manifest": MANIFEST},
    {"label": "the copy failing, rebuilt", "manifest": MANIFEST, "copy": False},
    {"label": "the copy failing, not rebuilt", "manifest": MANIFEST, "copy": False, "persist": False},
    {"label": "no staged message", "manifest": {**MANIFEST, "index_stage": {**STAGE, "message_id": 0}}},
    {"label": "no stage", "manifest": {**MANIFEST, "index_stage": None}},
    {"label": "another size sent", "manifest": {**MANIFEST, "index_stage": {**STAGE, "source_size": 9}}, "message": 26},
    {"label": "the stage without its size", "manifest": {**MANIFEST, "index_stage": {"source_channel": -5, "message_id": 77}}},
    {"label": "a stage size unreadable", "manifest": {**MANIFEST, "index_stage": {**STAGE, "source_size": "big"}}},
    {"label": "no facts in the manifest", "manifest": {**MANIFEST, "video_meta": {}}},
    {"label": "no facts anywhere", "manifest": {**MANIFEST, "video_meta": None}, "meta": None},
    {"label": "an empty fingerprint in the manifest", "manifest": {**MANIFEST, "uploaded_oshash": "", "video_phash": None}},
    {"label": "the manifest for another size", "manifest": {**MANIFEST, "size": 1}},
    {"label": "the manifest for another time", "manifest": {**MANIFEST, "mtime_ns": 5}},
    {"label": "the manifest unreadable", "manifest": "not json"},
    {"label": "the manifest a list", "manifest": [1, 2]},
    {"label": "no manifest, the index staged", "manifest": None},
    {"label": "no manifest, the copy failing", "manifest": None, "copy": False},
    {"label": "no manifest, nothing staged", "manifest": None, "stage": None},
    {"label": "no manifest, the index failing", "manifest": None, "stage": "raise"},
    {"label": "no manifest, the fingerprint failing", "manifest": None, "hash": "raise"},
    {"label": "the file gone", "file": "absent"},
    {"label": "a Telegram copy", "file": None, "message": 26, "source": [str(SRC), 10]},
    {"label": "a Telegram copy with its probe", "file": None, "message": 26, "source": [str(SRC), 11]},
    {"label": "a Telegram copy, the source unknown", "file": None, "message": 26, "source": [str(SRC), 99]},
    {"label": "a Telegram copy, the source not a channel", "file": None, "message": 26, "source": ["abc", 10]},
    {"label": "a Telegram copy, the copy failing", "file": None, "message": 26, "source": [str(SRC), 10], "copy": "raise"},
    {"label": "the message given", "manifest": MANIFEST, "given": True},
    {"label": "another message given", "manifest": MANIFEST, "given": 26},
    {"label": "no client", "manifest": MANIFEST, "client": False},
    {"label": "the message gone", "manifest": MANIFEST, "message": 99},
    {"label": "a text message", "file": None, "message": 27, "source": [str(SRC), 10]},
    {"label": "the read failing", "manifest": MANIFEST, "faults": [{"method": "get_messages", "call": 1, "error": "connection"}]},
    {"label": "the location failing", "manifest": MANIFEST, "location": "raise"},
    {"label": "the location not saved", "manifest": MANIFEST, "location": False},
    {"label": "the removal failing", "manifest": MANIFEST, "remove": "raise"},
    {"label": "the rebuild failing", "manifest": MANIFEST, "copy": False, "persist": "raise"},
    {"label": "by the channel's text", "manifest": MANIFEST, "destination": None, "channel": f"  {DST} "},
    {"label": "a channel that is not one", "destination": None, "channel": "library"},
    {"label": "no message id", "message": 0},
    {"label": "no destination", "destination": None, "channel": ""},
    {"label": "an empty file, the message gone", "manifest": None, "message": 99, "file_size": 0, "copy": False},
    {"label": "the location saved only first", "manifest": MANIFEST, "location": [True, False]},
]


def content(size: int) -> bytes:
    return bytes((i * 13 + 1) & 0xFF for i in range(size))


def norm(value, folder: Path):
    text = json.dumps(value, ensure_ascii=False)
    return json.loads(text.replace(str(folder), "<folder>"))


class Host:
    """The stand-ins of one case, with what each was asked."""

    def __init__(self, case: dict, folder: Path):
        self.case, self.folder = case, folder
        self.calls: list = []
        self.activity: list = []
        self.logs: list = []

    def raising(self, key: str, value=None):
        if self.case.get(key) == "raise":
            raise OSError(f"{key} failed")
        return value

    def install(self):
        host, case, folder = self, self.case, self.folder

        async def ensure_assets(db, video_path, source_oshash=None, *, metadata=None, force=False, ctx=None):
            host.calls.append(["ensure_assets", str(video_path), source_oshash, metadata, force, ctx is not None])
            host.raising("still")
            p = folder / "rep.jpg"
            if case.get("still", 1) is not None:
                p.write_bytes(content(int(case.get("still", 1500))))
            return p

        async def ensure_sheet(db, video_path, source_oshash=None, *, metadata=None, force=False, ctx=None, display_filename=None):
            host.calls.append(["ensure_contact_sheet", str(video_path), source_oshash, metadata, force, ctx is not None, display_filename])
            p = folder / "sheet.jpg"
            p.write_bytes(content(int(case.get("sheet", 2500))))
            return p

        def frames(video_path):
            return folder / "frames"

        def quality(frames_dir):
            host.calls.append(["frame_quality", str(frames_dir)])
            host.raising("quality")
            return dict(case.get("quality", GOOD))

        def receipt(frames_dir, q):
            host.calls.append(["save_frame_validation", str(frames_dir), q])
            return case.get("receipt", True)

        def sprite(frames_dir):
            host.calls.append(["build_grid_sprite", str(frames_dir)])
            return case.get("sprite", True)

        def oshash(path):
            host.calls.append(["oshash_file", str(path)])
            host.raising("hash")
            return "up-hash"

        def phash(frames_dir, duration):
            host.calls.append(["phash", str(frames_dir), duration])
            return case.get("phash", "up-ph")

        def prepare(path):
            host.calls.append(["prepare_index", str(path)])
            host.raising("stage")
            return dict(STAGE) if case.get("stage", 1) is not None else None

        def update(channel, message_id, message):
            host.calls.append(["update_location", channel, message_id, int(message.id)])
            host.raising("location")
            told = case.get("location", True)
            if isinstance(told, list):
                return told[sum(1 for c in host.calls if c[0] == "update_location") - 1]
            return told

        def copy(src_channel, src_message, dst_channel, dst_message, size):
            host.calls.append(["copy_index", src_channel, src_message, dst_channel, dst_message, size])
            host.raising("copy")
            return case.get("copy", True)

        def remove(path):
            host.calls.append(["remove_stage", str(path)])
            host.raising("remove")

        def persist(channel, message_id, path, message):
            host.calls.append(["persist_index", channel, message_id, str(path), int(message.id)])
            host.raising("persist")
            return case.get("persist", True)

        class Clock(datetime_module.datetime):
            @classmethod
            def now(cls, tz=None):
                return datetime_module.datetime.fromisoformat(NOW)

        self.saved = (thumbnail_cache.ensure_local_playback_assets, thumbnail_cache.ensure_local_playback_contact_sheet,
                      thumbnail_cache.local_playback_snapshot_frames_path, preview_prefetch.frame_quality_sync,
                      preview_prefetch.save_frame_validation_sync, preview_prefetch.build_grid_sprite_sync, fingerprint.oshash_file,
                      perceptual.stash_video_phash_from_snapshots, pic.prepare_local_file_index, pic.update_telegram_location,
                      pic.copy_cached_playback_index_assets, pic.remove_local_file_index_stage, pic.persist_local_file_index,
                      config.PLAYER_CACHE_DIR, time.time, datetime_module.datetime)
        (thumbnail_cache.ensure_local_playback_assets, thumbnail_cache.ensure_local_playback_contact_sheet,
         thumbnail_cache.local_playback_snapshot_frames_path, preview_prefetch.frame_quality_sync,
         preview_prefetch.save_frame_validation_sync, preview_prefetch.build_grid_sprite_sync, fingerprint.oshash_file,
         perceptual.stash_video_phash_from_snapshots, pic.prepare_local_file_index, pic.update_telegram_location,
         pic.copy_cached_playback_index_assets, pic.remove_local_file_index_stage, pic.persist_local_file_index) = (
            ensure_assets, ensure_sheet, frames, quality, receipt, sprite, oshash, phash, prepare, update, copy, remove, persist)
        config.PLAYER_CACHE_DIR, time.time, datetime_module.datetime = str(folder / "cache"), (lambda: CLOCK), Clock

    def restore(self):
        (thumbnail_cache.ensure_local_playback_assets, thumbnail_cache.ensure_local_playback_contact_sheet,
         thumbnail_cache.local_playback_snapshot_frames_path, preview_prefetch.frame_quality_sync,
         preview_prefetch.save_frame_validation_sync, preview_prefetch.build_grid_sprite_sync, fingerprint.oshash_file,
         perceptual.stash_video_phash_from_snapshots, pic.prepare_local_file_index, pic.update_telegram_location,
         pic.copy_cached_playback_index_assets, pic.remove_local_file_index_stage, pic.persist_local_file_index,
         config.PLAYER_CACHE_DIR, time.time, datetime_module.datetime) = self.saved


def database(schema: list):
    conn = sqlite3.connect(":memory:", check_same_thread=False)
    conn.row_factory = sqlite3.Row
    for sql in schema + ROWS:
        conn.execute(sql)
    conn.commit()
    return conn


def dump(conn) -> dict:
    conn.row_factory = None
    out = {
        "media": [list(r) for r in conn.execute(
            "SELECT id,source_channel,source_message_id,uploaded_oshash,uploaded_probe_json,video_phash,oshash,updated_at FROM media ORDER BY id")],
        "resource_state": [list(r) for r in conn.execute(
            "SELECT media_id,catalogue_state,fingerprint_state,last_reason,updated_at FROM resource_state ORDER BY media_id")],
    }
    conn.row_factory = sqlite3.Row
    return out


def manifests(folder: Path) -> list:
    root = folder / "cache" / "prepared_delivery_assets"
    return sorted(json.loads(p.read_text(encoding="utf-8")) for p in root.glob("*.json")) if root.is_dir() else []


async def prepare(case: dict, folder: Path, host: Host) -> dict:
    video = folder / case.get("name", "movie.mp4")
    if case.get("source", 1) is not None:
        video.write_bytes(content(int(case.get("source", SIZE))))
    db = SimpleNamespace(log=lambda message, level="INFO": host.logs.append([message, level]))
    ctx = None
    if case.get("ctx"):
        ctx = SimpleNamespace(db=db, activity=lambda message, **kw: host.activity.append([message, kw["operation"], kw["current_item"], kw["event"],
                                                                                         kw["details"]]))
    try:
        rep, sheet = await dp.prepare_local_delivery_assets(
            db, video, source_oshash=case.get("oshash"), video_meta=case.get("meta", META), force=case.get("force", False), ctx=ctx,
            display_filename=case.get("display"))
        result = {"ok": [str(rep), str(sheet)]}
    except Exception as exc:  # noqa: BLE001 - the error is what is recorded
        result = {"error": type(exc).__name__, "text": str(exc)}
    written = manifests(folder)
    if video.is_file():
        st_mtime = video.stat().st_mtime_ns
        for m in written:
            if m.get("mtime_ns") == st_mtime:
                m["mtime_ns"] = "<mtime>"
            if m.get("path") == str(video.resolve(strict=False)):
                m["path"] = "<path>"
    return {"result": result, "manifests": written}


NAMED = [("/data/Videos/movie.mp4", 400_000, 1_767_000_000_123_456_789), ("/data/Videos/Movie.MP4", 400_000, 1_767_000_000_123_456_789),
         (r"C:\Users\Ann\Videos\Holiday Film.mkv", 1, 0), ("/srv/Ünïcode Straße/ﬁlm.mp4", 5_000_000_000, 1_600_000_000_000_000_001)]


def names() -> list:
    """The manifest name Python's own `_inspect_prepared_delivery_file` gives a file of this resolved path, size and time."""
    out = []
    for resolved, size, mtime in NAMED:
        stand_in = SimpleNamespace(is_file=lambda: True, stat=lambda size=size, mtime=mtime: SimpleNamespace(st_size=size, st_mtime_ns=mtime),
                                   resolve=lambda strict=False, resolved=resolved: resolved)
        _stat, manifest_path, _prepared = dp._inspect_prepared_delivery_file(stand_in, Path("manifests"))
        out.append({"resolved": resolved, "size": size, "mtime_ns": mtime, "name": manifest_path.name})
    return out


async def register(case: dict, folder: Path, host: Host, conn) -> dict:
    fake = FakeTelegram({**WORLD, "faults": case.get("faults", [])})
    video = folder / "movie.mp4"
    video.write_bytes(content(case.get("file_size", SIZE)))
    manifest_path = None
    given = case.get("manifest")
    if given is not None:
        st = video.stat()
        root = folder / "cache" / "prepared_delivery_assets"
        root.mkdir(parents=True, exist_ok=True)
        manifest_path = dp._inspect_prepared_delivery_file(video, root)[1]
        if isinstance(given, dict):
            text = json.dumps({k: ({"<path>": str(video.resolve()), "<size>": st.st_size, "<mtime>": st.st_mtime_ns}.get(v, v)
                                   if isinstance(v, str) else v) for k, v in given.items()})
        else:
            text = given if isinstance(given, str) else json.dumps(given)
        manifest_path.write_text(text, encoding="utf-8")
    db = SimpleNamespace(conn=conn, lock=threading.RLock(), log=lambda message, level="INFO": host.logs.append([message, level]))
    file = case.get("file", "movie")
    file_path = None if file is None else (video if file == "movie" else folder / "absent.mp4")
    message_id = case.get("message", 25)
    destination = case.get("destination", DST)
    given_message = None
    if case.get("given"):
        given_message = await fake.get_messages(DST, ids=25 if case["given"] is True else case["given"])
        fake.calls.clear()
    source = case.get("source", ["", 0])
    result = await dp.register_verified_playback_assets(
        db, fake if case.get("client", True) else None, destination, case.get("channel", ""), message_id, source_channel=source[0],
        source_message_id=source[1], file_path=file_path, video_meta=case.get("meta", META), destination_message=given_message)
    return {"result": result, "manifest_left": manifest_path.exists() if manifest_path is not None else None,
            "calls_telegram": dict(sorted(fake.calls.items()))}


async def record() -> dict:
    out: dict = {"world": WORLD, "now": NOW, "clock": CLOCK, "size": SIZE, "meta": META, "good": GOOD, "stage": STAGE, "rows": ROWS,
                 "names": names()}
    with tempfile.TemporaryDirectory() as base:
        _tpl, schema = caption_vectors.template(Path(base), TABLES)
    out["schema"] = schema
    for section, cases in (("prepares", PREPARES), ("registers", REGISTERS)):
        out[section] = []
        for case in cases:
            with tempfile.TemporaryDirectory() as tmp:
                folder = Path(tmp)
                host = Host(case, folder)
                host.install()
                conn = database(schema)
                try:
                    got = await (prepare(case, folder, host) if section == "prepares" else register(case, folder, host, conn))
                finally:
                    host.restore()
                row = {**case, **got, "calls": host.calls, "activity": host.activity, "logs": host.logs}
                if section == "registers":
                    row["tables"] = dump(conn)
                out[section].append(norm(row, folder))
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
