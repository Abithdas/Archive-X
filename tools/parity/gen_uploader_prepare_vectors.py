"""Record the local uploader's preparation (`engines/uploader.py`: `prepare_video_async`, with `media_utils.is_telegram_direct_streamable_meta`
and `media_tools._encoder_args`) and its readiness checks (`_require_local_upload_assets_ready`, `_already_prepared_local_media`,
`_filter_local_upload_candidates`) for `ax_telegram::uploader`.

FFmpeg is stood in for: the index-first copy answers the case's exit code and error output (and writes the case's output, half of it
first when the case is slow), the encode writes the case's progress lines; the probe answers the case's facts. The job's reports, the
command and the result are recorded. The checks run on a small database in a fresh folder (`<folder>` in the cases), with the frame
validation given by the case.

`crates/ax-telegram/tests/uploader_prepare.rs` replays them.

    python tools/parity/gen_uploader_prepare_vectors.py            # rewrite the cases
    python tools/parity/gen_uploader_prepare_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import contextlib
import json
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "uploader_prepare_cases.json"

from telegram_archive.core import resource_registry  # noqa: E402
from telegram_archive.engines import media_utils, preview_prefetch, thumbnail_cache  # noqa: E402
from telegram_archive.engines import uploader as u  # noqa: E402
from telegram_archive.playback import media_tools  # noqa: E402

MP4 = {"format_name": "mov,mp4,m4a,3gp,3g2,mj2", "video_codec": "h264", "audio_codec": "aac", "width": 1920, "height": 1080, "duration": 60.0}
STREAMABLE = [
    (MP4, "a.mp4"), (MP4, None), ({**MP4, "format_name": "matroska,webm"}, "a.mkv"), ({**MP4, "format_name": "matroska,webm"}, "a.MOV"),
    ({**MP4, "format_name": ""}, "a.m4v"), ({**MP4, "format_name": None}, ""), ({**MP4, "format_name": " MP4 , x"}, None),
    ({**MP4, "video_codec": "hevc"}, "a.mp4"), ({**MP4, "video_codec": "H265"}, "a.mp4"), ({**MP4, "video_codec": "avc1"}, "a.mp4"),
    ({**MP4, "video_codec": "vp9"}, "a.mp4"), ({**MP4, "video_codec": "", "codec": "h264"}, "a.mp4"), ({**MP4, "video_codec": None}, "a.mp4"),
    ({**MP4, "audio_codec": "mp3"}, "a.mp4"), ({**MP4, "audio_codec": ""}, "a.mp4"), ({**MP4, "audio_codec": "", "acodec": "opus"}, "a.mp4"),
    ({**MP4, "audio_codec": "MP4A"}, "a.mp4"), ({**MP4, "width": 0}, "a.mp4"), ({**MP4, "height": "1080"}, "a.mp4"),
    ({**MP4, "height": "tall"}, "a.mp4"), ({**MP4, "duration": 0}, "a.mp4"), ({**MP4, "duration": "61.5"}, "a.mp4"),
    ({**MP4, "duration": [1]}, "a.mp4"), ({**MP4, "format_name": 5}, "a.mp4"), ({**MP4, "video_codec": 264}, "a.mp4"), ({}, "a.mp4"),
    ({**MP4, "width": -1}, "a.mp4"), ({**MP4, "format_name": "mp4"}, "dir/a.TS"),
]

ENCODERS = [(e, s, h, f) for e in ("libx264", "h264_nvenc", "h264_qsv", "h264_amf", "h264_videotoolbox") for s in ("full", "plain", "bare")
            for h, f in ((1080, 30.0), (720, 29.97), (480, 25.0), (2160, 60.0), (1440, 10.25), (0, 0.0), (1000, 5.0), (700, 30.0), (699, 30.0))]

SLOW = "slow"


def box(kind: str, size: int) -> bytes:
    return size.to_bytes(4, "big") + kind.encode() + b"\0" * (size - 8)


FIRST = box("ftyp", 16) + box("moov", 24) + box("mdat", 64)
LATER = box("ftyp", 16) + box("mdat", 64) + box("moov", 24)

PREPARES = [
    {"label": "ready to stream", "name": "Clip.mp4", "bytes": "first", "meta": MP4},
    {"label": "its index moved to the front", "name": "Clip.mp4", "bytes": "later", "meta": MP4, "remux": {"code": 0, "out": 50}},
    {"label": "moved into the work folder", "name": "Clip.mov", "bytes": "later", "meta": MP4, "work": True, "remux": {"code": 0, "out": 50}},
    {"label": "the copy failing", "name": "Clip.mp4", "bytes": "later", "meta": MP4, "remux": {"code": 1, "stderr": "x" * 1300 + "tail"}},
    {"label": "the copy failing silently", "name": "Clip.mp4", "bytes": "later", "meta": MP4, "remux": {"code": 1, "stderr": ""}},
    {"label": "the copy writing nothing", "name": "Clip.mp4", "bytes": "later", "meta": MP4, "remux": {"code": 0}},
    {"label": "the copy writing an empty file", "name": "Clip.mp4", "bytes": "later", "meta": MP4, "remux": {"code": 0, "out": 0}},
    {"label": "the copy timing out", "name": "Clip.mp4", "bytes": "later", "meta": MP4, "remux": {"timeout": True}},
    {"label": "the copy not starting", "name": "Clip.mp4", "bytes": "later", "meta": MP4, "remux": {"missing": True}},
    {"label": "a slow copy", "name": "Clip.mp4", "bytes": "later", "meta": MP4, "remux": {"code": 0, "out": 112, SLOW: True}},
    {"label": "no FFmpeg for a streamable file", "name": "Clip.mp4", "bytes": "later", "meta": MP4, "ffmpeg": None},
    {"label": "no FFmpeg for an encode", "name": "Clip.mkv", "bytes": "later", "meta": {**MP4, "format_name": "matroska"}, "ffmpeg": ""},
    {"label": "an encode", "name": "Clip.mkv", "bytes": "later", "meta": {**MP4, "format_name": "matroska"}, "total": 4, "index": 1,
     "encode": {"code": 0, "out": True, "lines": ["frame=1", "out_time_ms=0", "out_time_ms=6000000", "out_time_ms=6100000", "out_time_ms=N/A",
                                                  " out_time_ms=30000000 ", "out_time_ms=-5", "out_time_ms=90000000", "progress=end"]}},
    {"label": "an encode on the hardware encoder", "name": "Clip.ts", "bytes": "later", "work": True, "encoder": ["h264_nvenc", "plain"],
     "meta": {"format_name": "mpegts", "codec": "mpeg2video", "width": 720, "height": 576, "duration": 10, "fps": "25"},
     "encode": {"code": 0, "out": True, "lines": ["out_time_ms=5000000"]}},
    {"label": "an encode of a tall video", "name": "Clip.webm", "bytes": "later",
     "meta": {"format_name": "webm", "video_codec": "vp9", "width": 2160, "height": 3840, "duration": 0, "fps": 0},
     "encode": {"code": 0, "out": True, "lines": ["out_time_ms=5000000"]}},
    {"label": "an encode failing", "name": "Clip.avi", "bytes": "later", "meta": {"format_name": "avi", "width": 640, "height": 480},
     "encode": {"code": 1, "stderr": "  Invalid data found  \n", "lines": []}},
    {"label": "an encode failing silently", "name": "Clip.avi", "bytes": "later", "meta": {"format_name": "avi", "width": 640, "height": 480},
     "encode": {"code": 2, "stderr": "", "lines": []}},
    {"label": "an encode writing nothing", "name": "Clip.avi", "bytes": "later", "meta": {"format_name": "avi", "width": 640, "height": 480},
     "encode": {"code": 0, "stderr": "", "lines": []}},
    {"label": "an encode not starting", "name": "Clip.avi", "bytes": "later", "meta": {"format_name": "avi", "width": 640, "height": 480},
     "encode": {"missing": True}},
    {"label": "no size to encode", "name": "Clip.avi", "bytes": "later", "meta": {"format_name": "avi", "width": 0, "height": 480}},
    {"label": "a size that does not read", "name": "Clip.avi", "bytes": "later", "meta": {"format_name": "avi", "width": "wide", "height": 480}},
    {"label": "a frame rate that does not read", "name": "Clip.avi", "bytes": "later", "meta": {"format_name": "avi", "width": 640, "height": 480, "fps": "fast"}},
    {"label": "a duration that does not read", "name": "Clip.mp4", "bytes": "later", "meta": {**MP4, "duration": "long"}},
    {"label": "a duration of the wrong kind", "name": "Clip.mp4", "bytes": "later", "meta": {**MP4, "duration": {"a": 1}}},
    {"label": "the probe failing", "name": "Clip.mp4", "bytes": "later", "meta": None},
    {"label": "an encode for a job of no items", "name": "Clip.avi", "bytes": "later", "total": 0, "index": 0,
     "meta": {"format_name": "avi", "width": 640, "height": 480, "duration": 10}, "encode": {"code": 0, "out": True, "lines": ["out_time_ms=2500000"]}},
    {"label": "an encode with no height", "name": "Clip.avi", "bytes": "later", "meta": {"format_name": "avi", "width": 640, "height": None}},
]

SCHEMA = """
CREATE TABLE media(id INTEGER PRIMARY KEY, source_channel TEXT, source_message_id INTEGER, filename TEXT, size INTEGER);
CREATE TABLE resource_state(media_id INTEGER PRIMARY KEY, catalogue_state TEXT, snapshot_state TEXT);
CREATE TABLE asset_registry(id INTEGER PRIMARY KEY, media_id INTEGER, asset_type TEXT, state TEXT, path TEXT, updated_at TEXT);
"""

GOOD = {"ready": True, "frame_count": 36, "corrupt_frames": []}
READY = [
    {"label": "ready"},
    {"label": "no file", "file": None},
    {"label": "an empty file", "file": 0},
    {"label": "no row", "media_id": 99},
    {"label": "not a local upload", "row": {"source_channel": "-1001"}},
    {"label": "no name", "row": {"filename": "  "}},
    {"label": "no inventory", "state": {"catalogue_state": "PENDING"}},
    {"label": "no state at all", "state": None},
    {"label": "snapshots pending", "state": {"snapshot_state": "PENDING"}},
    {"label": "no representative", "asset": None},
    {"label": "the representative gone", "asset": {"file": None}},
    {"label": "the representative empty", "asset": {"file": 0}},
    {"label": "the representative not ready", "asset": {"state": "PENDING"}},
    {"label": "the newer representative kept", "asset": {"older": True}},
    {"label": "frames not ready", "quality": {"ready": False, "frame_count": "many"}},
    {"label": "frames too few", "quality": {**GOOD, "frame_count": 35}},
    {"label": "frames counted as text", "quality": {**GOOD, "frame_count": "36"}},
    {"label": "a count that does not read", "quality": {**GOOD, "frame_count": "many"}},
    {"label": "corrupt frames", "quality": {**GOOD, "corrupt_frames": ["frame_03.jpg"]}},
    {"label": "everything missing", "row": {"source_channel": None, "filename": None}, "state": None, "asset": None, "quality": {}},
    {"label": "everything missing, quietly", "row": {"source_channel": None}, "log": False},
    {"label": "the tables made first", "ensure": True},
    {"label": "the validation failing", "quality": "raise"},
]

OSHASH = "clip-one-oshash"   # any text: the inventory id is its digest (a hex one reads as a key to the secret scan)
PREPARED = [
    {"label": "reused", "items": [{"oshash": OSHASH, "path": "{f}/Clip One.mp4", "metadata_signature": {"size": 5}, "metadata": {"title": "x"},
                                   "filename": "Shown.mp4"}]},
    {"label": "named by the file", "items": [{"oshash": OSHASH, "path": "{f}/./Clip One.mp4", "metadata_signature": {"size": "5"}}]},
    {"label": "the size changed", "items": [{"oshash": OSHASH, "path": "{f}/Clip One.mp4", "metadata_signature": {"size": 6}}]},
    {"label": "no size known", "items": [{"oshash": OSHASH, "path": "{f}/Clip One.mp4"}]},
    {"label": "no size known, none staged", "size": None, "items": [{"oshash": OSHASH, "path": "{f}/Clip One.mp4"}]},
    {"label": "a size of 0 staged", "size": 0, "items": [{"oshash": OSHASH, "path": "{f}/Clip One.mp4", "metadata_signature": {"size": 0}}]},
    {"label": "a hash with spaces", "items": [{"oshash": f"  {OSHASH} ", "path": "{f}/Clip One.mp4", "metadata_signature": {"size": 5}}]},
    {"label": "no hash", "items": [{"oshash": "  ", "path": "{f}/Clip One.mp4", "metadata_signature": {"size": 5}}]},
    {"label": "no path", "items": [{"oshash": OSHASH, "metadata_signature": {"size": 5}}]},
    {"label": "another hash", "items": [{"oshash": "other-oshash", "path": "{f}/Clip One.mp4", "metadata_signature": {"size": 5}}]},
    {"label": "not ready", "quality": {"ready": False}, "items": [{"oshash": OSHASH, "path": "{f}/Clip One.mp4", "metadata_signature": {"size": 5}}]},
    {"label": "metadata of the wrong kind", "items": [{"oshash": OSHASH, "path": "{f}/Clip One.mp4", "metadata_signature": {"size": 5}, "metadata": "x"}]},
    {"label": "the same file twice", "items": [
        {"oshash": OSHASH, "path": "{f}/Clip One.mp4", "metadata_signature": {"size": 5}, "filename": "First.mp4"},
        {"oshash": OSHASH, "path": "{f}/sub/../Clip One.mp4", "metadata_signature": {"size": 5}, "filename": "Second.mp4"},
        "not an item"]},
    {"label": "none", "items": []},
]

FILTERS = [
    {"owned": ["{f}/a.mp4", "{f}/SUB/b.mkv"], "videos": ["{f}/a.mp4", "{f}/A.MP4", "{f}/sub/b.mkv", "{f}/c.mp4"]},
    {"owned": [], "videos": ["{f}/a.mp4"]},
    {"table": False, "videos": ["{f}/a.mp4"]},
]


def norm(value, folder: Path):
    if isinstance(value, str):
        for f in (str(folder.resolve()).casefold(), str(folder.resolve()), str(folder)):
            value = value.replace(f, "<folder>")
        return value.replace("\\", "/")
    if isinstance(value, list):
        return [norm(v, folder) for v in value]
    if isinstance(value, dict):
        return {norm(k, folder): norm(v, folder) for k, v in value.items()}
    return value


def outcome_error(exc: BaseException) -> dict:
    return {"error": type(exc).__name__, "text": str(exc)}


class Ctx:
    def __init__(self):
        self.reports = []

    def report(self, **kw):
        self.reports.append([kw.get("completed"), kw.get("total"), kw.get("current_item"), kw.get("operation"), kw.get("progress")])

    async def blocking(self, fn, *args, **kw):
        return fn(*args, **kw)

    async def cancellable(self, fn, activity=False):
        return await fn()


async def prepare_case(case: dict, folder: Path) -> dict:
    src = folder / case["name"]
    src.write_bytes(FIRST if case["bytes"] == "first" else LATER)
    ctx = Ctx()
    calls = []
    remux, encode = case.get("remux") or {}, case.get("encode") or {}

    def fake_probe(_ffprobe, _path):
        if case["meta"] is None:
            raise RuntimeError("Media probe failed for Clip.mp4: no streams")
        return dict(case["meta"])

    class FakePopen:
        def __init__(self, cmd, **_kw):
            calls.append([str(c) for c in cmd])
            if remux.get("missing"):
                raise FileNotFoundError(2, "No such file or directory", "ffmpeg")
            self.out = Path(cmd[-1])
            self.returncode = None
            self.done = False

        def communicate(self, timeout=None):
            if self.done:
                return "", ""
            self.done = True
            if remux.get("timeout"):
                raise subprocess.TimeoutExpired("ffmpeg", timeout)
            if "out" in remux:
                if remux.get(SLOW):
                    self.out.write_bytes(b"m" * (remux["out"] // 2))
                    time.sleep(2.5)
                self.out.write_bytes(b"m" * remux["out"])
            self.returncode = remux.get("code", 0)
            return "", remux.get("stderr", "")

        def kill(self):
            self.returncode = -9

        def poll(self):
            return self.returncode

    class FakeStream:
        def __init__(self, lines):
            self.lines = [(line + "\n").encode() for line in lines]

        async def readline(self):
            return self.lines.pop(0) if self.lines else b""

    async def fake_exec(*cmd, **_kw):
        calls.append([str(c) for c in cmd])
        if encode.get("missing"):
            raise FileNotFoundError(2, "No such file or directory", "ffmpeg")
        out = Path(cmd[-1])

        class Proc:
            stdout = FakeStream(encode.get("lines", []))

            class stderr:  # noqa: N801
                @staticmethod
                async def read():
                    return encode.get("stderr", "").encode()

            @staticmethod
            async def wait():
                if encode.get("out"):
                    out.write_bytes(b"e" * 10)
                return encode.get("code", 0)

            @staticmethod
            def kill():
                pass

        return Proc()

    encoder, style = case.get("encoder", ["libx264", "full"])

    async def fake_encoder():
        return encoder

    keep = (u.probe, subprocess.Popen, asyncio.create_subprocess_exec, media_tools.best_h264_encoder, dict(media_tools._HW_STYLE))
    u.probe, subprocess.Popen, asyncio.create_subprocess_exec, media_tools.best_h264_encoder = fake_probe, FakePopen, fake_exec, fake_encoder
    media_tools._HW_STYLE[encoder] = style
    work = folder / ".archivex_upload_work" if case.get("work") else None
    try:
        got = await u.prepare_video_async(ctx, src, case.get("ffmpeg", "ffmpeg"), "ffprobe", case.get("index", 0), case.get("total", 1), work_dir=work)
        result = {"ok": str(got)}
    except Exception as exc:  # noqa: BLE001
        result = outcome_error(exc)
    finally:
        u.probe, subprocess.Popen, asyncio.create_subprocess_exec, media_tools.best_h264_encoder = keep[:4]
        media_tools._HW_STYLE.clear()
        media_tools._HW_STYLE.update(keep[4])
    return norm({**case, "result": result, "reports": ctx.reports, "calls": calls}, folder)


class Db:
    def __init__(self, conn):
        self.conn = conn
        self.lock = threading.RLock()
        self.logs = []

    @contextlib.contextmanager
    def reading_unfiltered(self):
        with self.lock:   # one connection read from the prepared check's worker threads: one at a time, as a real connection pool serves them
            yield self.conn

    def log(self, message, level="INFO"):
        self.logs.append([message, level])


def world(folder: Path, case: dict) -> tuple[Db, Path]:
    conn = sqlite3.connect(":memory:", check_same_thread=False)   # the prepared check reads it from its worker threads
    conn.row_factory = sqlite3.Row
    conn.executescript(SCHEMA)
    video = folder / "Clip One.mp4"
    (folder / "sub").mkdir()   # so `sub/..` is the folder on every system (Linux does not read a path through a missing folder)
    size = case.get("file", 5)
    if size is not None:
        video.write_bytes(b"v" * size)
    row = {"source_channel": "local_upload", "filename": "Clip One.mp4", **case.get("row", {})}
    conn.execute("INSERT INTO media VALUES(7,?,?,?,?)", (row["source_channel"], u._local_message_id(OSHASH), row["filename"], case.get("size", 5)))
    if case.get("state", {}) is not None:
        state = {"catalogue_state": "COMPLETE", "snapshot_state": "READY", **case.get("state", {})}
        conn.execute("INSERT INTO resource_state VALUES(7,?,?)", (state["catalogue_state"], state["snapshot_state"]))
    if case.get("asset", {}) is not None:
        asset = {"file": 3, "state": "READY", **case.get("asset", {})}
        rep = folder / "rep.jpg"
        if asset["file"] is not None:
            rep.write_bytes(b"r" * asset["file"])
        conn.execute("INSERT INTO asset_registry(media_id,asset_type,state,path,updated_at) VALUES(7,'PLAYBACK_REPRESENTATIVE',?,?,'2026-01-02')",
                     (asset["state"], str(rep)))
        if asset.get("older"):
            conn.execute("INSERT INTO asset_registry(media_id,asset_type,state,path,updated_at) VALUES(7,'PLAYBACK_REPRESENTATIVE','READY',?,'2026-01-01')",
                         (str(folder / "gone.jpg"),))
    return Db(conn), video


@contextlib.contextmanager
def checks(case: dict, calls: list):
    quality = case.get("quality", GOOD)

    def fake_quality(frames):
        calls.append(["frame_quality", str(frames)])
        if quality == "raise":
            raise OSError(5, "Input/output error")
        return dict(quality)

    keep = (preview_prefetch.frame_quality_sync, thumbnail_cache.local_playback_snapshot_frames_path, resource_registry.ensure_resource_tables)
    preview_prefetch.frame_quality_sync = fake_quality
    thumbnail_cache.local_playback_snapshot_frames_path = lambda p: Path(p).parent / "frames" / Path(p).name
    resource_registry.ensure_resource_tables = lambda _db: calls.append(["ensure"])
    try:
        yield
    finally:
        preview_prefetch.frame_quality_sync, thumbnail_cache.local_playback_snapshot_frames_path, resource_registry.ensure_resource_tables = keep


def ready_case(case: dict, folder: Path) -> dict:
    db, video = world(folder, case)
    calls = []
    with checks(case, calls):
        try:
            got = {"ok": dict(u._require_local_upload_assets_ready(db, case.get("media_id", 7), video, log=case.get("log", True),
                                                                   ensure=case.get("ensure", False)))}
        except Exception as exc:  # noqa: BLE001
            got = outcome_error(exc)
    return norm({**case, "result": got, "logs": db.logs, "calls": calls}, folder)


def prepared_case(case: dict, folder: Path) -> dict:
    db, _video = world(folder, case)
    calls = []
    counter = {}
    items = [{k: (v.replace("{f}", str(folder)) if isinstance(v, str) else v) for k, v in i.items()} if isinstance(i, dict) else i
             for i in case["items"]]
    with checks(case, calls):
        got = u._already_prepared_local_media(db, items, counter)
    # the checks run eight at a time, so the order of their calls is not fixed: they are kept sorted
    calls = sorted(calls, key=lambda c: json.dumps(norm(c, folder)))
    return norm({**case, "ready": got, "done": counter.get("done", 0), "calls": calls}, folder)


def filter_case(case: dict, folder: Path) -> dict:
    conn = sqlite3.connect(":memory:")
    if case.get("table", True):
        conn.execute("CREATE TABLE automation_items(id INTEGER PRIMARY KEY, local_path TEXT)")
        conn.executemany("INSERT INTO automation_items(local_path) VALUES(?)", [(p.replace("{f}", str(folder)),) for p in case.get("owned", [])])
    db = SimpleNamespace(conn=conn, lock=threading.RLock())
    allowed, blocked = u._filter_local_upload_candidates(db, [Path(v.replace("{f}", str(folder))) for v in case["videos"]])
    return norm({**case, "allowed": [str(p) for p in allowed], "blocked": [str(p) for p in blocked]}, folder)


async def record() -> dict:
    out: dict = {
        "streamable": [{"meta": m, "filename": f, "streamable": media_utils.is_telegram_direct_streamable_meta(m, filename=f)} for m, f in STREAMABLE],
        "encoders": [],
    }
    keep = dict(media_tools._HW_STYLE)
    for e, s, h, f in ENCODERS:
        media_tools._HW_STYLE.clear()
        media_tools._HW_STYLE[e] = s
        out["encoders"].append({"encoder": e, "style": s, "height": h, "fps": f, "args": media_tools._encoder_args(e, h, f)})
    media_tools._HW_STYLE.clear()
    media_tools._HW_STYLE.update(keep)
    for section, cases, fn in (("prepares", PREPARES, prepare_case), ("ready", READY, ready_case), ("prepared", PREPARED, prepared_case),
                               ("filters", FILTERS, filter_case)):
        out[section] = []
        for case in cases:
            with tempfile.TemporaryDirectory() as tmp:
                got = fn(case, Path(tmp))
                out[section].append(await got if asyncio.iscoroutine(got) else got)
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
