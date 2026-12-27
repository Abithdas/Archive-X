"""Record a transfer's preparation child job (`media_manager/mm_vertical_mover.py`: `_run_metadata_child_job`) for
`ax_telegram::transfer_prepare`.

The job table is a dict of rows; the child's status moves through the case's list of answers, one per read. The job manager, its loop,
the transfer's control checkpoint and `asyncio.sleep` are stand-ins that record what they were given.

`crates/ax-telegram/tests/transfer_prepare.rs` replays them.

    python tools/parity/gen_transfer_prepare_vectors.py            # rewrite the cases
    python tools/parity/gen_transfer_prepare_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import copy
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "transfer_prepare_cases.json"

from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402


def error(spec):
    raise (getattr(builtins, spec["class"], None) or type(spec["class"], (Exception,), {}))(spec["text"])


def run(case):
    calls = []
    jobs = copy.deepcopy(case.get("jobs", {"P1": {"status": "RUNNING", "detail": "{}"}}))
    polls = {k: list(v) for k, v in case.get("polls", {}).items()}
    fail = case.get("fail", {})
    counts = {"checkpoint": 0, "created": 0}

    class Db:
        def get_job(self, job_id):
            calls.append(["get_job", job_id])
            if fail.get(f"get_job:{job_id}"):
                error(fail[f"get_job:{job_id}"])
            queue = polls.get(job_id)
            if queue:
                row = queue.pop(0)
                jobs[job_id] = row
                return copy.deepcopy(row)
            return copy.deepcopy(jobs.get(job_id))

        def create_job(self, kind, target, destination, interactive, detail=None):
            counts["created"] += 1
            calls.append(["create_job", kind, target, destination, interactive, detail])
            if fail.get("create_job"):
                error(fail["create_job"])
            jid = f"C{counts['created']}"
            jobs[jid] = {"status": "QUEUED", "detail": detail}
            return jid

        def update_job(self, job_id, **fields):
            calls.append(["update_job", job_id, fields])
            if fail.get(f"update_job:{next(iter(fields))}"):
                error(fail[f"update_job:{next(iter(fields))}"])

        def log(self, text, level, event=None, job_id=None):
            calls.append(["log", text, level, event, job_id])

    class Manager:
        def submit(self, jid):
            calls.append(["submit", jid])

    class Loop:
        def call_soon_threadsafe(self, fn, *args):
            fn(*args)

    async def checkpoint():
        counts["checkpoint"] += 1
        calls.append(["checkpoint"])
        if case.get("stop_at") == counts["checkpoint"]:
            error({"class": "RuntimeError", "text": "Telegram Transfer stopped by the operator"})

    async def sleep(seconds):
        calls.append(["sleep", seconds])

    keep = (t.transfer_control_checkpoint, t.asyncio.sleep)
    t.transfer_control_checkpoint, t.asyncio.sleep = checkpoint, sleep
    manager = None if case.get("no_manager") else Manager()
    loop = asyncio.new_event_loop()
    try:
        got = loop.run_until_complete(t._run_metadata_child_job(
            Db(), manager, None if case.get("no_loop") else Loop(), parent_job_id=case.get("parent", "P1"), channel_ids=case.get("channels", ["-1002", -1003]),
            stages=case.get("stages", ["inventory"]), label=case.get("prep_label", "Inventory"), existing_job_id=case.get("existing")))
        result = {"ok": got}
    except BaseException as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": [type(exc).__name__, str(exc)]}
    finally:
        t.transfer_control_checkpoint, t.asyncio.sleep = keep
        loop.close()
    return {**case, "result": result, "calls": calls}


DONE = {"status": "COMPLETED"}
INCOMPLETE = {"status": "COMPLETED_WITH_ERRORS", "detail": json.dumps({"channel_queue": [{"state": "INCOMPLETE", "phases": {"a": "DONE"}}],
                                                                       "incomplete_videos": 3})}
FAILED_PHASE = {"status": "COMPLETED_WITH_ERRORS", "detail": json.dumps({"channel_queue": [{"state": "COMPLETED", "phases": {"a": "FAILED"}}]})}
CASES = [
    {"label": "nothing to prepare", "channels": []},
    {"label": "new inventory, done at once", "polls": {"C1": [DONE]}},
    {"label": "new metadata, done after waiting", "stages": ["metadata", "assets"], "prep_label": "Metadata & assets",
     "polls": {"C1": [{"status": "QUEUED"}, {"status": "RUNNING"}, {}, DONE]}},
    {"label": "new, only some videos not ready", "polls": {"C1": [INCOMPLETE]}},
    {"label": "new, a failed phase", "polls": {"C1": [FAILED_PHASE]}},
    {"label": "new, failed", "polls": {"C1": [{"status": "FAILED"}]}},
    {"label": "new, cancelled", "polls": {"C1": [{"status": "CANCELLED"}]}},
    {"label": "new, detail not an object", "polls": {"C1": [{"status": "COMPLETED_WITH_ERRORS", "detail": "[1]"}]}},
    {"label": "new, child gone", "polls": {"C1": [None, DONE]}},
    {"label": "stopped while waiting", "polls": {"C1": [{"status": "RUNNING"}, {"status": "RUNNING"}]}, "stop_at": 2},
    {"label": "no manager", "no_manager": True},
    {"label": "no manager loop", "no_loop": True},
    {"label": "existing done", "existing": "C9", "jobs": {"P1": {}, "C9": DONE}},
    {"label": "existing incomplete", "existing": "C9", "jobs": {"P1": {}, "C9": INCOMPLETE}},
    {"label": "existing failed phase", "existing": "C9", "jobs": {"P1": {}, "C9": FAILED_PHASE}},
    {"label": "existing cancelled", "existing": "C9", "jobs": {"P1": {}, "C9": {"status": "CANCELLED"}}},
    {"label": "existing failed", "existing": "C9", "jobs": {"P1": {}, "C9": {"status": "FAILED"}}},
    {"label": "existing running, resumed", "existing": "C9", "jobs": {"P1": {"detail": json.dumps({"x": 1, "preparation_jobs": {"inventory": "old"}})}, "C9": {"status": "RUNNING"}},
     "polls": {"C9": [{"status": "RUNNING"}, DONE]}},
    {"label": "existing gone, resumed", "existing": 9, "jobs": {"P1": {}}, "polls": {"9": [None, DONE]}},
    {"label": "existing, no manager", "existing": "C9", "jobs": {"C9": {"status": "PAUSED"}}, "no_manager": True},
    {"label": "existing empty id makes a new one", "existing": "", "polls": {"C1": [DONE]}},
    {"label": "parent missing", "jobs": {}, "polls": {"C1": [DONE]}},
    {"label": "parent detail broken", "jobs": {"P1": {"detail": "{bad"}}, "polls": {"C1": [DONE]}},
    {"label": "parent detail a list", "jobs": {"P1": {"detail": "[]"}}, "polls": {"C1": [DONE]}},
    {"label": "parent preparation_jobs not an object", "jobs": {"P1": {"detail": json.dumps({"preparation_jobs": [1]})}}, "polls": {"C1": [DONE]}},
    {"label": "parent read fails", "fail": {"get_job:P1": {"class": "OSError", "text": "locked"}}, "polls": {"C1": [DONE]}},
    {"label": "parent detail write fails", "fail": {"update_job:detail": {"class": "OSError", "text": "locked"}}, "polls": {"C1": [DONE]}},
    {"label": "operation write fails", "fail": {"update_job:current_operation": {"class": "OSError", "text": "locked"}}},
    {"label": "create fails", "fail": {"create_job": {"class": "OSError", "text": "full"}}},
    {"label": "no parent id", "parent": None, "jobs": {}, "polls": {"C1": [DONE]}},
    {"label": "numeric parent and odd channels", "parent": 77, "channels": [1, "x é"], "jobs": {"77": {"detail": json.dumps({"ü": 1.5})}}, "polls": {"C1": [DONE]}},
    {"label": "child poll fails", "fail": {"get_job:C1": {"class": "OSError", "text": "gone"}}},
]


def build() -> str:
    data = {"cases": [run(c) for c in CASES]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_transfer_prepare_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
