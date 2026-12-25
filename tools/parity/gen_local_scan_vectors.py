"""Record the scan of a local folder (`engines/local_scanner.py`: `scan_source`, `_image_info`, `progress`) for
`ax_telegram::local_scan`.

Each case starts from a copy of a database made by Python's own `Database()` and runs its steps in order: files written (small pictures of
each format, kept below as bytes so the recording does not depend on the installed Pillow, a picture under the wrong extension, a file
that is not a picture, videos), moved, changed and deleted with chosen modified times, and the folder scanned. After each scan it keeps the
answer (or the error), the folder's photo rows, its `local_sources` and `photo_library_scan_state` rows, its video rows and its progress.

`crates/ax-telegram/tests/local_scan.rs` replays them.

    python tools/parity/gen_local_scan_vectors.py            # rewrite the cases
    python tools/parity/gen_local_scan_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import base64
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

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "local_scan_cases.json"

from gen_send_caption_vectors import template  # noqa: E402

from telegram_archive import config  # noqa: E402
from telegram_archive.engines import local_scanner as ls  # noqa: E402

TABLES = ["local_sources", "photo_library_items", "photo_library_scan_state", "media", "local_video_files", "thumbnail_cache",
          "timeline_preview_cache"]
NOW = "2026-12-25T12:00:00+00:00"
FOLDER_LENGTH = 120

# tiny pictures, one of each format (made once with Pillow; kept as bytes)
PICTURES = {
    "jpeg": "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAgGBgcGBQgHBwcJCQgKDBQNDAsLDBkSEw8UHRofHh0aHBwgJC4nICIsIxwcKDcpLDAxNDQ0Hyc5PTgyPC4zNDL/2wBDAQkJCQwLDBgNDRgyIRwhMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjL/wAARCAACAAMDASIAAhEBAxEB/8QAHwAAAQUBAQEBAQEAAAAAAAAAAAECAwQFBgcICQoL/8QAtRAAAgEDAwIEAwUFBAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKBkaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0NTY3ODk6Q0RFRkdISUpTVFVWV1hZWmNkZWZnaGlqc3R1dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uHi4+Tl5ufo6erx8vP09fb3+Pn6/8QAHwEAAwEBAQEBAQEBAQAAAAAAAAECAwQFBgcICQoL/8QAtREAAgECBAQDBAcFBAQAAQJ3AAECAxEEBSExBhJBUQdhcRMiMoEIFEKRobHBCSMzUvAVYnLRChYkNOEl8RcYGRomJygpKjU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6goOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0tba3uLm6wsPExcbHyMnK0tPU1dbX2Nna4uPk5ebn6Onq8vP09fb3+Pn6/9oADAMBAAIRAxEAPwD5/ooooA//2Q==",
    "png": "iVBORw0KGgoAAAANSUhEUgAAAAQAAAAFCAYAAABirU3bAAAADElEQVR4nGNgoAEAAABVAAHMDny0AAAAAElFTkSuQmCC",
    "webp": "UklGRiQAAABXRUJQVlA4IBgAAAAwAQCdASoGAAMAAUAmJaQAA3AA/v02aAA=",
    "gif": "R0lGODdhAgAHAIAAAAAAAAAAACwAAAAAAgAHAAAICAABCBxIkGBAADs=",
    "bmp": "Qk12AAAAAAAAADYAAAAoAAAABQAAAAQAAAABABgAAAAAAEAAAADEDgAAxA4AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==",
    "tiff": "SUkqAAgAAAAKAAABBAABAAAAAwAAAAEBBAABAAAAAwAAAAIBAwADAAAAhgAAAAMBAwABAAAAAQAAAAYBAwABAAAAAgAAABEBBAABAAAAjAAAABUBAwABAAAAAwAAABYBBAABAAAAAwAAABcBBAABAAAAGwAAABwBAwABAAAAAQAAAAAAAAAIAAgACAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
    "text": base64.b64encode(b"not a picture at all").decode(),
    "video": base64.b64encode(b"v" * 64).decode(),
    "video2": base64.b64encode(b"w" * 65).decode(),
}

T1, T2, T3, T4 = 1700000000.0, 1700000100.0, 1700000200.0, 1700000300.0

FIRST = [["a.jpg", "jpeg", T1], ["b.png", "png", T1], ["c.webp", "webp", T2], ["d.gif", "gif", T2], ["e.bmp", "bmp", T3],
         ["f.tiff", "tiff", T3], ["wrong.jpg", "png", T4], ["bad.png", "text", T4], ["sub/g.JPG", "jpeg", T4 + 1],
         ["skip/h.jpg", "jpeg", T4], [".hidden.jpg", "jpeg", T4], ["v1.mp4", "video", T1], ["sub/v2.mkv", "video2", T2],
         ["noext", "jpeg", T1]]


def source(sid: int, path: str, recursive: int = 1, excluded: str = '["skip"]') -> str:
    path = path.replace("'", "''")
    excluded = excluded.replace("'", "''")
    return f"INSERT INTO local_sources(id,path,recursive,excluded,created_at) VALUES({sid},'{path}',{recursive},'{excluded}','t')"


CASES = [
    {"name": "a folder scanned, changed, scanned again and gone", "rows": [source(1, "<folder>")], "steps": [
        {"op": "write", "files": FIRST},
        {"op": "scan", "source": 1},
        {"op": "move", "from": "a.jpg", "to": "sub/a_moved.jpg"},
        {"op": "move", "from": "e.bmp", "to": "e2.bmp"},
        {"op": "write", "files": [["b.png", "png", T1 + 5], ["d2.gif", "gif", T2], ["d3.gif", "gif", T2]]},
        {"op": "delete", "paths": ["c.webp", "d.gif", "v1.mp4"]},
        {"op": "scan", "source": 1},
        {"op": "scan", "source": 1},
        {"op": "remove_folder"},
        {"op": "scan", "source": 1},
    ]},
    {"name": "not recursive, exclusions that are not JSON", "rows": [source(2, "<folder>", 0, "not json")], "steps": [
        {"op": "write", "files": FIRST}, {"op": "scan", "source": 2}]},
    {"name": "exclusions that are a string, an object, a number", "rows": [
        source(3, "<folder>", 1, '"sub"'), source(4, "<folder>/", 1, '{"skip": 1, "sub": 2}'), source(5, "<folder>/.", 1, "5"),
        source(6, "<folder>//", 1, "null"), source(7, "<folder>/sub/..", 1, "")], "steps": [
        {"op": "write", "files": FIRST}, {"op": "scan", "source": 3}, {"op": "scan", "source": 4}, {"op": "scan", "source": 5},
        {"op": "scan", "source": 6}, {"op": "scan", "source": 7}]},
    {"name": "a folder that is not there, or not a folder", "rows": [
        source(8, "<folder>/missing//x/"), source(9, "<folder>/./a.jpg"), source(10, "<folder>/" + "long/" * 70)], "steps": [
        {"op": "write", "files": [["a.jpg", "jpeg", T1]]}, {"op": "scan", "source": 8}, {"op": "scan", "source": 9},
        {"op": "scan", "source": 10}, {"op": "scan", "source": 99},
        {"op": "write", "files": [["missing/x/back.png", "png", T2]]}, {"op": "scan", "source": 8}]},
]


def labelled(rows, labels: dict, at: int) -> list:
    """Message ids follow the order the file system lists a folder in, which is not the same everywhere: each id is shown as the path it
    first had (so a moved photo still shows the row it kept), and the rows are sorted by it."""
    out = []
    for r in rows:
        labels.setdefault(r[0], r[at])
        out.append([labels[r[0]], *r[1:]])
    return sorted(out, key=lambda r: r[0])


def snapshot(conn, real: str, sid: int, labels: dict) -> dict:
    ch = ls.channel_id(sid)

    def rows(sql, *args):
        return [[v.replace(real, "<folder>") if isinstance(v, str) else v for v in r] for r in conn.execute(sql, args)]
    return {
        "photos": labelled(rows("SELECT message_id,filename,mime_type,size,width,height,message_date,source_kind,local_path,cached_at,created_at,"
                                "updated_at FROM photo_library_items WHERE channel_id=?", ch), labels.setdefault("photos", {}), 8),
        "source": rows("SELECT id,path,last_status,last_error,last_scan_at,photos,videos FROM local_sources WHERE id=?", sid),
        "state": rows("SELECT channel_id,status,last_scan_at,photos_found,messages_scanned,last_error,updated_at FROM photo_library_scan_state "
                      "WHERE channel_id=?", ch),
        "videos": labelled(rows("SELECT source_message_id,filename,size FROM media WHERE source_channel=?", ch), labels.setdefault("videos", {}), 1),
        "progress": {k: v for k, v in ls.progress(sid).items() if k != "started"},
    }


def run_case(base: Path, tpl: Path, n: int, case: dict) -> dict:
    from telegram_archive.core.database import Database
    # the folder's path is FOLDER_LENGTH characters long, here and in the replay, so an error cut at 300 characters is cut at the same place
    name = f"folder{n}"
    folder = base / (name + "x" * (FOLDER_LENGTH - len(os.path.realpath(base)) - 1 - len(name)))
    folder.mkdir()
    real = os.path.realpath(folder)
    assert len(real) == FOLDER_LENGTH
    db_path = base / f"case{n}.db"
    shutil.copy(tpl, db_path)
    conn = sqlite3.connect(db_path)
    for sql in case.get("rows", []):
        conn.execute(sql.replace("<folder>", real))
    conn.commit()
    conn.close()
    d = Database(db_path)
    results = []
    labels: dict = {}
    for step in case["steps"]:
        op = step["op"]
        if op == "write":
            for name, kind, t in step["files"]:
                p = folder / name
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_bytes(base64.b64decode(PICTURES[kind]))
                os.utime(p, (t, t))
        elif op == "move":
            (folder / step["to"]).parent.mkdir(parents=True, exist_ok=True)
            os.replace(folder / step["from"], folder / step["to"])
        elif op == "delete":
            for name in step["paths"]:
                (folder / name).unlink()
        elif op == "remove_folder":
            shutil.rmtree(folder)
        else:
            sid = step["source"]
            try:
                answer = ls.scan_source(d, sid)
            except Exception as exc:
                answer = f"{type(exc).__name__}: {exc}".replace(real, "<folder>")
            with d.lock:
                results.append({"answer": answer, **snapshot(d.conn, real, sid, labels)})
    d._close_read_connections()
    d.conn.close()
    return {**case, "results": results}


def build() -> str:
    base = Path(tempfile.mkdtemp(prefix="ax-local-scan-"))
    try:
        tpl, schema = template(base, TABLES)
        config.PLAYER_CACHE_DIR = base / "player-cache"
        config.now_iso = lambda: NOW
        cases = {"folder_length": FOLDER_LENGTH, "pictures": PICTURES, "schema": schema, "now": NOW, "cases": [run_case(base, tpl, n, c) for n, c in enumerate(CASES)]}
    finally:
        shutil.rmtree(base, ignore_errors=True)
    return json.dumps(cases, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_local_scan_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
