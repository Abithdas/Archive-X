"""Record `core/log_bundle.py` (the support zip of logs and diagnostics) for `ax_diag::log_bundle`.

A log folder is written into a temporary directory (files with fixed contents and modification times), and the real `build_bundle`
makes the zip; what is recorded is what a reader of the zip sees: every entry's name, compression, date and text, in order, and the
manifest returned. Also `redact`, `list_logs` (with a small limit), `read_tail`, `environment_text`, `bundle_name` and `unique_path`.

`os.walk` lists a folder in the file system's own order, which differs between machines; the folder is a chain with at most one
left-out file in each level, and no two files share a modification time, so the order recorded does not depend on the machine.

`crates/ax-diag/tests/log_bundle.rs` replays the cases.

    python tools/parity/gen_log_bundle_vectors.py            # rewrite the cases
    python tools/parity/gen_log_bundle_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import io
import json
import os
import sys
import tempfile
import zipfile
from datetime import datetime, timedelta, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-diag" / "tests" / "log_bundle_cases.json"

BIG = "".join(f"line {i} ok\r\n" for i in range(60)).encode()
# (path inside the log folder, contents, modification time); one folder inside the next, at most one left-out file in each
TREE = [
    ("app.log", b"started\nGET /video/5?c=-100&t=abc123def&x=1 200\npassword=hunter2\n", 1_800_000_900),
    ("playback.log", BIG, 1_800_000_800),
    ("session.txt", b"never read", 1_800_000_700),
    ("Upper.LOG", "café   line\nset-cookie: a=b; c=d\n".encode(), 1_800_000_600),
    ("sub/a.jsonl", b'{"api_hash": "deadbeef", "token" : "t1", "ok": "y"}\n', 1_800_000_500),
    ("sub/image.png", b"\x89PNG", 1_800_000_400),
    ("sub/secret-things/b.out", b"left out by its folder", 1_800_000_300),
    ("sub/secret-things/deeper/c.err", "x-archive-x-proxy-key: k1, rest\nARCHIVE_X_LAUNCH_SECRET=s3cr3t more\né".encode() + b"\xff\xfe", 1_800_000_200),
    ("sub/secret-things/deeper/deepest/d.log", b"too deep", 1_800_000_100),
]
# a second folder, for what is left out by its name (one left-out file in each level here too)
TREE2 = [
    ("private-notes.log", b"p", 1_800_000_900), ("ok.log", b"x" * 5000, 1_800_000_800),
    ("sub/a.\u212aey", b"k", 1_800_000_700), ("sub/b.txt", b"b", 1_800_000_600),
    ("sub/sub2/x.DB-WAL", b"w", 1_800_000_500), ("sub/sub2/notes.txt.bak", b"n", 1_800_000_400),
    ("sub/sub2/sub3/y.sqlite", b"y", 1_800_000_300), ("sub/sub2/sub3/z.log", b"z", 1_800_000_200),
    ("sub/sub2/sub3/sub4/deep.log", b"too deep", 1_800_000_100),
]
OFFSETS = [0, 19800, -12600, 3661, -1, -86399]
TAIL_FILES = [
    ("crlf", BIG, 100), ("no newline in the tail", b"x" * 300, 100), ("a character cut", ("é" * 120).encode(), 101),
    ("small", b"short\n", 100), ("exactly the limit", b"a" * 99 + b"\n", 100), ("one over", b"a" * 100 + b"\n", 100), ("empty", b"", 100),
    ("cut on a newline", b"0123456789\n" * 20, 110),
]
NOW = datetime(2027, 1, 15, 8, 12, 45, tzinfo=timezone(timedelta(hours=5, minutes=30)))
EXTRAS = {
    "system/system.txt": "app version : 1.2.3\npassword=abc\n",
    "diagnostics/ignored-errors.json": [{"where": "a.b", "count": 3, "message": "token=abc", "ratio": 0.5, "big": 2 ** 53 + 1}],
    "diagnostics/playback-and-events.json": {"browser": {}, "recent_events": [], "name": "café \U0001f600", "nested": {"password": "p", "list": [1, 2.0, None, True]}},
    "diagnostics/empty.json": {},
    "diagnostics/empty-list.json": [],
    "diagnostics/text-number.json": 12,
    "diagnostics/report.txt": "Bearer abcdefghijklmnopqrstuvwxyz rest\ncookie=abc; d=e\nAuthorization= xyz,ok\n",
}
REDACT = [
    "", "plain", "GET /video/5?c=-100&t=abc123&x=1", "?token=a&key=b&sig=c&signature=d&secret=e&hash=f&auth=g&other=h", "&T=ABC", "?t=",
    "?t=a\x1cb", "?t=a b", "Set-Cookie: a=b; c\nnext", "set-cookie:x", "X-Archive-X-Launch-Secret = s1 , r", "x-archive-x-proxy-key:k",
    "ARCHIVE_X_PROXY_KEY = k v", "archive_x_launch_secret=x\x1cy", '"api_hash": "x"', '"API_ID_HASH" : "x" , "string_session":""', '"auth_key":"a\\"b"',
    '"password": 5', "bearer abcdefghijklmnop", "bearer \u0131\u0131\u0131\u0131\u0131\u0131\u0131\u0131\u0131\u0131\u0131\u0131\u0131\u0131\u0131\u0131", "bearer \u0130\u0130\u0130\u0130\u0130\u0130\u0130\u0130abcdefgh", "bearer abcdefghijklmno", "Bearer   abcd.efgh~ijkl+mnop/=-", "Cookie: a=1; b=2", "cookie=x\ny",
    "authorization=abc,def", "authorization=a\x1cb", "x-archive-x-proxy-key: a\x1cb", "Authorization: Bearer x", "api_key=1 token=2", "phone=+1 555", "?Key=x", "?ſecret=x", "?İ=x", "?t=a&t=b",
]
ENVIRON = [
    {}, {"ARCHIVE_X_PORT": "8000", "archive_x_debug": "1", "ARCHIVE_X_PROXY_KEY": "k", "TELEGRAM_ARCHIVE_SESSION": "s", "PATH": "/bin", "OS": "Windows_NT",
         "OSX": "no", "COMPUTERNAME": "PC", "COMPUTERNAME2": "x", "PROCESSOR_ARCHITECTURE": "AMD64", "NUMBER_OF_PROCESSORS": "8", "NUMBER_OF_PROCESSORS_X": "9",
         "ARCHIVE_X_API_HASH": "h", "ARCHIVE_X_COOKIEJAR": "c", "ARCHIVE_X_KEY": "kelvin", "TELEGRAM_ARCHIVE_TOKEN_FILE": "t", "Os": "lower",
         "OS\n": "newline", "ARCHIVE_X_é": "é", "B": "b", "A": "a"},
]


def write_tree(folder: Path, tree):
    for rel, data, mtime in tree:
        p = folder / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(data)
        os.utime(p, (mtime, mtime))


def read_zip(data: bytes):
    out = []
    with zipfile.ZipFile(io.BytesIO(data)) as z:
        for info in z.infolist():
            # README.txt and manifest.json carry the clock's time (`writestr` with a name), not the bundle's: left out
            stamped = info.filename not in ("README.txt", "manifest.json")
            out.append({"name": info.filename, "deflated": info.compress_type == zipfile.ZIP_DEFLATED,
                        "date_time": list(info.date_time) if stamped else None, "text": z.read(info).decode("utf-8")})
    return out


def run_bundle(name, tmp: Path, *, max_file_bytes, max_total_bytes, extras, version="1.2.3", tree="TREE"):
    from telegram_archive.core import log_bundle as lb
    folder = tmp / name.replace(" ", "_")
    folder.mkdir()
    write_tree(folder, {"TREE": TREE, "TREE2": TREE2}[tree])
    buf = io.BytesIO()
    manifest = lb.build_bundle(buf, log_dir=folder, extras=extras, now=NOW, app_version=version, max_file_bytes=max_file_bytes, max_total_bytes=max_total_bytes)
    entries = read_zip(buf.getvalue())
    return {"name": name, "tree": tree, "max_file_bytes": max_file_bytes, "max_total_bytes": max_total_bytes, "version": version,
            "extras": json.dumps(list(extras.items())), "manifest": json.dumps(manifest, ensure_ascii=False), "entries": entries}


def build() -> str:
    from telegram_archive.core import log_bundle as lb
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        tree_dir = tmp / "tree"
        tree_dir.mkdir()
        write_tree(tree_dir, TREE)
        tree2_dir = tmp / "tree2"
        tree2_dir.mkdir()
        write_tree(tree2_dir, TREE2)
        listings = []
        for tree, folder in (("TREE", tree_dir), ("TREE2", tree2_dir)):
            for limit in (200, 3, 0):
                found, skipped = lb.list_logs(folder, limit)
                listings.append({"tree": tree, "limit": limit, "found": [p.relative_to(folder).as_posix() for p in found], "skipped": skipped})
        tails = []
        for name, data, limit in TAIL_FILES:
            p = tmp / ("tail_" + name.replace(" ", "_"))
            p.write_bytes(data)
            text, size, cut = lb.read_tail(p, limit)
            tails.append({"name": name, "data": data.hex(), "max_bytes": limit, "text": text, "size": size, "cut": cut})
        bundles = [
            run_bundle("everything", tmp, max_file_bytes=lb.MAX_FILE_BYTES, max_total_bytes=lb.MAX_TOTAL_BYTES, extras=EXTRAS),
            run_bundle("logs cut to their last part", tmp, max_file_bytes=200, max_total_bytes=lb.MAX_TOTAL_BYTES, extras={}, version=""),
            run_bundle("the size limit", tmp, max_file_bytes=lb.MAX_FILE_BYTES, max_total_bytes=700, extras=EXTRAS),
            run_bundle("a limit of 3 MB a log", tmp, max_file_bytes=3 * 1024 * 1024 + 5, max_total_bytes=lb.MAX_TOTAL_BYTES, extras={"a.txt": "x"}),
            run_bundle("a limit of three million bytes a log", tmp, max_file_bytes=3_000_000, max_total_bytes=lb.MAX_TOTAL_BYTES, extras={}),
            run_bundle("a long log cut", tmp, max_file_bytes=200, max_total_bytes=lb.MAX_TOTAL_BYTES, extras={}, tree="TREE2"),
        ]
        # a size limit the parts fill exactly: the first three extras fit, to the byte
        sizes = [f["bytes"] for f in json.loads(bundles[0]["manifest"])["files"]]
        bundles.append(run_bundle("a size limit filled to the byte", tmp, max_file_bytes=lb.MAX_FILE_BYTES, max_total_bytes=sum(sizes[:3]), extras=EXTRAS))
        names = tmp / "names"
        names.mkdir()
        first = lb.bundle_name(NOW)
        (names / first).write_bytes(b"")
        (names / first.replace(".zip", "-2.zip")).write_bytes(b"")
        unique = lb.unique_path(names, first).name
    data = {
        "trees": {name: [[rel, data.hex(), mtime] for rel, data, mtime in t] for name, t in (("TREE", TREE), ("TREE2", TREE2))},
        "isoformats": [[o, NOW.replace(tzinfo=timezone(timedelta(seconds=o))).isoformat(timespec="seconds")] for o in OFFSETS],
        "listings": listings, "tails": tails, "bundles": bundles,
        "now": NOW.isoformat(), "bundle_name": lb.bundle_name(NOW), "unique": unique,
        "redact": [[t, lb.redact(t)] for t in REDACT],
        "environ": [[json.dumps(e), lb.environment_text(e)] for e in ENVIRON],
        "max_file_bytes": lb.MAX_FILE_BYTES, "max_total_bytes": lb.MAX_TOTAL_BYTES, "max_log_files": lb.MAX_LOG_FILES,
    }
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_log_bundle_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
