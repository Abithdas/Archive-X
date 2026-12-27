"""Record one transfer item moved on its own, or only posted (`media_manager/telegram_media_manager.py`: `media_process_one`, `media_post_one`;
`mm_vertical_mover.py`: `_media_process_one_unlocked`) for `ax_telegram::transfer_job`.

The record book is a real SQLite database holding the case's rows. The lock, the posting and the finish are stand-ins that record what
they are given.

`crates/ax-telegram/tests/transfer_job.rs` replays them.

    python tools/parity/gen_transfer_job_vectors.py            # rewrite the cases
    python tools/parity/gen_transfer_job_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import contextlib
import json
import sqlite3
import sys
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(Path(__file__).resolve().parent))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "transfer_job_cases.json"

import gen_transfer_candidates_vectors as cand  # noqa: E402
import gen_transfer_setup_vectors as setup  # noqa: E402
from telegram_archive.core import video_locks  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

SCHEMA = "CREATE TABLE media(source_channel TEXT, source_message_id INTEGER, identity_key TEXT, oshash TEXT)"


def run(case):
    calls = []
    db = None
    if case.get("db", True):
        conn = sqlite3.connect(":memory:")
        conn.row_factory = sqlite3.Row
        if case.get("table", True):
            conn.execute(case.get("schema", SCHEMA))
            for row in case.get("rows", []):
                conn.execute("INSERT INTO media VALUES(?,?,?,?)", row)
        db = SimpleNamespace(lock=contextlib.nullcontext(), conn=conn)

    @contextlib.asynccontextmanager
    async def lock(*, identity_key="", source_channel="", source_message_id=0, file_path=None):
        calls.append(["lock", identity_key, source_channel, source_message_id, str(file_path)])
        yield "k"
        calls.append(["unlock"])

    async def post_pair(client, source, destination, message, state, sm, dm, **kw):
        calls.append(["post_pair", int(message.id)])
        if "post_error" in case:
            raise getattr(builtins, case["post_error"][0])(case["post_error"][1])
        return "P"

    async def finish(client, source, destination, group, state, sm, dm, db=None, save_state_fn=None):
        calls.append(["finish_moves", len(group)])
        if "finish_error" in case:
            raise getattr(builtins, case["finish_error"][0])(case["finish_error"][1])
        return [None if r is None else getattr(builtins, r[0])(r[1]) for r in case.get("results", [None])]

    keep = (video_locks.video_operation_lock, t._media_post_pair, t._media_finish_moves)
    video_locks.video_operation_lock, t._media_post_pair, t._media_finish_moves = lock, post_pair, finish
    source = setup.entity(case.get("source", 5001))
    message = cand.message(case.get("message", cand.vid(7)))
    try:
        one = t.media_post_one if case.get("op") == "post" else t.media_process_one
        ok = asyncio.run(one(None, source, setup.entity(6001), message, {"items": {}}, "VIDEO", "VIDEO", db=db))
        result = {"ok": ok}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": [type(exc).__name__, str(exc)]}
    finally:
        video_locks.video_operation_lock, t._media_post_pair, t._media_finish_moves = keep
    return {**case, "result": result, "calls": calls}


ROWS = [["-1005001", 7, "IDK", "abcdef0123456789"], ["-1005001", 8, "only-identity", None], ["-1005001", 9, None, ""], ["-1005001", 10, 42, 0], ["-1005001", 13, "id13", ""],
        ["-1005002", 7, "other channel", "ffff"]]
CASES = [
    {"label": "known by its oshash", "rows": ROWS},
    {"label": "known by its identity key", "rows": ROWS, "message": cand.vid(8)},
    {"label": "no identity saved", "rows": ROWS, "message": cand.vid(9)},
    {"label": "a number as identity key", "rows": ROWS, "message": cand.vid(10)},
    {"label": "an empty oshash gives way to the identity key", "rows": ROWS, "message": cand.vid(13)},
    {"label": "not in the record book", "rows": ROWS, "message": cand.vid(11)},
    {"label": "another channel", "rows": ROWS, "source": 5002},
    {"label": "no database", "db": False},
    {"label": "no media table", "table": False},
    {"label": "a media table without the columns", "schema": "CREATE TABLE media(source_channel TEXT, source_message_id INTEGER)"},
    {"label": "message id 0", "rows": [["-1005001", 0, "zero", "z"]], "message": cand.vid(0)},
    {"label": "a message without a name", "message": {"id": 12, "video": True, "document": [], "file": {"name": None, "mime": "video/mp4", "size": 1}}},
    {"label": "posting fails", "post_error": ["OSError", "upload"]},
    {"label": "finishing fails", "finish_error": ["RuntimeError", "ledger"]},
    {"label": "the video is not finished", "results": [["ConnectionError", "verify failed"]]},
    {"label": "no result", "results": []},
    {"label": "two results", "results": [None, None]},
    {"label": "post only: known by its oshash", "op": "post", "rows": ROWS},
    {"label": "post only: known by its identity key", "op": "post", "rows": ROWS, "message": cand.vid(8)},
    {"label": "post only: no database", "op": "post", "db": False, "message": cand.vid(9)},
    {"label": "post only: posting fails", "op": "post", "post_error": ["OSError", "upload"]},
]


def build() -> str:
    data = {"entities": {str(k): setup.described(k) for k in setup.ENTITIES}, "cases": [run(c) for c in CASES]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_transfer_job_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
