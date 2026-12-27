"""Record the preparation of a local folder's videos (`engines/local_videos.py`: `file_of`, `probe`, `_frame`, `build_snapshots`,
`workers_for`, `_prepare_one`, `process`, `progress`; with `media_tools.summarize_probe`, `preview_prefetch.frame_times` and
`os.path.relpath`) for `ax_telegram::local_prepare`.

The pure part: FFprobe answers summarized, frame times, worker settings and relative paths. The folder cases each start from a copy of a
database made by Python's own `Database()` with a folder's rows, and run `process` with FFprobe and FFmpeg as stand-ins (`subprocess.run`)
that answer as the case says: FFprobe a chosen JSON, an exit code or a failure; FFmpeg a frame of 300 bytes, a frame too small, no frame,
an exit code or a failure, try by try per frame. The sprite and saved result (`ensure_local_preview_assets_sync`) and the card picture
(`_store_thumb_sync`) are stand-ins too; the readiness record is Python's own. Each records the commands run, the answer, the progress
left, the rows of `media`, `local_video_files`, `resource_state` and `resource_events`, and the frame files left.

`crates/ax-telegram/tests/local_prepare.rs` replays them.

    python tools/parity/gen_local_prepare_vectors.py            # rewrite the cases
    python tools/parity/gen_local_prepare_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import json
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(Path(__file__).resolve().parent))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "local_prepare_cases.json"

from gen_send_caption_vectors import template  # noqa: E402

from telegram_archive import config  # noqa: E402
from telegram_archive.engines import local_upload_bridge as lub  # noqa: E402
from telegram_archive.engines import local_videos as lv  # noqa: E402
from telegram_archive.engines import preview_prefetch as pp  # noqa: E402
from telegram_archive.engines import thumbnail_cache  # noqa: E402
from telegram_archive.playback import media_tools  # noqa: E402

NOW = "2026-12-26T09:00:00+00:00"
WALL = 1_766_739_600.25
LOCAL = "-9000000000001"
TABLES = ["media", "local_video_files", "local_sources", "resource_state", "resource_events", "telegram_document_registry",
          "telegram_document_locations", "asset_registry", "thumbnail_cache", "timeline_preview_cache"]
KEPT = {
    "media": "id,source_channel,source_message_id,oshash,duration,width,height,fps,bitrate,codec,audio_codec,orientation,resolution_category,updated_at",
    "local_video_files": "channel_id,message_id,path,probed,snapshots",
    "resource_state": "media_id,catalogue_state,snapshot_state,last_reason,updated_at",
    "resource_events": "media_id,event_type,reason,created_at",
}
START_ORDER = ["local_sources", "media", "local_video_files", "resource_state"]

VIDEO = {"codec_type": "video", "codec_name": "h264", "profile": "High", "level": 41, "pix_fmt": "yuv420p", "width": 1920, "height": 1080,
         "avg_frame_rate": "30000/1001", "duration": "12.5"}
AUDIO = {"codec_type": "audio", "codec_name": "aac", "profile": "LC", "channels": 2}
GOOD = {"format": {"duration": "60.000000", "format_name": "mov,mp4,m4a", "bit_rate": "5000000"}, "streams": [VIDEO, AUDIO]}

RAWS = [
    GOOD, {}, {"format": {}, "streams": []}, {"streams": [AUDIO, VIDEO]},
    {"streams": [{**VIDEO, "disposition": {"attached_pic": 1}}, {**VIDEO, "width": 640, "height": 360}]},
    {"streams": [{**VIDEO, "disposition": {"attached_pic": 0}}]}, {"streams": [VIDEO, {**VIDEO, "width": 1}]},
    {"streams": [AUDIO, {**AUDIO, "codec_name": "mp3"}]}, {"format": {"duration": "abc"}, "streams": [VIDEO]},
    {"format": {"duration": 0}, "streams": [VIDEO]}, {"format": {"duration": None}, "streams": [{**VIDEO, "duration": 7}]},
    {"format": {"duration": [1]}}, {"format": {"bit_rate": 123}}, {"format": {"bit_rate": "12.5"}}, {"format": {"bit_rate": "-5"}},
    {"format": {"bit_rate": 12.0}}, {"format": {"format_name": 5}}, {"streams": [{**VIDEO, "avg_frame_rate": "0/0"}]},
    {"streams": [{**VIDEO, "avg_frame_rate": "25"}]}, {"streams": [{**VIDEO, "avg_frame_rate": "a/b"}]},
    {"streams": [{**VIDEO, "avg_frame_rate": "24/1/1"}]}, {"streams": [{**VIDEO, "avg_frame_rate": " 50 / 2 "}]},
    {"streams": [{**VIDEO, "avg_frame_rate": 30}]}, {"streams": [{**VIDEO, "level": "-1"}]}, {"streams": [{**VIDEO, "level": "--1"}]},
    {"streams": [{**VIDEO, "level": "4.1"}]}, {"streams": [{**VIDEO, "width": "1280", "height": 720.9}]},
    {"streams": [{**VIDEO, "width": "wide"}]}, {"streams": [{**VIDEO, "width": [1]}]}, {"streams": [{**AUDIO, "channels": "two"}]},
    {"streams": [{**VIDEO, "codec_name": None, "profile": 0, "pix_fmt": ""}]}, {"streams": [{"codec_type": "data"}]},
    {"streams": "abc"}, {"streams": {"a": 1}}, {"streams": 5}, {"streams": [5]}, {"streams": [{"codec_type": "audio", "disposition": 5}]},
    {"streams": [{"codec_type": "video", "disposition": 5}]}, {"format": "x"}, {"format": []}, [], None, "text", 5,
    {"format": {"duration": "1.0005"}, "streams": [{**VIDEO, "avg_frame_rate": "1/3"}]}, {"format": {"duration": "2.0015"}},
]
DURATIONS = [0, -1, 0.5, 1, 10, 60.25, 3600, 1e-9]
SETTINGS = [None, "", "0", "1", "2", "3", "4", "5", "-3", " 3 ", "3.5", "x", 0, 3, 7, 3.9, True, False, [2], {"a": 1}, "1_0"]
RELPATHS = [("/a/b/c.mp4", "/a/b"), ("/a/b/c.mp4", "/a/b/"), ("/a/x/c.mp4", "/a/b"), ("/c.mp4", "/a/b"), ("/a/b", "/a/b"),
            ("/a/b/./c/../d.mp4", "/a/b"), ("/a/b/c", "/a/./b/../b"), ("/a/../../x", "/"), ("/a/bc/d", "/a/b")]

FILES = [("a.mp4", 101), ("b.mkv", 102), ("c.mp4", 103)]


def rows_sql(folder: str, case: dict) -> list[str]:
    out = [f"INSERT INTO local_sources(id,path,created_at) VALUES(1,'{folder}','{NOW}')"]
    for n, (name, mid) in enumerate(FILES[: case.get("videos", 1)]):
        out.append("INSERT INTO media(id,source_channel,source_message_id,filename,title,status,duration,updated_at) VALUES"
                   f"({n + 1},'{LOCAL}',{mid},'{name}','{name}','SCANNED',{case.get('duration', 'NULL')},'2020-01-01')")
        if "width" in case:
            out.append(f"UPDATE media SET width={case['width']} WHERE id={n + 1}")
        path = case.get("paths", {}).get(name, f"{folder}/{name}")
        probed, snaps = case.get("flags", {}).get(name, (0, 0))
        out.append(f"INSERT INTO local_video_files(channel_id,message_id,path,size,mtime,probed,snapshots) VALUES('{LOCAL}',{mid},'{path}',5,'',{probed},{snaps})")
    return out + case.get("sql", [])


CASES = [
    {"label": "one video probed and prepared"},
    {"label": "three videos, one worker", "videos": 3, "workers": "1"},
    {"label": "already probed, snapshots made", "flags": {"a.mp4": (1, 0)}, "duration": 30},
    {"label": "already probed, no duration", "flags": {"a.mp4": (1, 0)}},
    {"label": "probed and prepared before", "flags": {"a.mp4": (1, 1)}},
    {"label": "prepared before, probed again", "flags": {"a.mp4": (0, 1)}},
    {"label": "a probe that fails", "probe": {"code": 1}},
    {"label": "a probe that does not run", "probe": {"raise": True}},
    {"label": "a probe that is not JSON", "probe": {"stdout": "nope"}},
    {"label": "a probe of nothing", "probe": {"stdout": ""}},
    {"label": "a probe of a width that is a word", "probe": {"raw": {"streams": [{**VIDEO, "width": "wide"}]}}},
    {"label": "a probe that is a list", "probe": {"raw": [1]}},
    {"label": "a probe of a portrait video", "probe": {"raw": {"format": {"duration": "9"}, "streams": [{**VIDEO, "width": 1080, "height": 1920}]}}},
    {"label": "a probe without a duration", "probe": {"raw": {"streams": [{**VIDEO, "duration": None}]}}, "duration": 20},
    {"label": "a probe without a duration, none before", "probe": {"raw": {"streams": [{**VIDEO, "duration": None}]}}},
    {"label": "no FFprobe", "no_ffprobe": True, "duration": 15},
    {"label": "no FFmpeg", "no_ffmpeg": True},
    {"label": "a frame that fails once", "ffmpeg": {"frame_05.jpg": ["fail"]}},
    {"label": "a frame that needs the slow seek", "ffmpeg": {"frame_05.jpg": ["nofile"]}},
    {"label": "a frame from a second before", "ffmpeg": {"frame_36.jpg": ["small", "fail"]}},
    {"label": "a frame from the start", "ffmpeg": {"frame_36.jpg": ["small", "fail", "fail", "raise"]}},
    {"label": "a frame that never comes", "ffmpeg": {"frame_10.jpg": ["fail"] * 6}},
    {"label": "the first frame never comes, three videos", "videos": 3, "workers": "1", "ffmpeg": {"frame_01.jpg": ["fail"] * 6}},
    {"label": "the sprite not made", "assets": False},
    {"label": "a file gone", "remove": ["a.mp4"]},
    {"label": "a file outside its folder", "paths": {"a.mp4": "{outside}/a.mp4"}},
    {"label": "a file through the parent folder", "paths": {"a.mp4": "{folder}/../photos/a.mp4"}},
    {"label": "a folder not known", "sql": ["DELETE FROM local_sources"]},
    {"label": "a video without its media row", "sql": ["DELETE FROM media WHERE id=1"]},
    {"label": "a video without its readiness row", "sql": ["DELETE FROM resource_state WHERE media_id=1"]},
    {"label": "nothing to do", "flags": {"a.mp4": (1, 1)}, "videos": 1},
    {"label": "a worker setting of five", "workers": "5"},
    {"label": "a worker setting of a word", "workers": "many"},
    {"label": "a probe killed", "probe": {"code": -9}},
    {"label": "a frame of exactly the smallest size", "ffmpeg": {"frame_07.jpg": ["edge", "edge", "edge", "edge", "edge", "edge"]}},
    {"label": "a frame that fails but writes", "ffmpeg": {"frame_07.jpg": ["failwrite"] * 6}},
    {"label": "stale frames made again", "stale": True},
    {"label": "stale frames, a frame that writes nothing", "stale": True, "ffmpeg": {"frame_03.jpg": ["nofile"] * 6}},
    {"label": "stale frames, probed and prepared before", "stale": True, "flags": {"a.mp4": (1, 0)}, "duration": 30},
    # local_upload_bridge.seed, after the folder's own preparation or without it
    {"label": "seeded from wide frames", "ops": [["process"], ["seed", 101]]},
    {"label": "seeded twice", "ops": [["process"], ["seed", 101], ["seed", 101]]},
    {"label": "frames too narrow, rebuilt", "ops": [["process"], ["seed", 101]], "wide": False},
    {"label": "no frames yet, rebuilt", "ops": [["seed", 101]], "duration": 40, "width": 1920},
    {"label": "no frames, no duration", "ops": [["seed", 101]]},
    {"label": "no frames, the frames fail", "ops": [["seed", 101]], "duration": 40, "ffmpeg": {"frame_02.jpg": ["fail"] * 6}},
    {"label": "seeded, a narrow video", "ops": [["seed", 101]], "duration": 40, "width": 500},
    {"label": "seeded, a video of no width", "ops": [["seed", 101]], "duration": 40, "width": 0},
    {"label": "seeded, a video of a fractional width", "ops": [["seed", 101]], "duration": 40, "width": 700.7},
    {"label": "seeded, a duration as text", "ops": [["seed", 101]], "duration": "'25.5'"},
    {"label": "seeded, a codec and rate", "ops": [["process"], ["seed", 101]],
     "sql": ["UPDATE media SET codec='hevc',fps=29.97,height=1080 WHERE id=1"]},
    {"label": "seed of a video not in the library", "ops": [["seed", 999]]},
    {"label": "seed of a file gone", "ops": [["seed", 101]], "remove": ["a.mp4"], "duration": 40},
    {"label": "seed of a video without its file row", "ops": [["seed", 101]], "duration": 40, "sql": ["DELETE FROM local_video_files"]},
    {"label": "seed of an empty file", "ops": [["seed", 101]], "duration": 40, "empty": ["a.mp4"]},
    {"label": "stale frames, seeded as they are", "ops": [["seed", 101]], "stale": True},
    {"label": "stale frames, too narrow", "ops": [["seed", 101]], "stale": True, "wide": False, "duration": 40},
    {"label": "seeded over older assets", "ops": [["process"], ["seed", 101]], "old_assets": True},
    {"label": "three seeded", "videos": 3, "workers": "1", "ops": [["process"], ["seed", 103], ["seed", 101], ["seed", 102]]},
    {"label": "a short video", "probe": {"raw": {"format": {"duration": "0.4"}, "streams": [VIDEO]}}},
]


def fake_tools(case: dict, calls: list, folder: Path):
    tries: dict[str, int] = {}

    def run(cmd, capture_output=True, timeout=None, creationflags=0, stdin=None):
        shown = [str(c).replace(str(folder.parent), "<base>") for c in cmd]
        calls.append([shown, timeout])
        if cmd[0] == "ffprobe-bin":
            p = case.get("probe", {})
            if p.get("raise"):
                raise OSError(8, "Exec format error")
            out = p["stdout"].encode() if "stdout" in p else json.dumps(p.get("raw", GOOD)).encode()
            return SimpleNamespace(returncode=p.get("code", 0), stdout=out, stderr=b"")
        out = Path(cmd[-1])
        n = tries.get(out.name, 0)
        tries[out.name] = n + 1
        plan = case.get("ffmpeg", {}).get(out.name, [])
        what = plan[n] if n < len(plan) else "ok"
        if what == "raise":
            raise subprocess.TimeoutExpired(cmd, timeout)
        # a frame's size tells which frame it is (the card picture is one of them)
        sizes = {"ok": 300 + int(out.stem[-2:]), "small": 10, "edge": 256, "failwrite": 300}
        if what in sizes:
            out.write_bytes(b"j" * sizes[what])
        return SimpleNamespace(returncode=1 if what in ("fail", "failwrite") else 0, stdout=b"", stderr=b"")

    return run


def dump(conn) -> dict:
    out = {}
    for table, cols in KEPT.items():
        cur = conn.execute(f"SELECT {cols} FROM {table} ORDER BY 1,2")
        out[table] = {"columns": [c[0] for c in cur.description], "rows": [list(r) for r in cur]}
    return out


def run_case(base: Path, tpl: Path, n: int, case: dict) -> dict:
    from telegram_archive.core.database import Database
    root = base / f"case{n}"
    folder = root / "photos"
    folder.mkdir(parents=True)
    (root / "outside").mkdir()
    real = os.path.realpath(folder)
    for name, _mid in FILES:
        (folder / name).write_bytes(b"v" * 5)
        (root / "outside" / name).write_bytes(b"v" * 5)
    for name in case.get("empty", []):
        (folder / name).write_bytes(b"")
    for name in case.get("remove", []):
        (folder / name).unlink()
    if case.get("stale"):
        # frames of an earlier file at the same place, big enough to pass for frames
        stale = root / "cache" / "preview_frames" / LOCAL / "101_v7.frames"
        stale.mkdir(parents=True)
        for i in range(1, 37):
            (stale / f"frame_{i:02}.jpg").write_bytes(b"s" * 400)
    if case.get("old_assets"):
        # what an earlier seed of the file left, and a frame it no longer has
        old = thumbnail_cache.local_playback_snapshot_frames_path(Path(real) / "a.mp4")
        old.mkdir(parents=True)
        (old / "frame_37.jpg").write_bytes(b"o" * 50)
    db_path = root / "case.db"
    shutil.copy(tpl, db_path)
    conn = sqlite3.connect(db_path)
    start_sql = [s.replace("{folder}", real).replace("{outside}", os.path.realpath(root / "outside")) for s in rows_sql(real, case)]
    for sql in start_sql:
        conn.execute(sql)
    conn.commit()
    conn.close()
    d = Database(db_path)
    with d.lock:
        d.conn.execute("UPDATE resource_state SET updated_at=?", (NOW,))
        d.conn.commit()
        start = [[t, [c[0] for c in cur.description], [list(r) for r in cur]]
                 for t in START_ORDER for cur in [d.conn.execute(f"SELECT * FROM {t} ORDER BY rowid")]]
    calls: list = []
    events: list = []
    config.PLAYER_CACHE_DIR, config.THUMBNAIL_DIR = root / "cache", root / "thumbs"
    keep = (lv.subprocess, media_tools.find_ffmpeg, media_tools.find_ffprobe, media_tools.time, pp.ensure_local_preview_assets_sync,
            thumbnail_cache._store_thumb_sync, lv.time, config.now_iso, thumbnail_cache._snapshot_frames_meet_min_width,
            thumbnail_cache.record_local_playback_snapshot_sync)
    lv.subprocess = SimpleNamespace(run=fake_tools(case, calls, folder), DEVNULL=subprocess.DEVNULL, SubprocessError=subprocess.SubprocessError)
    media_tools.find_ffmpeg = lambda: None if case.get("no_ffmpeg") else "ffmpeg-bin"
    media_tools.find_ffprobe = lambda: None if case.get("no_ffprobe") else "ffprobe-bin"
    media_tools.time = SimpleNamespace(time=lambda: WALL)
    lv.time = SimpleNamespace(time=lambda: WALL)
    config.now_iso = lambda: NOW

    def assets(_db, cid, mid):
        events.append(["assets", cid, mid])
        return case.get("assets", True)

    def thumb(_db, cid, mid, _x, mime, w, h, data, source):
        events.append(["thumb", cid, mid, mime, w, h, len(data), source])

    def wide(frames, width):
        events.append(["wide", str(frames), width])
        return case.get("wide", True)

    def record(_db, video, fingerprint, snapshot, metadata):
        events.append(["record", str(video), fingerprint, str(snapshot), metadata])

    pp.ensure_local_preview_assets_sync, thumbnail_cache._store_thumb_sync = assets, thumb
    thumbnail_cache._snapshot_frames_meet_min_width, thumbnail_cache.record_local_playback_snapshot_sync = wide, record
    d.setting = lambda key, default=None: case.get("workers") if key == "local_prepare_workers" else default
    answers = []
    lv._state.clear()   # each case starts with no folder's progress, as a fresh board does
    try:
        for op in case.get("ops", [["process"]]):
            try:
                answers.append({"ok": lv.process(d, LOCAL) if op[0] == "process" else lub.seed(d, LOCAL, op[1])})
            except Exception as exc:  # noqa: BLE001 - every failure is recorded
                answers.append({"error": type(exc).__name__, "text": str(exc)})
    finally:
        (lv.subprocess, media_tools.find_ffmpeg, media_tools.find_ffprobe, media_tools.time, pp.ensure_local_preview_assets_sync,
         thumbnail_cache._store_thumb_sync, lv.time, config.now_iso, thumbnail_cache._snapshot_frames_meet_min_width,
         thumbnail_cache.record_local_playback_snapshot_sync) = keep
    progress = lv.progress(LOCAL)
    with d.lock:
        tables = dump(d.conn)
    # every file the runs left, with its size; a local file's asset folder (named by a hash of its path) by the file's name
    assets = {str(thumbnail_cache._local_playback_asset_dir(Path(real) / name)): f"<assets:{name}>" for name, _mid in FILES}
    files = []
    for top in ("cache", "thumbs"):
        for p in sorted((root / top).rglob("*")) if (root / top).exists() else []:
            if p.is_file():
                shown = str(p)
                for k, v in assets.items():
                    shown = shown.replace(k, v)
                files.append([shown.replace(str(root), "<base>"), p.stat().st_size])
    files.sort()   # in the order of the names shown, which do not hang on the hash
    d._close_read_connections()
    d.conn.close()

    def local(v):
        if isinstance(v, str):
            for k, a in assets.items():
                v = v.replace(k, a)
            return v.replace(real, "<folder>").replace(os.path.realpath(root / "outside"), "<outside>").replace(str(root), "<base>")
        if isinstance(v, list):
            return [local(x) for x in v]
        if isinstance(v, dict):
            return {k: local(x) for k, x in v.items()}
        return v

    return local({**case, "start": start, "answers": answers, "progress": progress, "calls": calls, "events": events, "tables": tables,
                  "files": files})


def pure() -> dict:
    keep = media_tools.time
    media_tools.time = SimpleNamespace(time=lambda: WALL)
    summaries = []
    try:
        for raw in RAWS:
            try:
                summaries.append({"raw": raw, "out": media_tools.summarize_probe(raw)})
            except Exception as exc:  # noqa: BLE001 - every failure is recorded
                summaries.append({"raw": raw, "error": type(exc).__name__, "text": str(exc)})
    finally:
        media_tools.time = keep
    return {
        "summaries": summaries,
        "frame_times": [{"duration": d, "times": pp.frame_times(d)} for d in DURATIONS],
        "workers": [{"setting": s, "workers": lv.workers_for(SimpleNamespace(setting=lambda _k, v=s: v))} for s in SETTINGS],
        "relpaths": [{"path": p, "start": s, "rel": os.path.relpath(p, s)} for p, s in RELPATHS],
    }


def build() -> str:
    base = Path(tempfile.mkdtemp(prefix="ax-local-prepare-"))
    try:
        tpl, schema = template(base, TABLES)
        out = {"pure": pure(), "schema": schema, "now": NOW, "wall": WALL, "local": LOCAL,
               "cases": [run_case(base, tpl, n, c) for n, c in enumerate(CASES)]}
    finally:
        shutil.rmtree(base, ignore_errors=True)
    return json.dumps(out, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_local_prepare_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
