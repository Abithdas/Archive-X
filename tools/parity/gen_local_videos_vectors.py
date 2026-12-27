"""Record local folders as sources (`engines/local_scanner.py`: `channel_id`, `is_local_channel`, `source_id_of`, `walk_files`;
`engines/local_videos.py`: `_title_of`, `_resolution_category`, `_iso`, `index_videos`, `drop_snapshots`) for `ax_telegram::local_videos`.

The walks run over folder trees written here (hidden, system and excluded folders, hidden files, extensions in any case, links); a walk's
order is the file system's, so the files found are kept sorted. The index cases each start from a copy of a database made by Python's own
`Database()` and run their steps in order: files written, moved, changed and deleted with chosen sizes and modified times, the folder
indexed, and after each index the answer, the rows of `media`, `local_video_files`, `thumbnail_cache` and `timeline_preview_cache`, and
which snapshot folders are left.

`crates/ax-telegram/tests/local_videos.rs` replays them.

    python tools/parity/gen_local_videos_vectors.py            # rewrite the cases
    python tools/parity/gen_local_videos_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import json
import os
import shutil
import sqlite3
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(Path(__file__).resolve().parent))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "local_videos_cases.json"

from gen_send_caption_vectors import template  # noqa: E402

from telegram_archive import config  # noqa: E402
from telegram_archive.engines import local_scanner as ls  # noqa: E402
from telegram_archive.engines import local_videos as lv  # noqa: E402
from telegram_archive.engines import preview_prefetch as pp  # noqa: E402

TABLES = ["media", "local_video_files", "thumbnail_cache", "timeline_preview_cache"]
NOW = "2026-12-25T10:00:00+00:00"

NAMES = ["a.mp4", "Movie_Name.2024.mkv", "..hidden", ".mp4", "a.", "noext", "x.tar.gz", "__.mp4", "  spaced   name .avi", "dir/sub.x/file",
         "...", "a..b", "_._.mp4", "tab\there\u3000wide.webm", "émile.MOV"]
HEIGHTS = [0, -5, 1, 480, 719, 720, 1079, 1080, 1439, 1440, 2159, 2160, 4320]
CHANNELS = ["-9000000000001", "-9000000000000", "-9000000000002", "-1001234", "abc", "", " -9000000000005 ", "-9_000_000_000_010",
            "+5", "-99999999999999999999"]
MTIMES = [0, 1.5, 1700000000.9, -1.5, -0.25, 253402300799, 951782400]

# a tree: (kind, path[, target])
TREE = [("file", "top.MP4"), ("file", "pic.Jpg"), ("file", "notes.txt"), ("file", ".hidden.mp4"), ("file", "noext"), ("file", "a."),
        ("file", "clip.M2TS"), ("file", "x.tiff"), ("dir", ".git"), ("file", ".git/inside.mp4"), ("dir", "$RECYCLE.BIN"),
        ("file", "$RECYCLE.BIN/r.mp4"), ("dir", "Node_Modules"), ("file", "Node_Modules/n.mp4"), ("dir", "System Volume Information"),
        ("file", "System Volume Information/s.png"), ("dir", "sub"), ("file", "sub/one.mkv"), ("dir", "sub/deeper"),
        ("file", "sub/deeper/two.webp"), ("dir", "skip"), ("file", "skip/no.mp4"), ("dir", "skip2"), ("file", "skip2/kept.mp4"),
        ("dir", "sub/skipme"), ("file", "sub/skipme/no.gif")]
LINKS = [("link", "linked.mp4", "top.MP4"), ("link", "linkdir", "sub")]

WALKS = [
    {"name": "recursive", "recursive": True, "excluded": []},
    {"name": "not recursive", "recursive": False, "excluded": []},
    {"name": "excluded folders", "recursive": True, "excluded": ["skip", "sub/skipme", "  ", "", "missing/folder", "./sub/../skip2/.."]},
    {"name": "blank exclusions exclude nothing", "recursive": True, "excluded": ["", "  ", "\t"]},
    {"name": "an excluded name that only starts the same", "recursive": True, "excluded": ["sk"]},
    {"name": "links are not followed", "recursive": True, "excluded": [], "links": True},
    {"name": "stops at the limit", "recursive": True, "excluded": [], "limit": 3},
]

CH = ls.channel_id(1)
T1, T2, T3, T4 = 1700000000.0, 1700000100.5, 1700000200.0, 1700000300.0


def thumb_rows(ch: str, mids) -> str:
    vals = ",".join(f"('{ch}',{m},'image/jpeg',x'00','t')" for m in mids)
    tl = ",".join(f"('{ch}',{m},'p','t')" for m in mids)
    return (f"INSERT INTO thumbnail_cache(source_channel,video_message_id,mime,data,updated_at) VALUES{vals};"
            f"INSERT INTO timeline_preview_cache(source_channel,video_message_id,path,updated_at) VALUES{tl}")


INDEX_CASES = [
    {"name": "a folder indexed, changed, moved and emptied", "channel": CH, "steps": [
        {"op": "write", "files": [["a.mp4", 100, T1], ["b.mkv", 200, T2], ["c.avi", 300, T3], ["d1.mp4", 50, T4], ["d2.mp4", 50, T4]]},
        {"op": "index", "paths": ["a.mp4", "b.mkv", "c.avi", "d1.mp4", "d2.mp4", "missing.mp4", "a.mp4"]},
        {"op": "index", "paths": ["a.mp4", "b.mkv", "c.avi", "d1.mp4", "d2.mp4"]},
        {"op": "sql", "sql": "UPDATE media SET duration=12.5;UPDATE local_video_files SET probed=1,snapshots=1;" + thumb_rows(CH, range(1, 6)) + ";" + thumb_rows("-9000000000002", [1])},
        {"op": "frames", "mids": [1, 2, 3, 4, 5]},
        {"op": "move", "from": "a.mp4", "to": "sub/a2.mp4"}, {"op": "write", "files": [["b.mkv", 201, T2], ["c.avi", 300, T3 + 10],
                                                                                       ["e.mp4", 50, T4]]},
        {"op": "delete", "paths": ["d1.mp4"]},
        {"op": "index", "paths": ["sub/a2.mp4", "b.mkv", "c.avi", "d2.mp4", "e.mp4"]},
        {"op": "delete", "paths": ["sub/a2.mp4", "c.avi", "d2.mp4", "e.mp4"]},
        {"op": "write", "files": [["h.mp4", 300, T3 + 10], ["i.mp4", 100, T1], ["j.mp4", 50, T4]]},
        {"op": "index", "paths": ["b.mkv", "h.mp4", "i.mp4", "j.mp4"]},
        {"op": "index", "paths": []},
    ]},
    {"name": "two new copies of one missing file", "channel": CH, "steps": [
        {"op": "write", "files": [["one.mp4", 10, T1]]}, {"op": "index", "paths": ["one.mp4"]},
        {"op": "delete", "paths": ["one.mp4"]}, {"op": "write", "files": [["copy1.mp4", 10, T1], ["copy2.mp4", 10, T1]]},
        {"op": "index", "paths": ["copy1.mp4", "copy2.mp4"]},
    ]},
    {"name": "a channel that is not a number keeps its snapshots", "channel": "local-x", "steps": [
        {"op": "write", "files": [["v.mp4", 5, T1]]}, {"op": "index", "paths": ["v.mp4"]},
        {"op": "sql", "sql": thumb_rows("local-x", [1])}, {"op": "index", "paths": []},
    ]},
]


def pure() -> dict:
    return {
        "splitext": [[n, list(os.path.splitext(n))] for n in NAMES],
        "titles": [[n, lv._title_of(n)] for n in NAMES],
        "resolutions": [[h, lv._resolution_category(h)] for h in HEIGHTS],
        "channels": [{"channel": c, "local": ls.is_local_channel(c), "source": ls.source_id_of(c) if ls.is_local_channel(c) else None}
                     for c in CHANNELS],
        "channel_ids": [[s, ls.channel_id(s)] for s in (0, 1, 2, 12345)],
        "mtimes": [[t, lv._iso(t)] for t in MTIMES],
    }


def build_tree(root: Path, entries) -> None:
    for entry in entries:
        kind, rel = entry[0], entry[1]
        p = root / rel
        if kind == "dir":
            p.mkdir(parents=True, exist_ok=True)
        elif kind == "file":
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_bytes(b"x")
        else:
            os.symlink(root / entry[2], p)


def walks(base: Path) -> list:
    out = []
    for n, w in enumerate(WALKS):
        root = base / f"walk{n}"
        root.mkdir()
        build_tree(root, TREE + (LINKS if w.get("links") else []))
        limit = w.get("limit")
        if limit:
            ls.MAX_FILES, saved = limit, ls.MAX_FILES
        try:
            found = [[os.path.relpath(p, os.path.realpath(root)).replace(os.sep, "/"), k] for p, k in
                     ls.walk_files(root, recursive=w["recursive"], excluded=w["excluded"])]
        finally:
            if limit:
                ls.MAX_FILES = saved
        out.append({**w, "found": sorted(found) if not limit else len(found)})
    return out


def rel(base: Path, value):
    if isinstance(value, str) and value.startswith(str(base)):
        return "<folder>" + value[len(str(base)):].replace(os.sep, "/")
    return value


def snapshot(conn, base: Path, channel: str) -> dict:
    def rows(sql):
        return [[rel(base, v) for v in r] for r in conn.execute(sql)]
    frames = []
    for m in range(1, 12):
        try:
            if pp.preview_frames_path(int(channel), m).exists():
                frames.append(m)
        except ValueError:
            break
    return {
        "media": rows("SELECT source_channel,source_message_id,filename,title,size,duration,streamable,status,upload_date,created_at,updated_at "
                      "FROM media ORDER BY source_channel,source_message_id"),
        "files": rows("SELECT channel_id,message_id,path,size,mtime,probed,snapshots FROM local_video_files ORDER BY channel_id,message_id"),
        "thumbnails": rows("SELECT source_channel,video_message_id FROM thumbnail_cache ORDER BY 1,2"),
        "timelines": rows("SELECT source_channel,video_message_id FROM timeline_preview_cache ORDER BY 1,2"),
        "frames": frames,
    }


def run_index(base: Path, tpl: Path, n: int, case: dict) -> dict:
    from telegram_archive.core.database import Database
    folder = base / f"folder{n}"
    folder.mkdir()
    real = Path(os.path.realpath(folder))
    db_path = base / f"case{n}.db"
    shutil.copy(tpl, db_path)
    d = Database(db_path)
    ch = case["channel"]
    results = []
    for step in case["steps"]:
        op = step["op"]
        if op == "write":
            for name, size, t in step["files"]:
                p = folder / name
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_bytes(b"v" * size)
                os.utime(p, (t, t))
        elif op == "move":
            (folder / step["to"]).parent.mkdir(parents=True, exist_ok=True)
            os.replace(folder / step["from"], folder / step["to"])
        elif op == "delete":
            for name in step["paths"]:
                (folder / name).unlink()
        elif op == "frames":
            for m in step["mids"]:
                p = pp.preview_frames_path(int(ch), m)
                p.mkdir(parents=True, exist_ok=True)
                (p / "frame_01.jpg").write_bytes(b"f")
        elif op == "sql":
            with d.lock:
                d.conn.executescript(step["sql"])
                d.conn.commit()
        else:
            answer = lv.index_videos(d, ch, [str(real / p) for p in step["paths"]])
            with d.lock:
                results.append({"answer": answer, **snapshot(d.conn, real, ch)})
    d._close_read_connections()
    d.conn.close()
    return {**case, "results": results}


def build() -> str:
    base = Path(tempfile.mkdtemp(prefix="ax-local-videos-"))
    try:
        tpl, schema = template(base, TABLES)
        config.PLAYER_CACHE_DIR = base / "player-cache"
        config.now_iso = lambda: NOW
        cases = {"pure": pure(), "tree": TREE, "links": LINKS, "walks": walks(base), "schema": schema, "now": NOW,
                 "index": [run_index(base, tpl, n, c) for n, c in enumerate(INDEX_CASES)]}
    finally:
        shutil.rmtree(base, ignore_errors=True)
    return json.dumps(cases, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_local_videos_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
