"""Record the thumbnail engine's image checks and FFmpeg runner (`media_manager/mm_thumbnail_engine.py`: `_validate_snapshot_jpeg`,
`_count_distinct_jpegs`, `_snapshot_frame_diversity`, `_run_snapshot_ffmpeg`) for `ax_telegram::snapshot_tools`.

The images are the committed files in `crates/ax-telegram/tests/fixtures/snapshot_jpegs` (fixed bytes, so that Pillow's version
does not change them); each folder case copies some of them in as frames. The runner runs real `sh` commands, with and without a
watchdog.

`crates/ax-telegram/tests/snapshot_tools.rs` replays them.

    python tools/parity/gen_snapshot_tools_vectors.py            # rewrite the cases
    python tools/parity/gen_snapshot_tools_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import json
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "snapshot_tools_cases.json"
FIXTURES = ROOT / "crates" / "ax-telegram" / "tests" / "fixtures" / "snapshot_jpegs"

from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

FOLDERS = [
    {"label": "one picture twice", "frames": ["red.jpg", "red_copy.jpg"]},
    {"label": "re-encoded", "frames": ["red.jpg", "red_q50.jpg"]},
    {"label": "all different", "frames": ["red.jpg", "blue.jpg", "gradient.jpg", "gray.jpg", "olive.jpg", "stripes.png"]},
    {"label": "the same picture larger", "frames": ["gradient.jpg", "gradient_big.jpg"]},
    {"label": "an unreadable frame", "frames": ["red.jpg", "text.jpg", "blue.jpg"]},
    {"label": "a truncated frame", "frames": ["red.jpg", "olive_cut_half.jpg"]},
    {"label": "only unreadable", "frames": ["zeros.jpg", "tiny.jpg"]},
    {"label": "other names ignored", "frames": ["red.jpg"], "others": {"other.jpg": "blue.jpg", "frame_02.png": "blue.jpg", "Frame_03.jpg": "blue.jpg",
                                                                       "frame_.jpg": "gray.jpg"}},
    {"label": "empty", "frames": []},
    {"label": "missing", "missing": True},
    {"label": "a broken png frame", "frames": ["red.jpg", "stripes_bad_crc.png"]},
]

RUNS = [
    {"label": "success", "cmd": ["sh", "-c", "printf out; printf err >&2"], "timeout": 5},
    {"label": "an exit code", "cmd": ["sh", "-c", "printf boom >&2; exit 3"], "timeout": 5},
    {"label": "a signal", "cmd": ["sh", "-c", "kill -TERM $$"], "timeout": 5},
    {"label": "a large output", "cmd": ["sh", "-c", "head -c 300000 /dev/zero; head -c 200000 /dev/zero >&2"], "timeout": 5},
    {"label": "a timeout", "cmd": ["sh", "-c", "sleep 5"], "timeout": 1},
    {"label": "no such program", "cmd": ["/nonexistent/ffmpeg", "-y"], "timeout": 5},
    {"label": "watchdog, success", "cmd": ["sh", "-c", "printf ok"], "timeout": 5, "control": "never"},
    {"label": "watchdog, an exit code", "cmd": ["sh", "-c", "exit 7"], "timeout": 5, "control": "never"},
    {"label": "watchdog, cancelled", "cmd": ["sh", "-c", "sleep 5"], "timeout": 5, "control": "always"},
    {"label": "watchdog, cancelled later", "cmd": ["sh", "-c", "sleep 5"], "timeout": 5, "control": 3},
    {"label": "watchdog, a timeout", "cmd": ["sh", "-c", "sleep 5"], "timeout": 1, "control": "never"},
    {"label": "watchdog, no such program", "cmd": ["/nonexistent/ffmpeg"], "timeout": 5, "control": "never"},
]


def error(exc: BaseException) -> dict:
    return {"error": type(exc).__name__, "text": str(exc)}


def validate(name: str) -> dict:
    with tempfile.TemporaryDirectory(prefix="ax-validate-") as tmp:
        path = Path(tmp) / "frame.jpg"
        if name != "(missing)":
            shutil.copyfile(FIXTURES / name, path)
        try:
            t._validate_snapshot_jpeg(path)
            got = {"ok": True}
        except Exception as exc:  # noqa: BLE001 - every failure is recorded
            got = error(exc)
            got["text"] = got["text"].replace(str(path), "<path>")
    return {"name": name, **got}


def folder(case: dict) -> dict:
    with tempfile.TemporaryDirectory(prefix="ax-frames-") as tmp:
        base = Path(tmp) / "frames"
        if not case.get("missing"):
            base.mkdir()
            for i, name in enumerate(case.get("frames", [])):
                shutil.copyfile(FIXTURES / name, base / f"frame_{i + 1:02d}.jpg")
            for target, name in case.get("others", {}).items():
                shutil.copyfile(FIXTURES / name, base / target)
        return {**case, "distinct": t._count_distinct_jpegs(base), "diversity": list(t._snapshot_frame_diversity(base))}


def run(case: dict) -> dict:
    control = None
    if "control" in case:
        calls = {"n": 0}
        mode = case["control"]

        def is_set():
            calls["n"] += 1
            return mode == "always" or (isinstance(mode, int) and calls["n"] >= mode)

        control = SimpleNamespace(cancelled=SimpleNamespace(is_set=is_set))
    try:
        proc = t._run_snapshot_ffmpeg(case["cmd"], timeout=case["timeout"], control=control)
        got = {"code": proc.returncode, "stdout_len": len(proc.stdout), "stdout": proc.stdout[:64].decode("latin-1"),
               "stderr_len": len(proc.stderr), "stderr": proc.stderr[:64].decode("latin-1")}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        got = error(exc)
    return {**case, **got}


def build() -> str:
    names = sorted(p.name for p in FIXTURES.iterdir()) + ["(missing)"]
    data = {"validate": [validate(n) for n in names], "folders": [folder(c) for c in FOLDERS], "runs": [run(c) for c in RUNS]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_snapshot_tools_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
