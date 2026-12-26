"""Record the thumbnail engine's FFmpeg side (`media_manager/mm_thumbnail_engine.py`: `_ffprobe_remote_video_metadata`,
`_ffmpeg_capture_exact_target_file`, `_ffmpeg_capture_target_file`, `_ffmpeg_single_still`, `delete_messages`) for
`ax_telegram::thumbnail_capture`.

FFprobe and FFmpeg are stand-ins that answer each case's exit code, output and error text (or run out of time); the cases record the
command run and the answer. `delete_messages` runs against a stand-in client whose deletes fail as each case says (a FloodWait by its
seconds or by its text, any other error), recording the lines printed and the waits.

`crates/ax-telegram/tests/thumbnail_capture.rs` replays them.

    python tools/parity/gen_thumbnail_capture_vectors.py            # rewrite the cases
    python tools/parity/gen_thumbnail_capture_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import io
import json
import subprocess
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "thumbnail_capture_cases.json"

from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

URL = "http://127.0.0.1:5555/video"
V = {"codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080, "avg_frame_rate": "30000/1001", "duration": "61.5",
     "start_time": "0.033"}
F = {"format_name": " MOV,MP4,M4A ", "duration": "62.0", "start_time": "1.5"}


def j(v) -> bytes:
    return json.dumps(v).encode()


PROBES = [
    (0, j({"streams": [V], "format": F}), b""), (1, b"", b"  bad input  \n"), (2, b"", b""), (1, b"", "é".encode() * 700),
    (1, b"", b"\xff\xfe broken"), (1, b"", b"abc" + "é".encode() * 1199),
    (0, j({"streams": [{**V, "width": True}]}), b""), (0, b"", b""), (0, b"not json", b""), (0, b"[1]", b""), (0, b"null", b""), (0, b"5", b""),
    (0, j({"streams": [{"codec_type": "audio"}, V]}), b""), (0, j({"streams": [V, {**V, "width": 1}]}), b""),
    (0, j({"streams": [{**V, "duration": None}], "format": F}), b""), (0, j({"streams": [{**V, "duration": "x"}], "format": F}), b""),
    (0, j({"streams": [{**V, "duration": None}]}), b""), (0, j({"streams": [{**V, "duration": None}], "format": "text"}), b""),
    (0, j({"streams": [V], "format": "text"}), b""), (0, j({"streams": [V], "format": []}), b""), (0, j({"streams": [V], "format": None}), b""),
    (0, j({"streams": [{**V, "width": 0}]}), b""), (0, j({"streams": [{**V, "height": -5}]}), b""), (0, j({"streams": [{**V, "width": "wide"}]}), b""),
    (0, j({"streams": [{**V, "width": [1]}]}), b""), (0, j({"streams": [{**V, "width": "1280", "height": 720.9}]}), b""),
    (0, j({"streams": [{**V, "avg_frame_rate": None, "r_frame_rate": "25/1"}]}), b""), (0, j({"streams": [{**V, "avg_frame_rate": "0/0"}]}), b""),
    (0, j({"streams": [{**V, "avg_frame_rate": "24"}]}), b""), (0, j({"streams": [{**V, "avg_frame_rate": "a/b"}]}), b""),
    (0, j({"streams": [{**V, "avg_frame_rate": "30/"}]}), b""), (0, j({"streams": [{**V, "avg_frame_rate": "/2"}]}), b""),
    (0, j({"streams": [{**V, "avg_frame_rate": "1/2/3"}]}), b""), (0, j({"streams": [{**V, "avg_frame_rate": 30}]}), b""),
    (0, j({"streams": [{**V, "avg_frame_rate": "x"}]}), b""), (0, j({"streams": [{**V, "codec_name": None}]}), b""),
    (0, j({"streams": [{**V, "codec_name": 7}]}), b""), (0, j({"streams": [{**V, "start_time": "y"}]}), b""),
    (0, j({"streams": [{**V, "start_time": None}], "format": {"start_time": "2"}}), b""), (0, j({"streams": [V], "format": {"format_name": 5}}), b""),
    (0, j({"streams": [V], "format": {"format_name": "İ"}}), b""), (0, j({"streams": "abc"}), b""), (0, j({"streams": {"a": 1}}), b""),
    (0, j({"streams": 5}), b""), (0, j({"streams": [5, V]}), b""), (0, j({"streams": None}), b""), (0, j({"streams": [{"codec_type": "video"}]}), b""),
    (0, j({"streams": [{**V, "duration": "nan"}]}), b""), (0, j({"streams": [{**V, "duration": "inf"}]}), b""), (0, j({"streams": [{**V, "duration": "-1"}]}), b""),
    (0, j({"streams": [{**V, "duration": [1]}], "format": F}), b""),
]

CAPTURES = [
    {"target": 12.3456, "tw": 960, "th": 540}, {"target": -3, "tw": 320, "th": 180, "quality": 94}, {"target": 3.9999, "tw": 1, "th": 1, "quality": 89},
    {"target": 100, "tw": 640, "th": 360, "qscale": "7"}, {"target": 0.0005, "tw": 10, "th": 20, "quality": 90, "seek_timestamp": True},
    {"target": 7, "tw": 10, "th": 20, "input_format": "mpegts"}, {"target": 7, "tw": 10, "th": 20, "input_format": "", "seek_timestamp": True},
    {"target": 7, "tw": 10, "th": 20, "code": 1, "stderr": b"decode error\n"}, {"target": 7, "tw": 10, "th": 20, "code": 3, "stderr": b""},
    {"target": 7, "tw": 10, "th": 20, "timeout": True}, {"target": 7, "tw": 10, "th": 20, "nofile": True}, {"target": 4.5, "tw": 10, "th": 20, "empty": True},
    {"target": 1e6, "tw": 3840, "th": 2160, "quality": 100}, {"target": 5.0, "tw": 2, "th": 2, "qscale": ""},
]

STILLS = [{"target": None, "duration": 100}, {"target": None, "duration": 0}, {"target": 12.5, "duration": 100}, {"target": -4, "duration": 10},
          {"target": None, "duration": -5}, {"target": 0, "duration": 0}, {"target": None, "duration": 0.001},
          {"target": None, "duration": 50, "code": 1, "stderr": b"no frame\n"}, {"target": None, "duration": 50, "code": 1, "stderr": b""},
          {"target": None, "duration": 50, "small": True}, {"target": None, "duration": 50, "size": 255}, {"target": None, "duration": 50, "timeout": True}]

DELETES = [[], ["seconds:5"], ["seconds:5", "text:FLOOD_WAIT_7"], ["text:A wait of 3 seconds is required"], ["text:flood_premium_wait 9"],
           ["text:nothing here"], ["seconds:1", "text:boom"], ["text:FLOOD_WAIT_0"], ["seconds:0"]]


class Proc(SimpleNamespace):
    pass


def jpeg(size: int) -> bytes:
    from PIL import Image
    buf = io.BytesIO()
    Image.new("RGB", (64, 36), (120, 30, 200)).save(buf, "JPEG", quality=95)
    data = buf.getvalue()
    return data if size >= len(data) else data[:size]


def num(v):
    """NaN and infinity as texts (JSON has neither)."""
    if isinstance(v, float) and (v != v or v in (float("inf"), float("-inf"))):
        return str(v)
    if isinstance(v, dict):
        return {k: num(x) for k, x in v.items()}
    return v


def probe_case(code, stdout, stderr) -> dict:
    seen = []
    keep = t.subprocess
    t.subprocess = SimpleNamespace(PIPE=subprocess.PIPE, run=lambda cmd, **kw: seen.append([cmd, kw.get("timeout")]) or Proc(returncode=code, stdout=stdout, stderr=stderr))
    try:
        out = {"ok": num(t._ffprobe_remote_video_metadata("ffprobe-bin", URL))}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        out = {"error": type(exc).__name__, "text": str(exc)}
    finally:
        t.subprocess = keep
    return {"code": code, "stdout": stdout.hex(), "stderr": stderr.hex(), "calls": seen, **out}


def capture_case(case: dict, fast: bool, base: Path) -> dict:
    out_path = base / ("fast.jpg" if fast else "exact.jpg")
    out_path.unlink(missing_ok=True)
    seen = []

    def run(cmd, *, timeout=45, control=None):
        seen.append([[str(c) for c in cmd], timeout])
        if case.get("timeout"):
            raise subprocess.TimeoutExpired(cmd, timeout)
        if not case.get("nofile"):
            out_path.write_bytes(b"" if case.get("empty") else b"jpeg")
        return Proc(returncode=case.get("code", 0), stdout=b"", stderr=case.get("stderr", b""))

    keep = t._run_snapshot_ffmpeg
    t._run_snapshot_ffmpeg = run
    kw = {k: case[k] for k in ("quality", "qscale") if k in case}
    if not fast:
        kw.update({k: case[k] for k in ("seek_timestamp", "input_format") if k in case})
    try:
        fn = t._ffmpeg_capture_target_file if fast else t._ffmpeg_capture_exact_target_file
        answer = fn("ffmpeg-bin", URL, case["target"], case["tw"], case["th"], out_path, **kw)
        result = {"ok": None if answer is None else "<output>"}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": type(exc).__name__, "text": str(exc).replace(str(out_path), "<output>")}
    finally:
        t._run_snapshot_ffmpeg = keep
    calls = [[[c.replace(str(out_path), "<output>") for c in cmd], timeout] for cmd, timeout in seen]
    return {**{k: (v.hex() if isinstance(v, bytes) else v) for k, v in case.items()}, "fast": fast, "calls": calls, **result}


def still_case(case: dict, base: Path) -> dict:
    out_path = base / "still" / "s.jpg"
    if out_path.exists():
        out_path.unlink()
    seen = []

    def run(cmd, **kw):
        seen.append([[str(c) for c in cmd], kw.get("timeout")])
        if case.get("timeout"):
            raise subprocess.TimeoutExpired(cmd, kw.get("timeout"))
        if case.get("code", 0) == 0:
            out_path.write_bytes(jpeg(case.get("size", 100 if case.get("small") else 100000)))
        return Proc(returncode=case.get("code", 0), stdout=b"", stderr=case.get("stderr", b""))

    keep = (t.find_app_ffmpeg, t.find_app_ffprobe, t.start_temp_http_server, t.subprocess)
    t.find_app_ffmpeg, t.find_app_ffprobe = (lambda: "ffmpeg-bin"), (lambda: None)
    t.start_temp_http_server = lambda source, **kw: (None, None, URL)
    t.subprocess = SimpleNamespace(PIPE=subprocess.PIPE, run=run)
    try:
        t._ffmpeg_single_still(object(), "v.mp4", out_path, target_seconds=case["target"], metadata={"duration": case["duration"]})
        result = {"ok": "<output>"}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": type(exc).__name__, "text": str(exc).replace(str(out_path), "<output>")}
    finally:
        t.find_app_ffmpeg, t.find_app_ffprobe, t.start_temp_http_server, t.subprocess = keep
    calls = [[[c.replace(str(out_path), "<output>") for c in cmd], timeout] for cmd, timeout in seen]
    return {**{k: (v.hex() if isinstance(v, bytes) else v) for k, v in case.items()}, "calls": calls, **result}


class Fault(Exception):
    def __init__(self, spec: str):
        kind, _, value = spec.partition(":")
        super().__init__(value if kind == "text" else "A wait is required")
        if kind == "seconds":
            self.seconds = int(value)


def delete_case(faults: list) -> dict:
    events = []

    class Client:
        async def delete_messages(self, entity, ids):
            events.append(["delete", list(ids)])
            tries = sum(1 for e in events if e[0] == "delete")
            if tries <= len(faults):
                raise Fault(faults[tries - 1])

    async def sleep(seconds):
        events.append(["sleep", seconds])

    keep_print, keep_sleep = builtins.print, t.asyncio.sleep
    builtins.print = lambda *a, **k: events.append(["print", " ".join(str(x) for x in a)])
    t.asyncio.sleep = sleep
    try:
        asyncio.run(t.delete_messages(Client(), "peer", [5, 6]))
        result = {"ok": None}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": type(exc).__name__, "text": str(exc)}
    finally:
        builtins.print, t.asyncio.sleep = keep_print, keep_sleep
    return {"faults": faults, "events": events, **result}


def build() -> str:
    with tempfile.TemporaryDirectory(prefix="ax-thumb-capture-") as tmp:
        base = Path(tmp)
        (base / "still").mkdir()
        out = {
            "url": URL,
            "probes": [probe_case(*p) for p in PROBES],
            "captures": [capture_case(c, fast, base) for c in CAPTURES for fast in (False, True)],
            "stills": [still_case(c, base) for c in STILLS],
            "deletes": [delete_case(f) for f in DELETES],
        }
    return json.dumps(out, indent=1, sort_keys=True, ensure_ascii=False, allow_nan=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_thumbnail_capture_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
