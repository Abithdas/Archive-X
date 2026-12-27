"""Record the thumbnail engine's snapshot run (`media_manager/mm_thumbnail_engine.py`: `_ffmpeg_snapshot_frames_file`) for
`ax_telegram::snapshot_frames`.

Each case runs Python's function in a fresh folder with stand-ins for what it asks of the app: FFmpeg and FFprobe (found or not; each
capture writes a frame, fails, writes nothing or runs out of time, as the case says for that frame and try), the range bridge, the JPEG
checks (a frame is good unless it says `BAD`; frames are told apart by their bytes), the poster and progress callbacks, the watchdog's
`check` and `cancelled`, and the log. It records the commands run, the lines logged and printed, the callbacks' calls, the files left
and the answer. One worker, so that the captures finish in order.

`crates/ax-telegram/tests/snapshot_frames.rs` replays them.

    python tools/parity/gen_snapshot_frames_vectors.py            # rewrite the cases
    python tools/parity/gen_snapshot_frames_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import builtins
import json
import subprocess
import sys
import tempfile
import threading
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "snapshot_frames_cases.json"

from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

URL = "http://127.0.0.1:5555/video"
MP4 = {"duration": 72.0, "width": 1920, "height": 1080, "start_time": 0.0}
PROBE = {"streams": [{"codec_type": "video", "codec_name": "h264", "width": 1280, "height": 720, "avg_frame_rate": "25/1", "duration": "50"}],
         "format": {"format_name": "matroska,webm"}}


def probe_with(fmt: str, **video) -> dict:
    return {"streams": [{**PROBE["streams"][0], **video}], "format": {"format_name": fmt}}


CASES = [
    {"label": "mp4, all frames", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True},
    {"label": "mp4, frames next to the output", "name": "Movie.mp4", "metadata": MP4},
    {"label": "mp4 in capitals, name spaced", "name": "  CLIP.MP4  ", "metadata": MP4, "frames_dir": True},
    {"label": "mkv, exact times", "name": "Movie.mkv", "metadata": MP4, "frames_dir": True},
    {"label": "no metadata, probed", "name": "Movie.mkv", "probe": PROBE, "frames_dir": True},
    {"label": "metadata without start time, probed", "name": "Movie.mp4", "metadata": {"duration": 9, "width": 10, "height": 10},
     "probe": probe_with("mov,mp4,m4a,3gp,3g2,mj2"), "frames_dir": True},
    {"label": "metadata incomplete, probed", "name": "x.webm", "metadata": {"duration": 0, "width": 640, "height": 0, "start_time": 0},
     "probe": PROBE, "frames_dir": True},
    {"label": "metadata of no length, probed", "name": "x.mp4", "metadata": {"duration": 0, "width": 640, "height": 360, "start_time": 0},
     "probe": PROBE, "frames_dir": True},
    {"label": "metadata of no height, probed", "name": "x.mp4", "metadata": {"duration": 5, "width": 640, "height": 0, "start_time": 0},
     "probe": PROBE, "frames_dir": True},
    {"label": "no metadata, probe fails", "name": "Movie.mkv", "probe_run": [1, "", "probe broke\n"], "frames_dir": True},
    {"label": "no metadata, probe times out", "name": "Movie.mkv", "probe_run": "timeout", "frames_dir": True},
    {"label": "no ffmpeg", "name": "Movie.mp4", "metadata": MP4, "no_ffmpeg": True},
    {"label": "no ffprobe, metadata incomplete", "name": "Movie.mp4", "no_ffprobe": True},
    {"label": "no ffprobe, metadata supplied", "name": "Movie.mp4", "metadata": MP4, "no_ffprobe": True, "frames_dir": True},
    {"label": "metadata of the wrong kind", "name": "Movie.mp4", "metadata": {"duration": "abc", "width": 1, "height": 1}},
    {"label": "metadata width not a number", "name": "Movie.mp4", "metadata": {"duration": 5, "width": "wide", "height": 1}},
    {"label": "metadata fps not a number", "name": "Movie.mp4", "metadata": {**MP4, "fps": "fast"}},
    {"label": "metadata text numbers", "name": "Movie.mp4", "metadata": {**MP4, "duration": "36", "width": "640", "height": 360.7}, "frames_dir": True},
    {"label": "no suffix, telegram's name", "name": "My video", "telegram_name": " clip.MOV ", "probe": PROBE, "frames_dir": True},
    {"label": "no suffix, no telegram name, probe mp4", "name": "My video", "probe": probe_with("mov,mp4,m4a"), "frames_dir": True},
    {"label": "no suffix, telegram name without one", "name": "", "telegram_name": "clip", "probe": PROBE, "frames_dir": True},
    {"label": "mpegts by name", "name": "Show.ts", "metadata": MP4, "frames_dir": True},
    {"label": "mpegts by probe", "name": "Show", "probe": probe_with("mpegts"), "frames_dir": True},
    {"label": "mpegts among formats, spaced", "name": "Show", "probe": probe_with("matroska, mpegts "), "frames_dir": True},
    {"label": "3gp by probe", "name": "Show", "probe": probe_with("3gp"), "frames_dir": True},
    {"label": "mj2 by probe", "name": "Show", "probe": probe_with("avi,mj2"), "frames_dir": True},
    {"label": "mpegts, seven seconds", "name": "a.m2t", "metadata": {**MP4, "duration": 7}, "frames_dir": True},
    {"label": "mpegts m2ts, short video", "name": "a.m2ts", "metadata": {**MP4, "duration": 0.05}, "frames_dir": True},
    {"label": "mpegts, long video", "name": "a.mts", "metadata": {**MP4, "duration": 360000}, "frames_dir": True},
    {"label": "mpegts fails", "name": "Show.ts", "metadata": MP4, "frames_dir": True, "sequential": [2, "ts broke"]},
    {"label": "mpegts fails silently", "name": "Show.ts", "metadata": MP4, "frames_dir": True, "sequential": [3, ""]},
    {"label": "mpegts times out", "name": "Show.ts", "metadata": MP4, "frames_dir": True, "sequential": "timeout"},
    {"label": "mpegts, a frame broken", "name": "Show.ts", "metadata": MP4, "frames_dir": True, "sequential_bad": 7},
    {"label": "mpegts, poster refuses", "name": "Show.ts", "metadata": MP4, "frames_dir": True, "poster": ["raise"]},
    {"label": "mpegts, with callbacks", "name": "Show.ts", "metadata": MP4, "frames_dir": True, "poster": [True], "progress": True},
    {"label": "first try fails, retry good", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "frames": {"5": ["fail", "ok"]}},
    {"label": "fast capture leaves no file", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "frames": {"0": ["nofile", "ok"]}},
    {"label": "fast capture times out", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "frames": {"9": ["timeout", "ok"]}},
    {"label": "bad jpeg then good", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "frames": {"3": ["bad", "ok"]}},
    {"label": "one frame lost", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "frames": {"12": ["timeout", "fail"]}},
    {"label": "exact capture times out, then good", "name": "Movie.mkv", "metadata": MP4, "frames_dir": True, "frames": {"12": ["timeout", "ok"]}},
    {"label": "two frames lost", "name": "Movie.mkv", "metadata": MP4, "frames_dir": True,
     "frames": {"20": ["fail", "fail"], "35": ["bad", "bad"]}},
    {"label": "first four lost", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True,
     "frames": {"0": ["fail", "fail"], "1": ["timeout", "fail"], "2": ["nofile", "nofile"], "3": ["bad", "fail"]}},
    {"label": "first three lost", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True,
     "frames": {"0": ["fail", "fail"], "1": ["fail", "fail"], "2": ["fail", "fail"]}},
    {"label": "four lost later", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True,
     "frames": {str(i): ["fail", "fail"] for i in range(4, 8)}},
    {"label": "a long error", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "frames": {"7": ["fail:" + "word  \n" * 80, "fail:x"]}},
    {"label": "an empty error", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "frames": {"7": ["fail:", "fail:"]}},
    {"label": "all frames alike", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "colors": 1},
    {"label": "four kinds of frame", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "colors": 4},
    {"label": "three kinds of frame", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "colors": 3},
    {"label": "watchdog stops at frame 6", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "cancel_at": 6},
    {"label": "watchdog stops a run", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "frames": {"2": ["watchdog"]}},
    {"label": "cancelled after a failure", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "frames": {"2": ["fail+cancel"]}},
    {"label": "cancelled after a retry", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "frames": {"2": ["fail", "fail+cancel"]}},
    {"label": "poster taken first", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "poster": [True]},
    {"label": "poster refused, then taken", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "poster": [False, None]},
    {"label": "poster raises, then taken", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "poster": ["raise", True],
     "frames": {"0": ["fail", "fail"]}},
    {"label": "progress raises", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "progress": "raise"},
    {"label": "progress counted", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "progress": True, "frames": {"1": ["fail", "fail"]}},
    {"label": "output is the middle frame", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "output_middle": True},
    {"label": "old frames cleared", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "old": ["frame_99.jpg", "frame_01.jpg", "notes.txt", "frame_keep.png"]},
    {"label": "quality 89, width 320", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "quality": 89, "width": 320},
    {"label": "quality 0, width wider than video", "name": "Movie.mkv", "metadata": MP4, "frames_dir": True, "quality": 0, "width": 5000},
    {"label": "quality 94", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "quality": 94},
    {"label": "quality 90", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "quality": 90},
    {"label": "quality text", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "quality": "93"},
    {"label": "quality 300", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "quality": 300},
    {"label": "quality 10", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "quality": 10},
    {"label": "quality not a number", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "quality": "best"},
    {"label": "workers 0", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "workers": 0},
    {"label": "workers negative", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "workers": -3},
    {"label": "workers not a number", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "workers": "many"},
    {"label": "bridge refuses", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "bridge_fault": True},
    {"label": "nested output folder", "name": "Movie.mp4", "metadata": MP4, "frames_dir": True, "output": "deep/er/thumb.jpg"},
]


def jpeg_bytes(color: int) -> bytes:
    return b"JPEG" + bytes([color % 256, color // 256]) + bytes(300)


class Recorder:
    def __init__(self, base: Path, case: dict):
        self.base, self.case = base, case
        self.runs, self.events = [], []
        self.attempts = {}
        self.cancelled = threading.Event()
        self.checks = 0

    def norm(self, text) -> str:
        return str(text).replace(str(self.base), "<tmp>")

    def check(self):
        self.checks += 1
        if self.case.get("cancel_at") is not None and self.checks > self.case["cancel_at"]:
            self.cancelled.set()
            raise RuntimeError("Snapshot watchdog: no progress")

    def run_ffmpeg(self, cmd, *, timeout=45, control=None):
        cmd = [str(c) for c in cmd]
        self.runs.append([[self.norm(c) for c in cmd], timeout])
        frames = Path(cmd[-1])
        if "%02d" in cmd[-1]:
            seq = self.case.get("sequential")
            if seq == "timeout":
                raise subprocess.TimeoutExpired(cmd, timeout)
            if seq:
                return SimpleNamespace(returncode=seq[0], stdout=b"", stderr=seq[1].encode())
            for i in range(36):
                Path(cmd[-1].replace("%02d", f"{i + 1:02d}")).write_bytes(b"BAD" if self.case.get("sequential_bad") == i else jpeg_bytes(i))
            return SimpleNamespace(returncode=0, stdout=b"", stderr=b"")
        idx = int(frames.stem.split("_")[1]) - 1
        attempt = self.attempts.get(idx, 0)
        self.attempts[idx] = attempt + 1
        plan = self.case.get("frames", {}).get(str(idx), [])
        action = plan[attempt] if attempt < len(plan) else "ok"
        if action == "timeout":
            raise subprocess.TimeoutExpired(cmd, timeout)
        if action == "watchdog":
            self.cancelled.set()
            raise RuntimeError("Snapshot FFmpeg stopped by the per-video watchdog")
        if action.startswith("fail"):
            if action.endswith("+cancel"):
                self.cancelled.set()
            text = action.split(":", 1)[1] if ":" in action else "decode error\n"
            return SimpleNamespace(returncode=1, stdout=b"", stderr=text.encode())
        if action == "nofile":
            return SimpleNamespace(returncode=0, stdout=b"", stderr=b"")
        colors = self.case.get("colors")
        frames.write_bytes(b"BAD" if action == "bad" else jpeg_bytes(idx % colors if colors else idx))
        return SimpleNamespace(returncode=0, stdout=b"", stderr=b"")


def validate(path):
    p = Path(path)
    if not p.is_file() or p.stat().st_size < 256:
        raise RuntimeError("snapshot JPEG is missing or too small")
    if p.read_bytes().startswith(b"BAD"):
        raise ValueError("broken JPEG")


def distinct(frames_dir):
    return len({p.read_bytes() for p in sorted(Path(frames_dir).glob("frame_*.jpg"))})


class FakeImage:
    def __init__(self, path):
        self.data = Path(path).read_bytes()

    def __enter__(self):
        return self

    def __exit__(self, *a):
        return False

    def convert(self, mode):
        return self

    def copy(self):
        return self


def run_case(case: dict, base: Path) -> dict:
    rec = Recorder(base, case)
    out_dir = base / "out"
    frames_dir = base / "frames"
    out_dir.mkdir()
    if case.get("old"):
        frames_dir.mkdir()
        for name in case["old"]:
            (frames_dir / name).write_bytes(b"old")
    output = frames_dir / "frame_19.jpg" if case.get("output_middle") else out_dir / case.get("output", "thumb.jpg")
    posters = list(case.get("poster", []))

    def poster_cb(image):
        frame = int.from_bytes(image.data[4:6], "little") if image.data.startswith(b"JPEG") else -1
        answer = posters.pop(0) if posters else True
        rec.events.append(["poster", frame])
        if answer == "raise":
            raise ValueError("poster window closed: " + "x" * 300)
        return answer

    def progress_cb(done, total):
        rec.events.append(["progress", done, total])
        if case.get("progress") == "raise":
            raise RuntimeError("progress gone")

    def probe_run(cmd, **kw):
        rec.runs.append([[rec.norm(c) for c in cmd], kw.get("timeout")])
        spec = case.get("probe_run")
        if spec == "timeout":
            raise subprocess.TimeoutExpired(cmd, kw.get("timeout"))
        if spec:
            return SimpleNamespace(returncode=spec[0], stdout=spec[1].encode(), stderr=spec[2].encode())
        return SimpleNamespace(returncode=0, stdout=json.dumps(case.get("probe", PROBE)).encode(), stderr=b"")

    class Server:
        def shutdown(self):
            rec.events.append(["stop"])

        def server_close(self):
            pass

    def start(source, **kw):
        rec.events.append(["start", kw.get("max_response")])
        if case.get("bridge_fault"):
            raise OSError("address in use")
        return Server(), None, URL

    class Log:
        def info(self, fmt, *args):
            rec.events.append(["log", rec.norm(fmt % args)])

    source = SimpleNamespace(message=SimpleNamespace(file=SimpleNamespace(name=case.get("telegram_name"))))
    control = SimpleNamespace(check=rec.check, cancelled=rec.cancelled)
    import PIL.Image as PILImage
    keep = (t.find_app_ffmpeg, t.find_app_ffprobe, t.start_temp_http_server, t.subprocess, t._run_snapshot_ffmpeg, t._validate_snapshot_jpeg,
            t._count_distinct_jpegs, t._LOG, builtins.print, PILImage.open)
    t.find_app_ffmpeg = lambda: None if case.get("no_ffmpeg") else "ffmpeg-bin"
    t.find_app_ffprobe = lambda: rec.events.append(["find_ffprobe"]) or (None if case.get("no_ffprobe") else "ffprobe-bin")
    t.start_temp_http_server = start
    t.subprocess = SimpleNamespace(PIPE=subprocess.PIPE, run=probe_run, TimeoutExpired=subprocess.TimeoutExpired)
    t._run_snapshot_ffmpeg = rec.run_ffmpeg
    t._validate_snapshot_jpeg = validate
    t._count_distinct_jpegs = distinct
    t._LOG = Log()
    builtins.print = lambda *a, **k: rec.events.append(["print", rec.norm(" ".join(str(x) for x in a))])
    PILImage.open = FakeImage
    metadata = json.loads(json.dumps(case["metadata"])) if "metadata" in case else None
    try:
        answer = t._ffmpeg_snapshot_frames_file(
            source, case["name"], output, frames_dir=frames_dir if case.get("frames_dir") else None, metadata=metadata,
            worker_count=case.get("workers", 1), progress_callback=progress_cb if case.get("progress") else None,
            frame_width=case.get("width"), frame_quality=case.get("quality", 95), control=control,
            poster_callback=poster_cb if "poster" in case else None)
        result = {"ok": rec.norm(answer)}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": type(exc).__name__, "text": rec.norm(exc)}
    finally:
        (t.find_app_ffmpeg, t.find_app_ffprobe, t.start_temp_http_server, t.subprocess, t._run_snapshot_ffmpeg, t._validate_snapshot_jpeg,
         t._count_distinct_jpegs, t._LOG, builtins.print, PILImage.open) = keep
    files = sorted([rec.norm(p), p.read_bytes()[:6].hex()] for p in base.rglob("*") if p.is_file())
    return {**case, "runs": rec.runs, "events": rec.events, "files": files, "metadata_after": metadata, **result}


def build() -> str:
    cases = []
    for case in CASES:
        with tempfile.TemporaryDirectory(prefix="ax-snapshots-") as tmp:
            cases.append(run_case(case, Path(tmp)))
    return json.dumps({"url": URL, "cases": cases}, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_snapshot_frames_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
