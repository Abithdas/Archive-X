"""Record the media manager's progress reporters (`media_manager/telegram_media_manager.py`: `_manager_conversion_progress_callback`,
`_manager_download_progress_callback`, `progress_printer`, `upload_status_printer`, `ask_nonempty`) for
`ax_telegram::manager_progress`.

Each case feeds a reporter a script of samples on a clock the case moves, with stand-ins for the runner and the database, and records
every line, telemetry row and log row.

`crates/ax-telegram/tests/manager_progress.rs` replays them.

    python tools/parity/gen_manager_progress_vectors.py            # rewrite the cases
    python tools/parity/gen_manager_progress_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import contextlib
import json
import sys
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "manager_progress_cases.json"

from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

missing = object()


@contextlib.contextmanager
def patched(calls, case, clock):
    class Runner:
        lock = threading.Lock()

        def heartbeat(self, progress=False):
            calls.append(["runner", self.live, self.operation])
            if case.get("runner_fails"):
                raise RuntimeError("runner gone")

    class Db:
        def set_job_transfer_telemetry(self, job_id, telemetry, min_interval=0.0):
            calls.append(["telemetry", job_id, telemetry, min_interval])
            if case.get("db_fails"):
                raise RuntimeError("db locked")

        def log(self, text, level, *, event, job_id=None, operation=None, details=None):
            calls.append(["log", text, level, event, job_id, operation, details])
            if case.get("db_fails"):
                raise RuntimeError("db locked")

    patches = {"MEDIA_MANAGER_RUNNER": Runner() if case.get("runner", True) else None,
               "MEDIA_MANAGER_DB": None, "TRANSFER_JOB_ID": case.get("global_job"),
               "print": lambda *a, end="\n", flush=False: calls.append(["print", " ".join(str(x) for x in a), end])}
    keep = {k: t.__dict__.get(k, missing) for k in patches}
    real = time.monotonic
    for k, v in patches.items():
        setattr(t, k, v)
    time.monotonic = lambda: clock[0]
    try:
        yield Db() if case.get("db", True) else None
    finally:
        time.monotonic = real
        for k, v in keep.items():
            if v is missing:
                delattr(t, k)
            else:
                setattr(t, k, v)


def run(case):
    calls = []
    clock = [case.get("start", 1000.0)]
    kind = case["kind"]
    with patched(calls, case, clock) as db:
        if kind == "convert":
            cb = t._manager_conversion_progress_callback(case.get("name"), db=db, job_id=case.get("job"))
        elif kind == "download":
            cb = t._manager_download_progress_callback(case.get("name"), db=db, job_id=case.get("job"))
        elif kind == "printer":
            cb = t.progress_printer(case["label"], with_rate=case.get("with_rate", False))
        elif kind == "status":
            cb = t.upload_status_printer(case["label"])
        else:
            answers = list(case["answers"])

            def inp(prompt):
                calls.append(["input", prompt])
                return answers.pop(0)
            t.input, keep_input = inp, t.__dict__.get("input", missing)
            try:
                calls.append(["result", t.ask_nonempty(case["prompt"])])
            finally:
                if keep_input is missing:
                    del t.input
                else:
                    t.input = keep_input
            return {**case, "calls": calls}
        for step in case["steps"]:
            clock[0] = step[-1]
            op = step[0]
            if op == "p":
                cb(step[1])
            elif op == "d":
                cb(step[1], step[2])
            elif op == "s":
                cb.status(step[1], step[2]) if kind == "download" else cb(step[1], step[2])
            elif op == "c":
                cb.complete(step[1])
    return {**case, "calls": calls}


CONVERT = [["p", 0.0, 1000.5], ["p", 0.01, 1001.0], ["p", 0.03, 1001.5], ["p", 0.06, 1002.2], ["p", 0.1, 1003.4], ["p", 0.12, 1004.5],
           ["p", 0.5, 1010.0], ["p", 0.999, 1010.3], ["p", 1.0, 1010.4], ["p", 1.2, 1011.6]]
DOWNLOAD = [["d", 0, 10_000_000, 1000.1], ["d", 1_000_000, 10_000_000, 1000.2], ["d", 2_000_000, 10_000_000, 1001.0],
            ["s", "Telegram asked to wait 5 s", 5, 1001.5], ["d", 4_500_000, 10_000_000, 1003.5], ["s", "", 0, 1004.0],
            ["d", 7_000_000, 10_000_000, 1005.0], ["d", 7_100_000, 10_000_000, 1005.1], ["d", 10_000_000, 10_000_000, 1007.0],
            ["c", None, 1007.2], ["c", 5, 1008.0]]
CASES = [
    {"label": "a conversion", "kind": "convert", "name": "film.mkv", "job": " job1 ", "steps": CONVERT},
    {"label": "a conversion without a name or a job", "kind": "convert", "steps": CONVERT[:6]},
    {"label": "a conversion with the job from the module", "kind": "convert", "name": "a.avi", "global_job": "J9", "steps": CONVERT[3:9]},
    {"label": "a conversion without a database or runner", "kind": "convert", "name": "a.avi", "job": "J", "db": False, "runner": False, "steps": CONVERT},
    {"label": "a conversion whose runner and database fail", "kind": "convert", "name": "a.avi", "job": "J", "runner_fails": True, "db_fails": True,
     "steps": CONVERT[4:]},
    {"label": "a long conversion", "kind": "convert", "name": "long.mp4", "job": "J", "steps": [["p", 0.03, 1100.0], ["p", 0.05, 4000.0], ["p", 1.0, 9000.0]]},
    {"label": "a download", "kind": "download", "name": "clip.mp4", "job": "J2", "steps": DOWNLOAD},
    {"label": "a download without a name", "kind": "download", "job": "J2", "steps": DOWNLOAD[:4]},
    {"label": "a download without a job", "kind": "download", "name": "x.mp4", "steps": DOWNLOAD},
    {"label": "a download without a database", "kind": "download", "name": "x.mp4", "job": "J", "db": False, "steps": DOWNLOAD},
    {"label": "a download of unknown size", "kind": "download", "name": "x.mp4", "job": "J",
     "steps": [["d", 0, 0, 1000.1], ["d", 500, 0, 1000.5], ["d", 900, 0, 1003.0], ["c", None, 1004.0]]},
    {"label": "a download completed with its size", "kind": "download", "name": "x.mp4", "job": "J",
     "steps": [["d", 100, 3000, 1000.1], ["c", 2048, 1002.0]]},
    {"label": "a download completed with nothing", "kind": "download", "name": "x.mp4", "job": "J", "steps": [["c", None, 1000.0]]},
    {"label": "a download completed at once", "kind": "download", "name": "x.mp4", "job": "J", "start": 1000.0, "steps": [["d", 3000, 3000, 1000.0], ["c", None, 1000.0]]},
    {"label": "a download that goes backwards", "kind": "download", "name": "x.mp4", "job": "J",
     "steps": [["d", 5_000_000, 9_000_000, 1003.0], ["d", 1_000_000, 9_000_000, 1004.0], ["d", 9_000_000, 9_000_000, 1009.0]]},
    {"label": "a printer", "kind": "printer", "label_": "Upload", "label": "Upload",
     "steps": [["d", 0, 1000, 1000.1], ["d", 10, 1000, 1000.2], ["d", 500, 1000, 1000.5], ["d", 1000, 1000, 1000.6], ["d", 5, 0, 1001.0]]},
    {"label": "Upload rate", "kind": "printer", "with_rate": True,
     "steps": [["d", 0, 50_000_000, 1000.1], ["d", 10_000_000, 50_000_000, 1002.0], ["d", 49_999_000, 50_000_000, 1003.0],
               ["d", 2_000_000_000, 4_000_000_000_000, 1004.0], ["d", 1, 900_000_000_000, 1005.0], ["d", 0, 0, 1006.0]]},
    {"label": "a conversion with a long name", "kind": "convert", "name": "n" * 230 + ".mkv", "job": "J", "steps": CONVERT[:3]},
    {"label": "a conversion's first percent", "kind": "convert", "name": "a.avi", "job": "J", "steps": [["p", 0.01, 1001.0], ["p", 0.021, 1002.5]]},
    {"label": "a download that ends at once", "kind": "download", "name": "x.mp4", "job": "J", "steps": [["d", 0, 100, 1000.1], ["d", 100, 100, 1000.2]]},
    {"label": "a download completed with no bytes", "kind": "download", "name": "x.mp4", "job": "J", "steps": [["d", 100, 3000, 1000.1], ["c", 0, 1002.0]]},
    {"label": "Edges", "kind": "printer", "with_rate": True, "start": 1000.0,
     "steps": [["d", 10, 10, 1000.0], ["d", 1000, 3_601_000, 1001.0], ["d", -5000, 0, 1002.0]]},
    {"label": "Status", "kind": "status", "steps": [["s", "FloodWait 5 s", 5, 1000.0], ["s", "", 0, 1001.0]]},
    {"label": "ask until answered", "kind": "ask", "prompt": "Name: ", "answers": ["", "   ", "\t x \n"]},
]


def build() -> str:
    return json.dumps({"cases": [run(c) for c in CASES]}, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_manager_progress_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
