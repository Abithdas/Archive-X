"""Record the transfer clocks (`engines/transfer_timing.py`) and the rolling progress (`engines/transfer_progress.py`) for
`ax_telegram::transfer`.

Every clock reading is given (Python's `time.monotonic` is replaced by the case's times), so the answers are exact. What is kept:
- each video's step clock after every step (the steps in their order, the total, the text);
- the job's timer after every step (its summary, with the order of its steps, and its text);
- the rolling progress after every sample, and at the end;
- `format_eta` and `format_size` of chosen values, ties of the rounding among them.

`crates/ax-telegram/tests/transfer.rs` replays them.

    python tools/parity/gen_transfer_vectors.py            # rewrite the cases
    python tools/parity/gen_transfer_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "transfer_cases.json"

from telegram_archive.engines import transfer_progress as tp  # noqa: E402
from telegram_archive.engines import transfer_timing as tt  # noqa: E402


class Clock:
    def __init__(self, t=0.0):
        self.t = t

    def __call__(self):
        return self.t


def clock_state(c: tt.ItemClock) -> dict:
    return {"steps": [[k, v] for k, v in c.steps.items()], "total": c.total, "text": c.text()}


def timer_state(t: tt.TransferTimer) -> dict:
    s = t.summary()
    return {"summary": s, "step_order": list(s["steps"]), "text": t.text()}


# A clock case: [op, ...]. ("start", t) makes the clock at time t; ("mark", step, t); ("add", step, seconds); ("pause",);
# ("resume", t). A timer case also has ("finish", ok) of the clock so far, ("flood", s), ("batch", n), ("reuse", ok), ("reset",).
CLOCKS = [
    {"name": "the steps of one video", "ops": [
        ["start", 100.0], ["mark", "refresh", 100.4], ["mark", "prepare", 100.43], ["mark", "copy", 103.2], ["mark", "copy", 104.0],
        ["pause"], ["mark", "verify", 130.0], ["resume", 131.0], ["mark", "verify", 131.25], ["add", "delete", 0.75], ["add", "delete", -2],
        ["mark", "custom", 131.3], ["mark", "later", 132.0], ["mark", "confirm", 131.0],
    ]},
    {"name": "nothing worth a tenth", "ops": [["start", 5.0], ["mark", "copy", 5.04], ["mark", "zzz", 5.08]]},
    {"name": "rounding ties", "ops": [["start", 0.0], ["add", "copy", 0.25], ["add", "verify", 0.35], ["add", "cover", 2.5], ["add", "picture", 0.05]]},
]

TIMERS = [
    {"name": "a job", "ops": [
        ["text"],
        ["start", 0.0], ["mark", "copy", 3.0], ["mark", "verify", 4.0], ["finish", True],
        ["start", 10.0], ["mark", "copy", 15.0], ["mark", "picture", 15.5], ["mark", "odd", 16.0], ["finish", True],
        ["start", 20.0], ["mark", "copy", 99.0], ["finish", False],
        ["flood", 12.4], ["flood", -3], ["flood", 30.25], ["batch", 3], ["batch", 2], ["reuse", True], ["reuse", True], ["reuse", False],
        ["reset"],
        ["start", 0.0], ["mark", "copy", 1.0], ["finish", True], ["reuse", True],
    ]},
    {"name": "equal steps keep their order", "ops": [
        ["start", 0.0], ["mark", "verify", 1.0], ["mark", "copy", 2.0], ["mark", "cover", 3.0], ["finish", True], ["flood", 0.4],
    ]},
    {"name": "a finished video of no time", "ops": [["start", 0.0], ["finish", True], ["batch", 1]]},
    {"name": "a step too short to show", "ops": [["start", 0.0], ["mark", "copy", 2.0], ["mark", "confirm", 2.04], ["finish", True]]},
]

# A progress case: the window and minimum, the start, then [current, total, now] samples and ["finish", current, total, now].
PROGRESS = [
    {"name": "a steady upload", "window": 10.0, "minimum": 2.0, "start": 1000.0, "samples": [
        [0, 100_000_000, 1000.0], [1_048_576, 100_000_000, 1000.5], [3_145_728, 100_000_000, 1001.5], [6_291_456, 100_000_000, 1002.5],
        [9_437_184, 100_000_000, 1004.0], [20_000_000, 100_000_000, 1009.0], [30_000_000, 100_000_000, 1013.0],
        [40_000_000, 100_000_000, 1015.0], ["finish", None, None, 1016.0],
    ]},
    {"name": "a flood wait starts again", "window": 10.0, "minimum": 2.0, "start": 0.0, "samples": [
        [0, 50_000_000, 0.0], [5_000_000, 50_000_000, 2.0], [10_000_000, 50_000_000, 4.0], [10_000_000, 50_000_000, 30.0],
        [11_000_000, 50_000_000, 31.0], [14_000_000, 50_000_000, 33.0], [60_000_000, 50_000_000, 35.0], ["finish", 50_000_000, None, 36.0],
    ]},
    {"name": "it went backwards", "window": 4.0, "minimum": 1.0, "start": 0.0, "samples": [
        [0, 1000, 0.0], [500, 1000, 1.0], [800, 1000, 2.0], [100, 1000, 2.5], [300, 1000, 3.0], [600, 1000, 4.0], [600, 1000, 5.0],
        [-5, 0, 6.0], ["finish", None, 2000, 6.5],
    ]},
    {"name": "the floors of the window and the minimum", "window": 0.5, "minimum": 0.1, "start": 0.0, "samples": [
        [0, 10, 0.0], [5, 10, 0.5], [6, 10, 1.0], [8, 10, 2.0], [9, 10, 2.5], ["finish", None, None, 2.5],
    ]},
    {"name": "no total", "window": 10.0, "minimum": 2.0, "start": 0.0, "samples": [
        [100, 0, 0.0], [5000, 0, 3.0], ["finish", None, None, 3.0005],
    ]},
    {"name": "more bytes at the end than the total", "window": 10.0, "minimum": 2.0, "start": 0.0, "samples": [
        [0, 1000, 0.0], [900, 1000, 3.0], ["finish", 1500, None, 4.0],
    ]},
]

ETAS = [None, -4, 0, 0.9, 59, 60, 61.7, 3599, 3600, 3661, 86399, 360000]
SIZES = [0, -3, 1, 1023, 1023.9, 1024, 1536, 1048575, 1048576, 5.5 * 1048576, 1073741824, 1099511627776, 3 * 1024 ** 5, 1024 ** 6, 0.005 * 1024]


def run_clock(case):
    clk = Clock()
    item = None
    out = []
    for op in case["ops"]:
        kind = op[0]
        if kind == "start":
            clk.t = op[1]
            item = tt.ItemClock(clock=clk)
        elif kind == "mark":
            clk.t = op[2]
            item.mark(op[1])
        elif kind == "add":
            item.add(op[1], op[2])
        elif kind == "pause":
            item.pause()
        elif kind == "resume":
            clk.t = op[1]
            item.resume()
        out.append(clock_state(item))
    return {**case, "results": out}


def run_timer(case):
    clk = Clock()
    timer = tt.TransferTimer()
    item = None
    out = []
    for op in case["ops"]:
        kind = op[0]
        if kind == "start":
            clk.t = op[1]
            item = tt.ItemClock(clock=clk)
        elif kind == "mark":
            clk.t = op[2]
            item.mark(op[1])
        elif kind == "finish":
            timer.finish(item, ok=op[1])
        elif kind == "flood":
            timer.flood(op[1])
        elif kind == "batch":
            timer.batch(op[1])
        elif kind == "reuse":
            timer.reuse(op[1])
        elif kind == "reset":
            timer.reset()
        out.append(timer_state(timer))
    return {**case, "results": out}


def run_progress(case):
    saved = tp.time.monotonic
    clk = Clock(case["start"])
    tp.time.monotonic = clk
    try:
        progress = tp.RollingTransferProgress(window_seconds=case["window"], minimum_seconds=case["minimum"])
        out = []
        for sample in case["samples"]:
            if sample[0] == "finish":
                clk.t = sample[3]
                out.append(progress.finish(sample[1], sample[2]))
            else:
                out.append(progress.update(sample[0], sample[1], now=sample[2]))
    finally:
        tp.time.monotonic = saved
    return {**case, "results": out}


def build() -> str:
    data = {
        "clocks": [run_clock(c) for c in CLOCKS],
        "timers": [run_timer(c) for c in TIMERS],
        "progress": [run_progress(c) for c in PROGRESS],
        "etas": [[v, tp.format_eta(v)] for v in ETAS],
        "sizes": [[v, tp.format_size(v)] for v in SIZES],
    }
    return json.dumps(data, indent=1, sort_keys=True) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text() != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_transfer_vectors.py")
        print("up to date")
        return
    OUT.write_text(text)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
