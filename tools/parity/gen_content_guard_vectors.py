"""Record which item Python's content guard reads from an address, for the front door's copy (crates/ax-db/src/content_guard.rs).

    python tools/parity/gen_content_guard_vectors.py          # rewrite crates/ax-db/tests/content_guard_cases.json
    python tools/parity/gen_content_guard_vectors.py --check  # fail if the file is out of date

Each case is a (percent-decoded) path and `content_guard.target(path)`: the table and its arguments, or null. The Rust side must
read the same item, or say that only Python can decide (non-ASCII digits, numbers too big for an i64): never a different item.
"""
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-db" / "tests" / "content_guard_cases.json"

PATHS = [
    "/stream/-1001/5", "/stream/7/5", "/stream-cached/7/5/x", "/stream-compat/7/5", "/hls/7/5.m3u8", "/hls/7/5/seg.ts",
    "/api/thumb/-007/5", "/api/play/progress-x/7/5", "/api/play/a/7/5", "/api/play/A/7/5", "/api/play/progress_x/7/5",
    "/stream/7/5\n", "/stream/7/5\n\n", "/stream/7/5x", "/stream/7", "/stream/-/5", "/stream/7/-5", "/stream//5", "/Stream/7/5",
    "/stream/7/5?x", "/stream/9223372036854775807/9223372036854775807", "/stream/7/9223372036854775808",
    "/api/photos/7/5", "/api/photos/7/5.jpg", "/api/photos/-7/5/preview", "/api/photos/7/5/", "/api/photos/7/-5",
    "/api/channels/-1001", "/api/channels/-1001/videos", "/api/channels/-1001x", "/api/channels/", "/api/channels/1\n",
    "/api/performers/12", "/api/performers/12/videos", "/api/performers/-12", "/api/studios/3", "/api/studios/3.json",
    "/api/tags/3", "/api/library", "/", "", "stream/7/5", "/stream/٣/5", "/api/performers/१२",
]


def build() -> list:
    from telegram_archive.core.content_guard import target
    cases = []
    for path in PATHS:
        t = target(path)
        if t is None:
            cases.append({"path": path, "item": None})
            continue
        sql, args = t
        table = re.search(r"FROM (\w+)", sql).group(1)
        cases.append({"path": path, "item": {"table": table, "args": [a if isinstance(a, str) else str(a) for a in args]}})
    return cases


def main() -> int:
    text = json.dumps(build(), indent=1, ensure_ascii=False) + "\n"
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            print(f"{OUT} is out of date: run python tools/parity/gen_content_guard_vectors.py", file=sys.stderr)
            return 1
        print(f"{OUT.name} is up to date")
        return 0
    OUT.write_text(text, encoding="utf-8")
    print(f"wrote {OUT}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
