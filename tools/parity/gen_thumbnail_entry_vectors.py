"""Record the thumbnail engine's single still and per-message entry point (`media_manager/mm_thumbnail_engine.py`:
`_ffmpeg_single_still`, `create_thumbnail_for_message`; `mm_smart_router.thumbnail_name_for_video`) for
`ax_telegram::thumbnail_entry`.

The still runs Python's function in a fresh folder with stand-ins for the programs (FFprobe answers as the case says; FFmpeg writes
the output as large as the case says, fails, or times out), the range bridge and Pillow's check. The entry point runs Python's
coroutine with stand-ins for the range source, the direct MP4 run and the still, each answering or raising as the case says.

`crates/ax-telegram/tests/thumbnail_entry.rs` replays them.

    python tools/parity/gen_thumbnail_entry_vectors.py            # rewrite the cases
    python tools/parity/gen_thumbnail_entry_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import json
import subprocess
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

import PIL.Image

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "thumbnail_entry_cases.json"

from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

NAMES = ["Movie.mp4", "movie.MKV", "a/b/c.mov", "", "   ", "noext", ".hidden", "a.", "..", "/", "x.tar.gz", " spaced name.mp4 ",
         "dir/", "日本語.wmv", "a.b.c", "trailing.dot.", "./x.avi", "\tTabbed.mp4\n", "\u3000wide.mkv"]

PROBE_OK = json.dumps({"streams": [{"codec_type": "video", "width": 1280, "height": 720, "codec_name": "h264", "avg_frame_rate": "25/1"}],
                       "format": {"duration": "100.0", "start_time": "0.0", "format_name": "mov,mp4"}})

STILLS = [
    {"label": "probed length"},
    {"label": "probed length, no duration", "probe": json.dumps({"streams": [{"codec_type": "video", "width": 1, "height": 1}], "format": {}})},
    {"label": "no ffprobe", "no_ffprobe": True},
    {"label": "no ffmpeg", "no_ffmpeg": True},
    {"label": "the bridge fails", "bridge_fault": True},
    {"label": "probe fails", "probe_code": 1, "probe_err": "  bad stream \n"},
    {"label": "probe fails silently", "probe_code": 2, "probe_err": ""},
    {"label": "probe times out", "probe_timeout": True},
    {"label": "probe not json", "probe": "{nope"},
    {"label": "probe nan", "probe": json.dumps({"streams": [{"codec_type": "video"}], "format": {"duration": "nan"}})},
    {"label": "probe negative", "probe": json.dumps({"streams": [{"codec_type": "video"}], "format": {"duration": "-5"}})},
    {"label": "metadata length", "metadata": {"duration": 40}},
    {"label": "metadata length as text", "metadata": {"duration": "12.5"}},
    {"label": "metadata length broken", "metadata": {"duration": "abc"}},
    {"label": "metadata length a list", "metadata": {"duration": [1]}},
    {"label": "metadata without length", "metadata": {"width": 5}},
    {"label": "metadata length zero", "metadata": {"duration": 0}},
    {"label": "a target", "target": 7.25},
    {"label": "a negative target", "target": -3},
    {"label": "a target with metadata", "target": 2, "metadata": {"duration": 10}},
    {"label": "ffmpeg times out", "run": "timeout"},
    {"label": "ffmpeg fails", "run": "fail", "err": "x" * 1500},
    {"label": "ffmpeg fails silently", "run": "fail", "err": "   "},
    {"label": "a small output", "size": 255},
    {"label": "an output just large enough", "size": 256},
    {"label": "no output", "size": None},
    {"label": "not an image", "bad_image": True},
    {"label": "a nested output", "nested": True},
]

ENTRIES = [
    {"label": "mp4, direct run", "file": "Movie.mp4", "smart": True},
    {"label": "mp4, direct run says no", "file": "Movie.mp4", "smart": False},
    {"label": "mp4, direct run fails", "file": "Movie.mp4", "smart": "ValueError:bad index"},
    {"label": "mp4, direct run floods", "file": "Movie.mp4", "smart": "flood"},
    {"label": "mp4, direct run fails, still fails", "file": "Movie.mp4", "smart": "ValueError:x", "still": ["RuntimeError:no frame"]},
    {"label": "mov upper case", "file": "clip.MOV", "smart": True},
    {"label": "m4v", "file": "clip.m4v", "smart": True},
    {"label": "mkv, still", "file": "clip.mkv"},
    {"label": "wmv, still fails, direct run", "file": "clip.wmv", "still": ["RuntimeError:boom"], "smart": True},
    {"label": "avi, still fails, direct run fails", "file": "clip.avi", "still": ["OSError:a"], "smart": "MoovNotFoundError:no moov"},
    {"label": "avi, everything fails", "file": "clip.avi", "still": ["OSError:a", "RuntimeError:b"], "smart": False},
    {"label": "no name", "file": None, "id": 42, "smart": True},
    {"label": "a name without a video extension", "file": "notes.txt", "smart": True},
    {"label": "no pillow", "file": "Movie.mp4", "pillow": False},
    {"label": "no pillow, still fails", "file": "Movie.mp4", "pillow": False, "still": ["RuntimeError:nope"]},
    {"label": "no pillow, legacy", "file": "clip.flv", "pillow": False, "still": ["RuntimeError:first"]},
    {"label": "thumbnails unavailable", "file": "Movie.mp4", "unavailable": "FFmpeg is missing"},
    {"label": "no size", "file": "Movie.mp4", "size": 0},
    {"label": "an empty unavailable reason", "file": "Movie.mp4", "unavailable": "", "smart": True},
    {"label": "a negative size", "file": "Movie.mp4", "size": -1},
    {"label": "close raises", "file": "Movie.mp4", "smart": True, "close_fault": True},
    {"label": "a nested name", "file": "dir/sub/Movie.mp4", "smart": True},
]


def raise_spec(spec):
    if spec == "flood":
        raise t.TelegramRangeFloodError("FLOOD_WAIT_9")
    name, _, text = spec.partition(":")
    exc = getattr(builtins, name, None) or type(name, (Exception,), {})
    raise exc(text)


def norm(base: Path, value):
    if isinstance(value, list):
        return [norm(base, v) for v in value]
    return str(value).replace(str(base), "<tmp>")


def run_still(case: dict, base: Path) -> dict:
    events = []

    def probe_or_run(cmd, **kw):
        if cmd[0] == "ffprobe-bin":
            events.append(["probe", norm(base, cmd), kw.get("timeout")])
            if case.get("probe_timeout"):
                raise subprocess.TimeoutExpired(cmd, kw.get("timeout"))
            return SimpleNamespace(returncode=case.get("probe_code", 0), stdout=case.get("probe", PROBE_OK).encode(),
                                   stderr=case.get("probe_err", "").encode())
        events.append(["run", norm(base, cmd), kw.get("timeout")])
        if case.get("run") == "timeout":
            raise subprocess.TimeoutExpired(cmd, kw.get("timeout"))
        size = case.get("size", 300)
        if size is not None and case.get("run") != "fail":
            Path(cmd[-1]).write_bytes(b"JPG" + bytes(max(0, size - 3)))
        return SimpleNamespace(returncode=1 if case.get("run") == "fail" else 0, stdout=b"", stderr=case.get("err", "").encode())

    def start(source):
        events.append(["start"])
        if case.get("bridge_fault"):
            raise OSError("address in use")
        return SimpleNamespace(shutdown=lambda: events.append(["stop"]), server_close=lambda: None), SimpleNamespace(join=lambda timeout=None: None), "http://127.0.0.1:5000/stream"

    def fake_open(path):
        events.append(["verify", norm(base, path)])
        if case.get("bad_image"):
            raise OSError("image file is truncated")

    class Opened:
        def __init__(self, path):
            fake_open(path)

        def __enter__(self):
            return self

        def __exit__(self, *a):
            return False

        def verify(self):
            return None

    out = base / ("a" if case.get("nested") else "") / ("b" if case.get("nested") else "") / "still.jpg"
    keep = (t.find_app_ffmpeg, t.find_app_ffprobe, t.start_temp_http_server, t.subprocess, PIL.Image.open)
    t.find_app_ffmpeg = lambda: None if case.get("no_ffmpeg") else "ffmpeg-bin"
    t.find_app_ffprobe = lambda: None if case.get("no_ffprobe") else "ffprobe-bin"
    t.start_temp_http_server = start
    t.subprocess = SimpleNamespace(PIPE=subprocess.PIPE, run=probe_or_run, TimeoutExpired=subprocess.TimeoutExpired)
    PIL.Image.open = Opened
    try:
        got = t._ffmpeg_single_still(SimpleNamespace(), "x", str(out), target_seconds=case.get("target"), metadata=case.get("metadata"))
        result = {"ok": norm(base, got)}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": type(exc).__name__, "text": norm(base, exc)}
    finally:
        t.find_app_ffmpeg, t.find_app_ffprobe, t.start_temp_http_server, t.subprocess, PIL.Image.open = keep
    files = sorted(norm(base, p) for p in base.rglob("*"))
    return {**case, "events": events, "files": files, **result}


def run_entry(case: dict, base: Path) -> dict:
    events = []
    stills = list(case.get("still", []))

    class Source:
        def __init__(self, client, message, loop):
            events.append(["source", message.id])
            self.size = case.get("size", 1000)

        def close(self):
            events.append(["close"])
            if case.get("close_fault"):
                raise OSError("closed")

    def still(source, name, out, **kw):
        events.append(["still", name, norm(base, out)])
        if stills:
            raise_spec(stills.pop(0))
        return Path(out)

    def smart(source, name, out, **kw):
        events.append(["smart", name, norm(base, out)])
        answer = case.get("smart", True)
        if isinstance(answer, str):
            raise_spec(answer)
        return answer

    message = SimpleNamespace(id=case.get("id", 7), file=SimpleNamespace(name=case.get("file")))
    keep = (t.DirectTelegramRangeSource, t._ffmpeg_single_still, t._smart_thumbnail_from_telegram, t.Image, t.THUMBNAILS_UNAVAILABLE_REASON, builtins.print)
    t.DirectTelegramRangeSource = Source
    t._ffmpeg_single_still = still
    t._smart_thumbnail_from_telegram = smart
    t.Image = None if case.get("pillow") is False else PIL.Image
    t.THUMBNAILS_UNAVAILABLE_REASON = case.get("unavailable")
    builtins.print = lambda *a, **k: events.append(["print", norm(base, " ".join(str(x) for x in a))])
    try:
        got = asyncio.run(t.create_thumbnail_for_message(None, None, message, str(base)))
        result = {"ok": norm(base, got)}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": type(exc).__name__, "text": norm(base, exc)}
    finally:
        (t.DirectTelegramRangeSource, t._ffmpeg_single_still, t._smart_thumbnail_from_telegram, t.Image, t.THUMBNAILS_UNAVAILABLE_REASON,
         builtins.print) = keep
    return {**case, "safe_name": t.safe_video_name(message), "events": events, **result}


def build() -> str:
    names = [[n, t.thumbnail_name_for_video(n)] for n in NAMES]
    stills, entries = [], []
    for case in STILLS:
        with tempfile.TemporaryDirectory(prefix="ax-still-") as tmp:
            stills.append(run_still(case, Path(tmp)))
    for case in ENTRIES:
        with tempfile.TemporaryDirectory(prefix="ax-entry-") as tmp:
            entries.append(run_entry(case, Path(tmp)))
    return json.dumps({"names": names, "probe_ok": PROBE_OK, "stills": stills, "entries": entries}, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_thumbnail_entry_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
