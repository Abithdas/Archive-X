"""Record the local uploader's file helpers (`engines/uploader.py`: discovery, names, the probe and rotation read from `ffprobe`,
orientation, the re-encode, the MP4 index check, the queue order, the inventory id, the Library name repair, Content Automation's
files and the source removal) for `ax_telegram::uploader`.

Each section is a list of inputs and what Python answered. Files are made in a fresh folder per case, written `<folder>` in the
cases; `ffprobe`'s output is given as text (the media probe and FFmpeg are stood in for, so only the reading of their answer is
recorded). The newest message id is read through the fake Telegram.

`crates/ax-telegram/tests/uploader.rs` replays them.

    python tools/parity/gen_uploader_vectors.py            # rewrite the cases
    python tools/parity/gen_uploader_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import json
import os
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
sys.path.insert(0, str(ROOT / "tools" / "tests"))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "uploader_cases.json"

from fake_telegram import FakeTelegram  # noqa: E402

from telegram_archive.core import internal_media, pyav_support  # noqa: E402
from telegram_archive.engines import uploader as u  # noqa: E402

DST = -1001000000010
EMPTY = -1001000000011

ARTIFACTS = [
    ("/f/a.mp4", "/f"), ("/f/.work/a.mp4", "/f"), ("/f/.a.mp4", "/f"), ("/f/sub/a.mp4", "/f"), ("/f/a_upload.mp4", "/f"),
    ("/f/A_UPLOAD.MKV", "/f"), ("/f/a_upload.mp4.part", "/f"), ("/f/a._telegram_archive_x.mp4", "/f"), ("/f/A._TELEGRAM_ARCHIVE_.mp4", "/f"),
    ("/g/.h/a.mp4", "/f"), ("/g/a.mp4", "/f"), ("/f/sub/.h/a.mp4", "/f"), ("/f/x_upload", "/f"), ("/f/.mp4", "/f"),
]

NAMES = ["a.mp4", "a.MP4", "a.m4v", "a.mkv", "a.ts", "a.tar.gz", "noext", ".hidden", "a.", "dir/x.webm", "x.MOV"]

ORIENTATIONS = [
    (1920, 1080, 0), (1080, 1920, 0), (1920, 1080, 90), (1920, 1080, 270), (1920, 1080, 180), (1080, 1080, 0), (0, 1080, 0),
    (None, 1080, 0), ("1080", "1920", 0), ("x", 10, 0), (1920.7, 1080, 0), (-5, 10, 0), ([1], 10, 0), (1920, 1080, -90), (True, 2, 0),
]

SCALES = [(1920, 1080, 1080), (1280, 720, 720), (1921, 1081, 1080), (853, 480, 480), (720, 1280, 1080), (0, 1080, 1080), (1920, 0, 1080),
          (1001, 999, 999), (3, 7, 7), (-1920, 1080, 1080), (-1921, 1080, 1080), (5, 2, 1)]

PREPARES = [("/v/x.mp4", "h264"), ("/v/x.M4V", "AVC"), ("/v/x.mkv", "h264"), ("/v/x.mp4", "hevc"), ("/v/x.ts", "mpeg2video"),
            ("/v/x.mp4", "H264")]
PREPARE_META = [(1920, 1080), (3840, 2160), (1281, 721), (0, 0)]

STREAM = {"codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080}
AUDIO = {"codec_type": "audio", "codec_name": "aac"}
FORMAT = {"duration": "61.5", "format_name": "mov,mp4,m4a,3gp,3g2,mj2", "bit_rate": "4000000"}
PROBES = [
    {"streams": [STREAM, AUDIO], "format": FORMAT},
    {"streams": [AUDIO, STREAM]},
    {"streams": [AUDIO]},
    {"streams": []},
    {},
    {"streams": [{"codec_type": "video"}], "format": {}},
    {"streams": [{**STREAM, "width": "1280", "height": None}], "format": {"duration": None, "bit_rate": ""}},
    {"streams": [{**STREAM, "width": "wide"}]},
    {"streams": [{**STREAM, "width": 1920.9}], "format": {"duration": 12, "bit_rate": 3.5}},
    {"streams": [STREAM], "format": {"duration": "long"}},
    {"streams": [STREAM], "format": {"bit_rate": "12.5"}},
    {"streams": [STREAM], "format": {"bit_rate": [1]}},
    {"streams": [STREAM], "format": []},
    {"streams": [STREAM], "format": {"format_name": None}},
    {"streams": [{**STREAM, "codec_name": None}, {**AUDIO, "codec_name": 5}]},
    {"streams": [5]},
    {"streams": "ab"},
    {"streams": None},
    {"streams": {"codec_type": "video"}},
    [1, 2],
    {"streams": [{**STREAM, "width": {"a": 1}}]},
]
RAW_PROBES = ["", "   \n  "]

ROTATIONS = [
    {"streams": [{"side_data_list": [{"rotation": -90}]}]},
    {"streams": [{"side_data_list": [{"rotation": "90.0"}]}]},
    {"streams": [{"side_data_list": [{"other": 1}, {"rotation": 180}]}]},
    {"streams": [{"side_data_list": [{"other": 1}], "tags": {"rotate": "270"}}]},
    {"streams": [{"tags": {"rotate": "0"}}]},
    {"streams": [{"tags": {"rotate": ""}}]},
    {"streams": [{"tags": {"rotate": "x"}}]},
    {"streams": [{"side_data_list": [{"rotation": "x"}], "tags": {"rotate": "90"}}]},
    {"streams": [{"side_data_list": ["rotation"], "tags": {"rotate": "90"}}]},
    {"streams": [{"side_data_list": ["other"], "tags": {"rotate": "90"}}]},
    {"streams": [{"side_data_list": [5], "tags": {"rotate": "90"}}]},
    {"streams": [{"side_data_list": {"rotation": 1}}]},
    {"streams": [{"side_data_list": {"rotation": 1}, "tags": {"rotate": "90"}}]},
    {"streams": [{"side_data_list": [["rotation"]], "tags": {"rotate": "90"}}]},
    {"streams": [{"side_data_list": [["other"]], "tags": {"rotate": "90"}}]},
    {"streams": [{"side_data_list": "a rotation", "tags": {"rotate": "90"}}]},
    {"streams": [{"side_data_list": None, "tags": None}]},
    {"streams": [{"tags": [1]}]},
    {"streams": [{"tags": {"rotate": 450.5}}]},
    {"streams": []},
    {"streams": [5]},
    {},
    [1],
    {"streams": [{"side_data_list": [{"rotation": 1e300}]}]},
]
RAW_ROTATIONS = ["", "not json"]


def box(kind: str, size: int, body: int | None = None) -> str:
    """A top-level MP4 box header of `size`, followed by `body` bytes (size - 8 by default)."""
    pad = size - 8 if body is None else body
    return (size.to_bytes(4, "big") + kind.encode() + b"\0" * max(pad, 0)).hex()


INDEXES = [
    ("a.mp4", box("ftyp", 16) + box("moov", 24) + box("mdat", 40)),
    ("a.mp4", box("ftyp", 16) + box("mdat", 40) + box("moov", 24)),
    ("a.MOV", box("ftyp", 16) + box("free", 8) + box("moov", 8)),
    ("a.m4v", box("moov", 8)),
    ("a.mkv", box("ftyp", 16) + box("moov", 24)),
    ("a.mp4", ""),
    ("a.mp4", "00000010667479"),
    ("a.mp4", box("ftyp", 16) + box("free", 4, 0) + box("moov", 8)),
    ("a.mp4", box("ftyp", 64, 8)),
    ("a.mp4", (1).to_bytes(4, "big").hex() + b"ftyp".hex() + (24).to_bytes(8, "big").hex() + "00" * 8 + box("moov", 8)),
    ("a.mp4", (1).to_bytes(4, "big").hex() + b"ftyp".hex() + "0000"),
    ("a.mp4", box("ftyp", 16) * 70 + box("moov", 8)),
    ("a.mp4", box("ftyp", 0) + box("moov", 8)),
]

SORTS = [
    (["/v/b.mp4", "/v/a.mp4", "/v/c.mp4"], {"/v/a.mp4": {"size": 30}, "/v/b.mp4": {"size": 10}, "/v/c.mp4": {"size": 20}}),
    (["/v/B.mp4", "/v/a.mp4", "/w/a.mp4"], {}),
    (["/v/x.mp4", "/v/y.mp4"], {"/v/x.mp4": {"size": "5"}, "/v/y.mp4": {"size": None}}),
    (["/v/x.mp4", "/v/y.mp4"], {"/v/x.mp4": None, "/v/y.mp4": {"size": 0}}),
    (["/v/x.mp4"], {"/v/x.mp4": {"size": "big"}}),
    (["/v/ä.mp4", "/v/z.mp4", "/v/Straße.mp4", "/v/strasse.mp4"], {}),
]

HASHES = ["0123456789abcdef", "", "ffffffffffffffff", "a"]

TREES = [
    {"files": ["b.mp4", "a.MKV", "notes.txt", "c.mp4.part", ".hidden.mp4", "x_upload.mp4", "sub/d.mp4", "sub/.w/e.mp4", ".archivex_upload_work/f.mp4"],
     "dirs": ["empty.mp4"]},
    {"files": ["Z.ts", "a.webm", "B.avi", "sub/deeper/g.mov", "sub/h.yuv", "sub/i._telegram_archive_1.mp4"], "dirs": []},
]

CHANGING = [{"age": 10}, {"age": 120}, {"age": 59.5}, {"age": 60.5}, {"missing": True}, {"age": -30}]

LIBRARY = [
    (1, "Movie.ts", "-1001", 5),
    (2, "Edited Name.ts", "-1001", 6),
    (3, "Movie.mp4", "-1001", 7),
    (4, None, "-1001", 8),
    (5, "dir/Clip.mkv", "-1001", 9),
]
FIXES = [("-1001", 5, "Movie.mp4"), ("-1001", 6, "Movie.mp4"), ("-1001", 7, "Movie.mp4"), ("-1001", 8, "Movie.mp4"), ("-1001", 9, "Clip.mp4"),
         ("-1001", 99, "Movie.mp4"), ("-1002", 5, "Movie.mp4"), ("-1001", 5, "Movie.ts"), ("-1001", 5, "movie.mp4")]

OWNED = [
    {"rows": ["{f}/A.mp4", "{f}/sub/../b.MKV", "  ", "", None, "{f}/A.mp4", "{f}\\c.mp4"]},
    {"rows": [0, 0.0]},
    {"table": False},
]

DELETES = [
    {"label": "a file", "make": "file"},
    {"label": "a missing file", "make": None},
    {"label": "a folder", "make": "dir"},
    {"label": "no attempts", "make": "file", "attempts": 0},
    {"label": "a file and its neighbour", "make": "file", "neighbour": True},
]


def norm(text, folder: Path, slashes: bool = True):
    if isinstance(text, str):
        for f in (str(folder.resolve()).replace("\\", "/").casefold(), str(folder)):
            text = text.replace(f, "<folder>")
        return text.replace("\\", "/") if slashes else text
    if isinstance(text, list):
        return [norm(t, folder) for t in text]
    return text


def outcome(fn):
    try:
        return {"ok": fn()}
    except Exception as exc:  # noqa: BLE001
        return {"error": type(exc).__name__, "text": str(exc)}


def probe_case(stdout: str) -> dict:
    def fail(*_a, **_k):
        raise RuntimeError("internal probe unavailable")

    def run(*_a, **_k):
        return SimpleNamespace(stdout=stdout, stderr="", returncode=0)

    keep = internal_media.probe, subprocess.run, time.sleep
    internal_media.probe, subprocess.run, time.sleep = fail, run, (lambda *_: None)
    try:
        return outcome(lambda: u.probe("ffprobe", Path("/v/Clip One.mkv")))
    finally:
        internal_media.probe, subprocess.run, time.sleep = keep


def rotation_case(stdout: str) -> int:
    def fail():
        raise RuntimeError("no PyAV")

    keep = pyav_support.import_pyav, u.ffmpeg_tools, subprocess.run
    pyav_support.import_pyav, u.ffmpeg_tools = fail, (lambda: ("ffmpeg", "ffprobe"))
    subprocess.run = lambda *_a, **_k: SimpleNamespace(stdout=stdout, stderr="", returncode=0)
    try:
        return u.display_rotation(Path("/v/x.mp4"))
    finally:
        pyav_support.import_pyav, u.ffmpeg_tools, subprocess.run = keep


def prepare_case(src: str, codec: str, w: int, h: int) -> dict:
    calls = []
    keep = u.probe, subprocess.run
    u.probe = lambda _fp, _p: {"codec": codec, "width": w, "height": h}
    subprocess.run = lambda args, **_k: calls.append([str(a) for a in args])
    try:
        got = outcome(lambda: str(u.prepare_video(Path(src), "ffmpeg", "ffprobe")))
    finally:
        u.probe, subprocess.run = keep
    return {"src": src, "codec": codec, "width": w, "height": h, "result": got, "calls": calls}


def tree_case(tree: dict, folder: Path) -> dict:
    for rel in tree["files"]:
        p = folder / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(b"x")
    for rel in tree["dirs"]:
        (folder / rel).mkdir(parents=True, exist_ok=True)
    rel = lambda ps: [p.relative_to(folder).as_posix() for p in ps]  # noqa: E731
    return {**tree, "flat": rel(u.find_videos(folder)), "deep": rel(u.find_videos(folder, include_subfolders=True))}


def changing_case(case: dict, folder: Path) -> dict:
    p = folder / "v.mp4"
    now = 1_800_000_000.0
    if not case.get("missing"):
        p.write_bytes(b"x")
        os.utime(p, (now - case["age"], now - case["age"]))
    return {**case, "now": now, "changing": u.is_still_changing(p, now=now)}


def library_cases() -> list:
    out = []
    for channel, mid, name in FIXES:
        conn = sqlite3.connect(":memory:")
        conn.row_factory = sqlite3.Row
        conn.execute("CREATE TABLE media(id INTEGER PRIMARY KEY, filename TEXT, source_channel TEXT, source_message_id INTEGER)")
        conn.executemany("INSERT INTO media VALUES(?,?,?,?)", LIBRARY)
        db = SimpleNamespace(conn=conn, lock=threading.RLock())
        u._fix_library_extension(db, channel, mid, name)
        out.append({"channel": channel, "message_id": mid, "name": name,
                    "rows": [list(r) for r in conn.execute("SELECT id,filename FROM media ORDER BY id")]})
    return out


def owned_case(case: dict, folder: Path) -> dict:
    conn = sqlite3.connect(":memory:")
    rows = [r.replace("{f}", str(folder)) if isinstance(r, str) else r for r in case.get("rows", [])]
    if case.get("table", True):
        conn.execute("CREATE TABLE automation_items(id INTEGER PRIMARY KEY, local_path)")
        conn.executemany("INSERT INTO automation_items(local_path) VALUES(?)", [(r,) for r in rows])
    db = SimpleNamespace(conn=conn, lock=threading.RLock())
    return {**case, "owned": sorted(norm(p, folder, slashes=False) for p in u._automation_owned_paths(db))}


async def delete_case(case: dict, folder: Path) -> dict:
    target = folder / "Clip One.mp4"
    if case["make"] == "file":
        target.write_bytes(b"video")
    elif case["make"] == "dir":
        target.mkdir()
    if case.get("neighbour"):
        (folder / "Other.mp4").write_bytes(b"keep")
    logs = []
    ok = await u._delete_verified_source_file(target, lambda m, level="INFO": logs.append([norm(m, folder), level]),
                                              attempts=case.get("attempts", 20), delay=0)
    left = sorted(p.name for p in folder.iterdir())
    return {**case, "ok": ok, "logs": logs, "left": left}


async def latest_cases() -> list:
    world = {"channels": [{"id": DST, "title": "Library", "messages": [{"id": 3, "text": "a"}, {"id": 9, "text": "b"}, {"id": 5, "text": "c"}]},
                          {"id": EMPTY, "title": "Empty", "messages": []}]}
    fake = FakeTelegram(world)
    return {"world": world, "latest": [[peer, await u._latest_destination_message_id(fake, peer)] for peer in (DST, EMPTY)]}


async def record() -> dict:
    out: dict = {}
    out["artifacts"] = [{"path": p, "folder": f, "artifact": u._is_app_artifact(Path(p), Path(f))} for p, f in ARTIFACTS]
    out["names"] = [{"name": n, "delivered": u.delivered_filename(Path(n))} for n in NAMES]
    out["orientations"] = [{"width": w, "height": h, "rotation": r, "orientation": u.display_orientation(w, h, r)} for w, h, r in ORIENTATIONS]
    out["scales"] = [{"width": w, "height": h, "target": t, "result": outcome(lambda w=w, h=h, t=t: list(u.scale_even(w, h, t)))} for w, h, t in SCALES]
    out["prepares"] = [prepare_case(src, codec, w, h) for src, codec in PREPARES for w, h in PREPARE_META]
    out["probes"] = [{"stdout": json.dumps(p), "result": probe_case(json.dumps(p))} for p in PROBES] + [
        {"stdout": raw, "result": probe_case(raw)} for raw in RAW_PROBES]
    out["rotations"] = [{"stdout": s, "rotation": rotation_case(s)} for s in [json.dumps(r) for r in ROTATIONS] + RAW_ROTATIONS]
    out["sorts"] = [{"videos": v, "manifest": m, "result": outcome(lambda v=v, m=m: [str(p) for p in u._sort_local_upload_candidates([Path(x) for x in v], m)])}
                    for v, m in SORTS]
    out["hashes"] = [{"oshash": h, "id": u._local_message_id(h)} for h in HASHES]
    out["library"] = library_cases()
    out["telegram"] = await latest_cases()
    for section, cases, fn in (("indexes", INDEXES, None), ("trees", TREES, tree_case), ("changing", CHANGING, changing_case),
                               ("owned", OWNED, owned_case), ("deletes", DELETES, None)):
        out[section] = []
        for case in cases:
            with tempfile.TemporaryDirectory() as tmp:
                folder = Path(tmp)
                if section == "indexes":
                    name, data = case
                    (folder / name).write_bytes(bytes.fromhex(data))
                    out[section].append({"name": name, "hex": data, "first": u.mp4_index_is_first(folder / name)})
                elif section == "deletes":
                    out[section].append(await delete_case(case, folder))
                else:
                    out[section].append(fn(case, folder))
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
