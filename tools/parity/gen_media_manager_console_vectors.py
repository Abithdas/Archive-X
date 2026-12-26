"""Record the Telegram Media Manager's console bridge and shared helpers (`media_manager/runner.py`: `resolve_job_mode`, the runner's
`_print`, `_input`, `_commit` and `snapshot`; `media_manager/telegram_media_manager.py`: `human_size`, `safe_video_name`,
`source_thumbnail_filename_candidates`, `_ffmpeg_time_seconds`) for `ax_telegram::media_manager`.

Each console case drives one `MediaManagerRunner` through prints and questions (their answers given at once), with its clock, its log
file and its database as stand-ins, and records after each step the console's part of the snapshot, the lines kept for the log file
and the database's log lines; a question also records the prompt and live line shown while it waited.

`crates/ax-telegram/tests/media_manager_console.rs` replays them.

    python tools/parity/gen_media_manager_console_vectors.py            # rewrite the cases
    python tools/parity/gen_media_manager_console_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import json
import sys
import time
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "media_manager_console_cases.json"

from telegram_archive.media_manager import runner  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as tmm  # noqa: E402

MODES = [("TELEGRAM_TRANSFER", None), ("TELEGRAM_TRANSFER", {}), (" telegram_transfer ", {"mode": ""}), ("X", {"mode": "transfer"}),
         ("X", {"mode": " duplicate "}), ("X", {"mode": "cleanup"}), ("X", {"mode": "auto"}), ("X", {"mode": "1"}), ("X", {"mode": 5}),
         ("X", {"mode": 6}), ("X", {"mode": "nope"}), ("TELEGRAM_TRANSFER", {"mode": "nope"}), ("X", {}), ("", None), (None, None),
         ("TELEGRAM_TRANSFER", {"mode": None}), ("TELEGRAM_TRANSFER", {"mode": 0}), ("TELEGRAM_TRANSFER", {"mode": False}),
         ("TELEGRAM_TRANSFER", ["mode"]), ("X", {"mode": True}), ("X", {"mode": "ﬁve"}), ("X", {"mode": "Transfer\n"})]

P = "print"
CONSOLE = [
    {"label": "lines and the live line", "steps": [[P, ["hello"]], [P, ["a", "b", 3], "-"], [P, ["part"], " ", ""], [P, [" one"], " ", ""],
                                                   [P, [" two\nnext"], " ", ""], [P, [""]], [P, ["x\ny\n\nz"]]]},
    {"label": "carriage returns", "steps": [[P, ["10%\r20%\r30%"], " ", ""], [P, ["\r40%"], " ", ""], [P, ["\rdone"]],
                                            [P, ["a\rb\rc\r"]], [P, ["\r"], " ", ""], [P, ["  spaced  \t"], " ", ""], [P, ["\n"], " ", ""]]},
    {"label": "an end of None", "steps": [[P, ["a"], " ", None], [P, ["b", "c"], "", None]]},
    {"label": "the items of a transfer", "steps": [
        [P, ["[PREFETCH] 5/116 messages"]], [P, ["[PREFETCH] 116/116 messages"]], [P, ["[PREFETCH COMPLETE] 116 items"]],
        [P, ["CHANNEL 1/1 | ITEM 1/116 | a.mp4"]], [P, ["  uploading..."]], [P, ["MOVE COMPLETE a.mp4"]],
        [P, ["CHANNEL 1/1 | ITEM 2/116 | b.mp4"]], [P, ["COPY COMPLETE"]], [P, ["MOVE COMPLETED"]],
        [P, ["CHANNEL 1/1 | ITEM 1,000/1,200 | c.mp4"]], [P, ["  MOVE COMPLETE"]], [P, ["ITEM 5/0"]], [P, ["ITEM 0/9"]],
        [P, ["ITEM 99/9"]], [P, ["MOVE COMPLETE"]], [P, ["XITEM 3/9"]], [P, ["ITEM  4 / 9"]]]},
    {"label": "process counts", "steps": [
        [P, ["PROCESS 3/10 a.mp4"]], [P, ["PROCESS 3/10 already moved"]], [P, ["[3/10] x"]], [P, ["[ORPHAN 4/10] y"]],
        [P, ["  PROCESS   7 / 10"]], [P, ["PROCESS 0/10"]], [P, ["PROCESS 12/10"]], [P, ["PROCESS 1/0"]], [P, ["[PREFETCH] 2/4"]],
        [P, ["PROCESS 5/10 ALREADY there"]], [P, ["PROCESS5/10"]], [P, ["[ORPHAN5/10]"]], [P, ["x PROCESS 1/2"]],
        [P, ["PROCESS 1,2,3/4,5"]], [P, ["[PREFETCH]3/4 PROCESS"]], [P, ["MOVE COMPLETE"]]]},
    {"label": "an item and a process on one line", "steps": [[P, ["PROCESS 3/10 ITEM 4/20"]], [P, ["[PREFETCH COMPLETE] ITEM 2/5"]],
                                                              [P, ["[PREFETCH COMPLETE] PROCESS 2/5"]]]},
    {"label": "the operation", "steps": [[P, ["====="]], [P, ["  --- ** ~~ ##  __ "]], [P, ["= a ="]], [P, ["x" * 200]],
                                         [P, ["é" * 170]], [P, ["   "]], [P, ["\t step two \t"]]]},
    {"label": "errors logged, two seconds apart", "db": True, "steps": [
        ["clock", 100.0], [P, ["Error: something"]], [P, ["error again"]], ["clock", 101.5], [P, ["ERROR: third"]],
        ["clock", 102.1], [P, ["Upload FAILED for a.mp4"]], ["clock", 105.0], [P, ["Done. failed: 0 items"]],
        ["clock", 108.0], [P, ["timeout waiting"]], ["clock", 111.0], [P, [" " * 3 + "x" * 38 + "failed"]],
        ["clock", 114.0], [P, ["x" * 37 + "failed"]], ["clock", 117.0], [P, ["failed : 0"]], ["clock", 120.0], [P, ["failed: 01"]],
        ["clock", 123.0], [P, ["errors: none, failed:0x"]], ["clock", 126.0], [P, ["E" * 400]], ["clock", 126.5], [P, ["Error " + "y" * 400]],
        ["clock", 130.0], [P, ["İError"]], ["clock", 133.0], [P, ["ERROR"]]]},
    {"label": "failed at the edge of the first 40 letters", "db": True, "steps": [
        ["clock", 10.0], [P, ["x" * 35 + "failed"]], ["clock", 20.0], [P, ["x" * 34 + "failed"]], ["clock", 22.0], [P, ["error exactly two later"]],
        ["clock", 24.5], [P, ["error later"]]]},
    {"label": "more lines than the snapshot shows", "steps": [[P, ["\n".join(f"line {i}" for i in range(1600))]]]},
    {"label": "errors without a database", "steps": [["clock", 100.0], [P, ["Error: something"]], ["clock", 101.0], [P, ["error two"]]]},
    {"label": "the first error at the start of the clock", "db": True, "steps": [["clock", 1.0], [P, ["error one"]], ["clock", 2.5],
                                                                              [P, ["error two"]], ["clock", 3.5], [P, ["error three"]]]},
    {"label": "questions", "steps": [["input", "Source channel: ", "12"], [P, ["Pick one"], " ", ""], ["input", " [y/N]: ", "y"],
                                     ["input", "", "x"], ["input", "   ", ""], [P, ["half"], " ", ""], ["input", "", "a b"],
                                     ["input", "Q\n", "z"], ["input", "Again?  ", "  spaced  "], [P, ["after"]]]},
    {"label": "a question after a carriage return", "steps": [[P, ["10%\r"], " ", ""], ["input", "Continue? ", "yes"]]},
    {"label": "an item answered", "steps": [["input", "ITEM 3/7 go? ", "ok"], ["input", "PROCESS 2/4 ", "go"]]},
]

HUMAN = [0, 1, 1023, 1024, 1536, 1048575, 1048576, 5 * 1024 ** 3, 1024 ** 4, 1024 ** 5 * 3, 0.25, 0.35, 1023.95, 1023.96, 10239.5,
         -5, -2048, 1e30, float("inf"), float("-inf"), float("nan"), None, "", 12.05, 0.05, 2.25 * 1024]
NAMES = [("a.mp4", 1), ("A.MKV", 2), ("a.txt", 3), ("noext", 4), (None, 5), ("", 6), ("a.tar.gz", 7), (".mp4", 8), ("x/b.mov", 9),
         ("x.mp4/b", 10), ("film.YUV", 11), ("film.mpeg2", 12), ("film.mp4 ", 13), ("ü.webm", 14), ("raise", 15)]
THUMBS = ["a.mp4", "A.MP4", "  a.mkv  ", "noext", "", "   ", "x/y/b.mov", "a.b.c", ".hidden", "..mp4", "Ünï.MP4", "a.mp4.jpg", "x/.y.mp4",
          "a/./b.mp4", "dir/", None, "İ.mp4", "ß.MP4", "a .mp4", "a. mp4"]
TIMES = ["", "  ", "N/A", "n/a", "0", "1500000", "-5", "1e6", "1_000_000", " 2000000 ", "abc", "inf", "nan", "00:00:01.5", "01:02:03.25",
         "1:2", "1:2:3:4", "a:b:c", "-1:00:00", "00:00:-5", "1_0:0:0", " 1 : 2 : 3 ", "00:00:inf", "00:00:nan", None, "٣", "00:00:١٫٥"]


def console_case(case: dict) -> dict:
    clock = [0.0]
    kept: list = []
    logs: list = []
    r = runner.MediaManagerRunner()
    r.db = SimpleNamespace(log=lambda m, level: logs.append([m, level])) if case.get("db") else None
    r._keep_line = lambda line: kept.append(line)
    out = []
    keep = runner.time
    runner.time = SimpleNamespace(monotonic=lambda: clock[0], strftime=time.strftime)
    try:
        for step in case["steps"]:
            asked = None
            if step[0] == "clock":
                clock[0] = step[1]
            elif step[0] == "print":
                kwargs = {}
                if len(step) > 2:
                    kwargs["sep"] = step[2]
                if len(step) > 3:
                    kwargs["end"] = step[3]
                r._print(*step[1], **kwargs)
            else:
                seen = {}

                class Answers:
                    @staticmethod
                    def get(timeout=None, answer=step[2]):
                        seen.update(prompt=r.prompt, live=r.live)
                        return answer

                r.answers = Answers
                r.thread = SimpleNamespace(is_alive=lambda: True)
                got = r._input(step[1])
                asked = {"prompt": seen["prompt"], "live": seen["live"], "returned": got}
            snap = r.snapshot(0)
            out.append({"console": {k: snap[k] for k in ("prompt", "live", "seq", "lines", "completed", "total", "operation")},
                        "heartbeats": r.heartbeat_count, "asked": asked, "kept": list(kept), "logs": list(logs)})
    finally:
        runner.time = keep
    return {**case, "after": out}


def num(v):
    """A float JSON cannot hold (infinity, not a number) as its text."""
    return str(v) if isinstance(v, float) and v != v or v in (float("inf"), float("-inf")) else v


def call(fn, *args):
    try:
        return {"ok": num(fn(*args))}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        return {"error": type(exc).__name__}


def message(name, mid):
    if name == "raise":
        return SimpleNamespace(id=mid)   # no .file: Python's except
    return SimpleNamespace(id=mid, file=SimpleNamespace(name=name))


def build() -> str:
    out = {
        "modes": [{"job_type": t, "detail": d, **call(runner.resolve_job_mode, t, d)} for t, d in MODES],
        "mode_names": {k: v[0] for k, v in runner.MODES.items()},
        "video_extensions": sorted(tmm.VIDEO_EXTENSIONS),
        "console": [console_case(c) for c in CONSOLE],
        "human": [{"value": num(v), **call(tmm.human_size, v)} for v in HUMAN],
        "names": [{"name": n, "id": i, **call(tmm.safe_video_name, message(n, i))} for n, i in NAMES],
        "thumbs": [{"name": n, **({"ok": sorted(r["ok"])} if "ok" in r else r)} for n in THUMBS for r in [call(tmm.source_thumbnail_filename_candidates, n)]],
        "times": [{"value": v, **call(tmm._ffmpeg_time_seconds, v)} for v in TIMES],
    }
    return json.dumps(out, indent=1, sort_keys=True, ensure_ascii=False, allow_nan=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_media_manager_console_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
