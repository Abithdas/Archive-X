"""Record the size optimizer's encode loop (`core/size_optimizer.py`: `_run_encode`'s progress and `optimize_for_limit`'s passes) for
`ax_telegram::optimize`.

What is kept:
- `_run_encode` on a fake FFmpeg process whose progress lines arrive at chosen clock readings: every text it reports;
- `optimize_for_limit` with the encoder and the probe given, and each pass's FFmpeg answered from a script (its exit code, its
  error text, and the size of the file it leaves, if any): every command and label, every report, the answer or the error, and the
  files left in the output folder.

The clock starts at 1000 s so the first progress report is at once, as on a real monotonic clock (Python starts its last report at
0.0). `crates/ax-telegram/tests/optimize.rs` replays them.

    python tools/parity/gen_size_optimizer_vectors.py            # rewrite the cases
    python tools/parity/gen_size_optimizer_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import json
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "optimize_cases.json"

from telegram_archive.core import size_optimizer as sz  # noqa: E402

REAL_ASYNCIO = sz.asyncio

PROGRESS = [
    {"name": "every 3 seconds, with time left", "duration": 100.0, "start": 1000.0,
     "lines": [["frame=1", 1000.5], ["out_time_us=1000000", 1001.0], ["out_time_us=2000000", 1002.0], ["out_time_us=5000000", 1004.0],
               ["out_time_ms=10000000", 1004.5], ["out_time_us=50000000", 1010.0], ["progress=continue", 1011.0],
               ["out_time_us=99999999", 1020.0], ["out_time_us=200000000", 1030.0]]},
    {"name": "odd values are skipped", "duration": 0.5, "start": 1000.0,
     "lines": [["out_time_us=N/A", 1001.0], ["out_time_us=", 1002.0], ["out_time_us = 400000 ", 1003.0], ["out_time_us=-5", 1007.0],
               ["  out_time_us=300000  ", 1011.0], ["out_time=00:00:01", 1020.0], ["out_time_us=1e6", 1030.0], ["out_time_us=0", 1040.0]]},
    {"name": "under half a percent has no time left", "duration": 1000.0, "start": 1000.0,
     "lines": [["out_time_us=4000000", 1100.0], ["out_time_us=5000000", 1103.0], ["out_time_us=6000000", 1106.0], ["out_time_us=600000000", 1109.0],
               ["out_time_us=999000000", 1112.0]]},
    {"name": "a long encode has hours of minutes", "duration": 36000.0, "start": 1000.0,
     "lines": [["out_time_us=360000000", 2000.0], ["out_time_us=361000000", 2002.9], ["out_time_ms=362000000", 2003.0]]},
    {"name": "rounding the percentage", "duration": 8.0, "start": 1000.0,
     "lines": [["out_time_us=40000", 1003.0], ["out_time_us=120000", 1006.0], ["out_time_us=200000", 1009.0], ["out_time_us=7960000", 1012.0],
               ["out_time_us=7999999", 1015.0]]},
]


class FakeProc:
    def __init__(self, lines, loop):
        self.lines, self.loop, self.returncode = list(lines), loop, None
        self.stdout = SimpleNamespace(readline=self.readline)
        self.stderr = SimpleNamespace(read=self.read_err)

    async def readline(self):
        if not self.lines:
            return b""
        text, t = self.lines.pop(0)
        self.loop.now = t
        return (text + "\n").encode()

    async def read_err(self):
        return b"warning text"

    async def wait(self):
        self.returncode = 0
        return 0


class FakeLoop:
    def __init__(self, start):
        self.now = start

    def time(self):
        return self.now


def progress(case) -> list:
    loop = FakeLoop(case["start"])
    reports = []

    async def report(text):
        reports.append(text)

    async def spawn(*cmd, **kw):
        return FakeProc(case["lines"], loop)

    sz.asyncio = SimpleNamespace(create_subprocess_exec=spawn, subprocess=REAL_ASYNCIO.subprocess, create_task=REAL_ASYNCIO.create_task,
                                 get_running_loop=lambda: loop, wait_for=REAL_ASYNCIO.wait_for)
    try:
        rc, err = REAL_ASYNCIO.run(sz._run_encode(["ffmpeg"], case["duration"], "Compressing x", report))
    finally:
        sz.asyncio = REAL_ASYNCIO
    return {"reports": reports, "code": rc, "stderr": err}


META = {"width": 1920, "height": 1080, "fps": 25.0, "duration": 600.0}
GB = 1_000_000_000

OPTIMIZE = [
    {"name": "already within the limit", "source": "Clip.mp4", "size": 1000, "limit": 1000, "meta": META, "encoder": "h264_nvenc", "passes": []},
    {"name": "the first pass fits", "source": "Big Movie.mkv", "size": 5000, "limit": 3000, "meta": META, "encoder": "libx264",
     "passes": [{"size": 2900}]},
    {"name": "too big twice, then it fits", "source": "Big.mkv", "size": 5000, "limit": 3000, "meta": dict(META, width=1279, height=720),
     "encoder": "h264_qsv", "passes": [{"size": 4000}, {"size": 3100}, {"size": 2000}]},
    {"name": "a GPU encoder that fails gives way to libx264", "source": "x.avi", "size": 5000, "limit": 3000,
     "meta": {"width": None, "height": 600, "fps": None, "duration": 0.5, "bitrate": 8000}, "encoder": "h264_amf",
     "passes": [{"code": 1, "stderr": "  driver said no  ", "size": None}, {"size": 1}]},
    {"name": "libx264 failing too", "source": "x.mkv", "size": 5000, "limit": 3000, "meta": META, "encoder": "h264_nvenc",
     "passes": [{"code": 1, "stderr": " nv said no \n", "size": 10}, {"code": 0, "stderr": "y" * 500 + "  ", "size": 0}]},
    {"name": "libx264 failing at once", "source": "x.mkv", "size": 5000, "limit": 3000, "meta": {}, "encoder": "libx264",
     "passes": [{"code": 3, "stderr": "", "size": None}]},
    {"name": "four passes, all too big", "source": "x.y.mkv", "size": 10**6, "limit": 10, "meta": {"duration": 3, "bit_rate": 5}, "encoder": "libx264",
     "passes": [{"size": 100}, {"size": 90}, {"size": 80}, {"size": 70}]},
    {"name": "a pass of exactly the limit fits, on a large file", "source": "huge.mp4", "size": 4 * GB, "limit": 2 * GB, "meta": META,
     "encoder": "libx264", "passes": [{"size": 2 * GB}]},
    {"name": "an old candidate is not taken for this pass's", "source": "d.mp4", "size": 5000, "limit": 3000, "meta": META, "encoder": "libx264",
     "existing": ["d.telegram_opt_1.mp4"], "passes": [{"code": 0, "size": None}]},
    {"name": "an old candidate is removed", "source": "c.mp4", "size": 5000, "limit": 3000, "meta": META, "encoder": "libx264",
     "existing": ["c.telegram_opt_1.mp4", "c.telegram_opt_9.mp4", "other.telegram_opt_1.mp4", "c.telegram_opt_2.mkv"],
     "passes": [{"size": 3500}, {"size": 2500}]},
]


def optimize(case) -> dict:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        src = root / "in" / case["source"]
        src.parent.mkdir()
        with open(src, "wb") as f:
            f.truncate(case["size"])
        out_dir = root / "out"
        if case.get("existing"):
            out_dir.mkdir()
            for n in case["existing"]:
                (out_dir / n).write_bytes(b"old")
        runs, reports = [], []
        passes = list(case["passes"])

        def shown(a):
            return str(a).replace(str(root), "<root>")

        async def run_encode(cmd, duration, label, report):
            step = passes.pop(0)
            runs.append({"cmd": [shown(a) for a in cmd], "duration": duration, "label": label})
            if step.get("size") is not None:
                with open(cmd[-1], "wb") as f:
                    f.truncate(step["size"])
            return step.get("code", 0), step.get("stderr", "")

        async def report(text):
            reports.append(text)

        async def best():
            return case["encoder"]

        sz._run_encode, sz.best_h264_encoder = run_encode, best
        try:
            path, info = asyncio.run(sz.optimize_for_limit("ffmpeg", src, out_dir, case["limit"], lambda probe, p: dict(case["meta"]),
                                                           report=report))
            answer = {"path": shown(path), "info": info}
        except RuntimeError as e:
            answer = {"error": str(e)}
        left = sorted(f"{p.relative_to(root)} {p.stat().st_size}" for p in root.rglob("*") if p.is_file())
    return {**case, "answer": answer, "runs": runs, "reports": reports, "left": left}


def build() -> str:
    real_run, real_best = sz._run_encode, sz.best_h264_encoder
    cases = {"progress": [{**c, **progress(c)} for c in PROGRESS]}
    try:
        cases["optimize"] = [optimize(c) for c in OPTIMIZE]
    finally:
        sz._run_encode, sz.best_h264_encoder = real_run, real_best
    return json.dumps(cases, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text() != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_size_optimizer_vectors.py")
        print("up to date")
        return
    OUT.write_text(text)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
