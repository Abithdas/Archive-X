"""Record the media manager's local conversion (`media_manager/telegram_media_manager.py`: `convert_to_streamable_mp4`,
`_run_ffmpeg_with_progress_sync`, `_ffprobe_local_sync`) for `ax_telegram::local_convert`.

FFmpeg and ffprobe are stand-in processes that print the case's lines, the internal engine is a stand-in that answers or fails as the
case says, and every call is recorded.

`crates/ax-telegram/tests/local_convert.rs` replays them.

    python tools/parity/gen_local_convert_vectors.py            # rewrite the cases
    python tools/parity/gen_local_convert_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import contextlib
import json
import subprocess
import sys
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "local_convert_cases.json"

from telegram_archive.core import child_processes, internal_media  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

missing = object()


@contextlib.contextmanager
def patched(obj, **values):
    keep = {k: obj.__dict__.get(k, missing) for k in values}
    for k, v in values.items():
        setattr(obj, k, v)
    try:
        yield
    finally:
        for k, v in keep.items():
            if v is missing:
                delattr(obj, k)
            else:
                setattr(obj, k, v)


def error(exc):
    return [type(exc).__name__, str(exc)]


# ----- the FFmpeg run -------------------------------------------------------------------------------------------------------------

def run_ffmpeg(case):
    calls = []

    class Proc:
        def __init__(self, cmd, **kw):
            calls.append(["popen", cmd])
            self.stdout = iter(line + "\n" for line in case["stdout"])
            self.stderr = iter(line + "\n" for line in case.get("stderr", []))

        def wait(self):
            return case.get("returncode", 0)

        def kill(self):
            calls.append(["kill"])

    @contextlib.contextmanager
    def tracked(proc, label, kind=None, job_id=None):
        calls.append(["tracked", label, kind])
        yield SimpleNamespace(set_progress=lambda f: calls.append(["set_progress", f]))

    class Track:
        def __init__(self, *a, **k):
            self.cm = tracked(*a, **k)

        def __enter__(self):
            return self.cm.__enter__()

        def __exit__(self, *a):
            return self.cm.__exit__(*a)

    on_progress = (lambda f: calls.append(["progress", f])) if case.get("on_progress", True) else None
    with patched(subprocess, Popen=Proc), patched(child_processes, tracked=Track):
        try:
            t._run_ffmpeg_with_progress_sync(case.get("cmd", ["ffmpeg", "-i", "in"]), case["duration"], case["label"], on_progress)
            result = {"ok": True}
        except BaseException as exc:  # noqa: BLE001
            result = {"error": error(exc)}
    return {**case, "calls": calls, "result": result}


FFMPEG = [
    {"label": "REMUX", "duration": 10.0, "stdout": ["frame=1", "out_time_us=1000000", "out_time_us=1050000", "out_time_ms=1100000",
                                                    "out_time=00:00:05.000000", "out_time=N/A", "out_time_us=20000000", "progress=continue",
                                                    "progress=end", "  out_time_us = 3", "bad line"]},
    {"label": "CONVERT", "duration": 0.0, "stdout": ["out_time_us=1000000", "progress=end"]},
    {"label": "CONVERT", "duration": 100.0, "on_progress": False, "stdout": ["out_time_us=1000000", "progress=end"]},
    {"label": "ADD AAC", "duration": 4.0, "stdout": ["out_time_us=40000", "out_time_us=80000", "out_time_us=120000", "out_time=0:0:1.5",
                                                      "out_time=01:00", "out_time_us=-5", "out_time_us=abc"]},
    {"label": "AUDIO CONVERT", "duration": 3.0, "stdout": ["out_time_us=1000000"], "returncode": 1,
     "stderr": ["one", "", "two  ", "three", "four", "five", "six", "seven"]},
    {"label": "REMUX", "duration": 3.0, "stdout": [], "returncode": 234, "stderr": []},
    {"label": "REMUX", "duration": 3.0, "stdout": [], "returncode": 1, "stderr": ["a", "b", "", "", "", "", ""]},
]


# ----- ffprobe --------------------------------------------------------------------------------------------------------------------

def probe_env(calls, case):
    probes = list(case.get("probes", []))

    def run(cmd, **kw):
        calls.append(["ffprobe", cmd])
        spec = probes.pop(0) if "probes" in case else case
        return SimpleNamespace(returncode=spec.get("returncode", 0), stdout=spec.get("out", ""), stderr=spec.get("err", ""))

    return patched(subprocess, run=run), patched(t, find_app_ffprobe=lambda: case.get("ffprobe", "/bin/ffprobe"))


def run_probe(case):
    calls = []
    a, b = probe_env(calls, case)
    with a, b:
        try:
            result = {"ok": t._ffprobe_local_sync(case.get("path", "/in/v.mkv"))}
        except BaseException as exc:  # noqa: BLE001
            result = {"error": error(exc)}
    if result.get("error", [None])[0] == "JSONDecodeError":
        result["error"][1] = ""
    return {**case, "calls": calls, "result": result}


def streams(*s, fmt=None):
    return json.dumps({"streams": list(s), "format": fmt or {}})


V264 = {"codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080, "avg_frame_rate": "30000/1001", "pix_fmt": "yuv420p", "duration": "9.5"}
AAC = {"codec_type": "audio", "codec_name": "aac"}
PROBES = [
    {"label": "a full probe", "out": streams(V264, AAC, fmt={"duration": "12.5", "format_name": "mov,mp4,m4a", "bit_rate": "123456.9"})},
    {"label": "the stream's duration", "out": streams(V264, fmt={"duration": "0"})},
    {"label": "a cover picture before the video", "out": streams({"codec_type": "video", "codec_name": "mjpeg", "disposition": {"attached_pic": 1}}, V264, AAC)},
    {"label": "nothing but a cover", "out": streams({"codec_type": "video", "codec_name": "png", "disposition": {"attached_pic": True}}, {"codec_type": "audio"})},
    {"label": "odd frame rates", "out": streams({**V264, "avg_frame_rate": "0/0"})},
    {"label": "a frame rate without a slash", "out": streams({**V264, "avg_frame_rate": "25"})},
    {"label": "a frame rate that is a number", "out": streams({**V264, "avg_frame_rate": 25})},
    {"label": "a frame rate with words", "out": streams({**V264, "avg_frame_rate": "x/2"})},
    {"label": "sizes as text", "out": streams({**V264, "width": " 640 ", "height": 480.9})},
    {"label": "a size that is not a number", "out": streams({**V264, "width": "wide"})},
    {"label": "a size that is a list", "out": streams({**V264, "width": [1]})},
    {"label": "true numbers", "out": streams({**V264, "width": "", "height": False}, fmt={"bit_rate": True, "duration": True})},
    {"label": "a size that is true", "out": streams({**V264, "width": True})},
    {"label": "a bit rate that is not a number", "out": streams(V264, fmt={"bit_rate": "N/A", "duration": "abc"})},
    {"label": "a bit rate of infinity", "out": streams(V264, fmt={"bit_rate": "inf"})},
    {"label": "a bit rate that is NaN", "out": streams(V264, fmt={"bit_rate": "nan"})},
    {"label": "numbers in the names", "out": streams({**V264, "codec_name": 7, "pix_fmt": None}, fmt={"format_name": 5})},
    {"label": "an empty answer", "out": ""},
    {"label": "no streams", "out": json.dumps({"streams": None, "format": None})},
    {"label": "an answer that is a list", "out": "[]"},
    {"label": "an answer that is not JSON", "out": "{oops"},
    {"label": "a stream that is not an object", "out": json.dumps({"streams": ["x"]})},
    {"label": "a failed probe", "returncode": 1, "err": "  " + "e" * 400 + "\n"},
    {"label": "a failed probe without words", "returncode": 3, "err": " \n"},
    {"label": "no ffprobe", "ffprobe": None},
]


# ----- the conversion -------------------------------------------------------------------------------------------------------------

def raise_(spec):
    raise (getattr(builtins, spec["class"], None) or type(spec["class"], (Exception,), {}))(spec["text"])


def run_convert(case):
    calls = []
    internal = list(case.get("internal", []))
    class Out:
        def __str__(self):
            return "/out/v.mp4"

        def exists(self):
            return case.get("size", 1) is not None

        def stat(self):
            return SimpleNamespace(st_size=case.get("size", 1))

    out = Out()

    def probe(path):
        calls.append(["probe_internal", str(path)])
        spec = internal.pop(0)
        if "error" in spec:
            raise_(spec["error"])
        return spec

    def transcode(i, o, preserve_video=False, on_progress=None):
        calls.append(["transcode", str(i), str(o), preserve_video])
        if "transcode" in case.get("faults", {}):
            raise_(case["faults"]["transcode"])

    async def run_ff(cmd, duration, label, on_progress=None):
        calls.append(["run_ffmpeg", cmd, duration, label])
        fails = case.get("faults", {}).get("ffmpeg")
        if fails and fails.get("label", label) == label:
            raise_(fails)

    finds = list(case.get("ffmpeg", ["/bin/ffmpeg"]))

    def find_ffmpeg():
        calls.append(["find_ffmpeg"])
        return finds.pop(0) if len(finds) > 1 else finds[0]

    a, b = probe_env(calls, case)
    with a, b, patched(internal_media, probe=probe, transcode=transcode), \
            patched(t, find_app_ffmpeg=find_ffmpeg, run_ffmpeg_with_progress=run_ff,
                    print=lambda *x, **k: calls.append(["print", " ".join(str(y) for y in x)])):
        try:
            result = {"ok": asyncio.run(t.convert_to_streamable_mp4("/in/v.mkv", out))}
        except BaseException as exc:  # noqa: BLE001
            result = {"error": error(exc)}
    return {**case, "calls": calls, "result": result}


GOOD = {"video_codec": "h264", "audio_codec": "aac", "format_name": "mp4", "duration": 5.0}
CONVERT = [
    {"label": "already streamable", "internal": [{"video_codec": "H264", "audio_codec": "AAC", "format_name": " MOV ", "duration": 12.5}, GOOD]},
    {"label": "keep the video, encode the audio", "internal": [{"video_codec": "hevc", "audio_codec": "opus", "format_name": "matroska", "duration": "7"}, GOOD]},
    {"label": "transcode everything", "internal": [{"video_codec": "vp9", "audio_codec": "opus", "format_name": "webm"}, GOOD]},
    {"label": "no video codec", "internal": [{"format_name": "avi"}, GOOD]},
    {"label": "supported video without audio", "internal": [{"video_codec": "avc1", "format_name": "mp4", "duration": 3}, GOOD]},
    {"label": "no audio and an odd video", "faults": {"transcode": {"class": "RuntimeError", "text": "no encoder"}},
     "internal": [{"video_codec": "mpeg4", "format_name": "avi", "duration": 3}, GOOD]},
    {"label": "an odd video with audio, transcode fails", "faults": {"transcode": {"class": "RuntimeError", "text": "no encoder"}},
     "internal": [{"video_codec": "mpeg4", "audio_codec": "mp3", "format_name": "avi"}, GOOD]},
    {"label": "keep the video, transcode fails", "faults": {"transcode": {"class": "OSError", "text": "disk"}},
     "internal": [{"video_codec": "h265", "audio_codec": "ac3", "format_name": "matroska"}, GOOD]},
    {"label": "the remux fails, then the fallback", "faults": {"ffmpeg": {"class": "RuntimeError", "text": "remux broke"}},
     "internal": [{"video_codec": "h264", "audio_codec": "mp4a", "format_name": "m4v"}, GOOD]},
    {"label": "no FFmpeg to remux", "ffmpeg": [None], "internal": [{"video_codec": "h264", "audio_codec": "aac", "format_name": "mp4"}, GOOD]},
    {"label": "no FFmpeg for the fallback", "ffmpeg": [None], "internal": [{"video_codec": "h264", "format_name": "mp4"}, GOOD]},
    {"label": "the internal probe fails, ffprobe answers",
     "internal": [{"error": {"class": "ImportError", "text": "no av"}}, {"error": {"class": "ImportError", "text": "no av"}}],
     "probes": [{"out": streams(V264, AAC, fmt={"format_name": "mp4", "duration": "8"})}, {"out": streams(V264, AAC, fmt={"format_name": "mov,mp4"})}]},
    {"label": "the internal probe fails without FFmpeg", "ffmpeg": [None], "internal": [{"error": {"class": "ImportError", "text": "no av"}}]},
    {"label": "the internal probe and ffprobe fail", "internal": [{"error": {"class": "ImportError", "text": "no av"}}],
     "probes": [{"returncode": 1, "err": "bad file"}]},
    {"label": "stopped while probing", "internal": [{"error": {"class": "KeyboardInterrupt", "text": ""}}]},
    {"label": "stopped while transcoding", "faults": {"transcode": {"class": "KeyboardInterrupt", "text": ""}},
     "internal": [{"video_codec": "vp9", "audio_codec": "opus", "format_name": "webm"}, GOOD]},
    {"label": "no output", "size": None, "internal": [{"video_codec": "vp9", "format_name": "webm"}, GOOD]},
    {"label": "an empty output", "size": 0, "internal": [{"video_codec": "vp9", "format_name": "webm"}, GOOD]},
    {"label": "the output's other keys", "internal": [{"video_codec": "vp9", "format_name": "webm"}, {"vcodec": "HEVC", "acodec": "mp4a", "format": "MP4,mov"}]},
    {"label": "the output's video is wrong", "internal": [{"video_codec": "vp9", "format_name": "webm"}, {"video_codec": "vp9", "audio_codec": "aac", "format_name": "mp4"}]},
    {"label": "the output has no video", "internal": [{"video_codec": "vp9", "format_name": "webm"}, {"audio_codec": "aac", "format_name": "mp4"}]},
    {"label": "the output's audio is wrong", "internal": [{"video_codec": "vp9", "format_name": "webm"}, {"video_codec": "h264", "audio_codec": "opus", "format_name": "mp4"}]},
    {"label": "the output has no audio", "internal": [{"video_codec": "vp9", "format_name": "webm"}, {"video_codec": "h264", "format_name": "mp4"}]},
    {"label": "the output is not MP4", "internal": [{"video_codec": "vp9", "format_name": "webm"}, {"video_codec": "h264", "audio_codec": "aac", "format_name": "mov"}]},
    {"label": "the output's probe fails, ffprobe answers", "internal": [{"video_codec": "vp9", "format_name": "webm"}, {"error": {"class": "ValueError", "text": "x"}}],
     "probes": [{"out": streams(V264, AAC, fmt={"format_name": "mp4"})}]},
    {"label": "the output's probe fails without ffprobe", "ffprobe": None,
     "internal": [{"video_codec": "vp9", "format_name": "webm"}, {"error": {"class": "ValueError", "text": "x"}}]},
]


def build() -> str:
    data = {"ffmpeg": [run_ffmpeg(c) for c in FFMPEG], "probe": [run_probe(c) for c in PROBES], "convert": [run_convert(c) for c in CONVERT]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_local_convert_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
