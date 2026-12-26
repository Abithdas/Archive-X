"""Record the thumbnail engine's direct MP4 snapshot run (`media_manager/mm_thumbnail_engine.py`: `_read_cached_moov_for_source`,
`_decode_gop_image`, `_smart_thumbnail_from_telegram_once`, `_smart_thumbnail_from_telegram`) for `ax_telegram::smart_thumbnail`.

Each case builds a real MP4 (length-prefixed NAL samples, the index at either end) and runs Python's function in a fresh folder over
a source that serves its bytes (failing the reads a case names), with stand-ins for FFmpeg's in-memory decode (a frame is named by
the bytes it was given and its rank, or the decode fails, times out, gives nothing or no JPEG, as the case says), Pillow (an image is
its name; a saved JPEG says its name and quality), the playback-index cache, the callbacks and the clock. PyAV stays unloaded, as in
the app. One worker, so that the frames finish in order.

`crates/ax-telegram/tests/smart_thumbnail.rs` replays them.

    python tools/parity/gen_smart_thumbnail_vectors.py            # rewrite the cases
    python tools/parity/gen_smart_thumbnail_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import builtins
import hashlib
import io
import json
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "smart_thumbnail_cases.json"

from telegram_archive.core import playback_index_cache as pic  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402


def box(typ: bytes, payload: bytes = b"") -> bytes:
    return struct.pack(">I", 8 + len(payload)) + typ + payload


def full(typ: bytes, body: bytes, version: int = 0) -> bytes:
    return box(typ, bytes([version, 0, 0, 0]) + body)


def u32s(*values) -> bytes:
    return b"".join(struct.pack(">I", v & 0xFFFFFFFF) for v in values)


AVCC = bytes([1, 0x64, 0, 0x1F, 0xFF, 0xE1]) + struct.pack(">H", 4) + b"SPS!" + bytes([1]) + struct.pack(">H", 3) + b"PPS"
HVCC = bytes(21) + bytes([0x0F]) + bytes([3]) + b"".join(bytes([0x20 + k]) + struct.pack(">H", 1) + struct.pack(">H", 2) + bytes([k, k]) for k in range(3))


def video(samples=72, key_every=8, codec=b"avc1", width=1920, height=1080, moov_first=False, stss=True, handler=b"vide", delta=1000,
          no_keys=False) -> bytes:
    """An MP4 of `samples` one-second samples, a key frame every `key_every`, each sample one NAL of its own bytes."""
    data = [struct.pack(">I", 9 + i % 5) + bytes([0x65 if i % key_every == 0 else 0x41]) + bytes([i % 251]) * (8 + i % 5) for i in range(samples)]
    config = AVCC if codec in (b"avc1", b"avc3") else HVCC
    cfg = b"avcC" if codec in (b"avc1", b"avc3") else b"hvcC"
    entry = box(codec, bytes(6) + struct.pack(">H", 1) + bytes(16) + struct.pack(">HH", width, height) + bytes(50) + box(cfg, config))

    def moov_for(base: int) -> bytes:
        offsets, at = [], base
        for d in data:
            offsets.append(at)
            at += len(d)
        tables = [full(b"stsd", u32s(1) + entry), full(b"stts", u32s(1, samples, delta))]
        if stss:
            keys = [] if no_keys else [i + 1 for i in range(samples) if i % key_every == 0]
            tables.append(full(b"stss", u32s(len(keys), *keys)))
        tables += [full(b"stsz", u32s(0, samples, *[len(d) for d in data])), full(b"stsc", u32s(1, 1, 1, 1)),
                   full(b"stco", u32s(samples, *offsets))]
        mdia = box(b"mdia", full(b"mdhd", u32s(0, 0, 1000, samples * delta) + bytes(4)) + full(b"hdlr", u32s(0) + handler + bytes(12))
                   + box(b"minf", box(b"stbl", b"".join(tables))))
        return box(b"moov", box(b"mvhd", bytes(100)) + box(b"trak", box(b"tkhd", bytes(84)) + mdia))

    ftyp = box(b"ftyp", b"isom" + bytes(4))
    mdat_payload = b"".join(data)
    if moov_first:
        size = len(moov_for(0))
        moov = moov_for(len(ftyp) + size + 8)
        return ftyp + moov + box(b"mdat", mdat_payload)
    return ftyp + box(b"mdat", mdat_payload) + moov_for(len(ftyp) + 8)


def moov_span(blob: bytes) -> tuple[int, int]:
    at = 0
    while at < len(blob):
        size = struct.unpack(">I", blob[at:at + 4])[0]
        if blob[at + 4:at + 8] == b"moov":
            return at, size
        at += size
    raise ValueError("no moov")


PLAIN = video()
SEG = 512


def manifest_of(blob: bytes, **over) -> dict:
    offset, size = moov_span(blob)
    return {"moov_offset": offset, "moov_size": size, **over}


CASES = [
    {"label": "plain, index at the end", "video": {}},
    {"label": "index first", "video": {"moov_first": True}},
    {"label": "quiet", "video": {}, "quiet": True},
    {"label": "hevc", "video": {"codec": b"hvc1"}},
    {"label": "keyframes only", "video": {}, "keyframe_only": True},
    {"label": "keyframes only, sparse keys", "video": {"key_every": 24}, "keyframe_only": True},
    {"label": "keyframes only, no stss", "video": {"stss": False}, "keyframe_only": True},
    {"label": "chosen not to be keyframes only", "video": {"key_every": 24}, "keyframe_only": False},
    {"label": "no width", "video": {"width": 0}},
    {"label": "no height", "video": {"height": 0}},
    {"label": "no video track", "video": {"handler": b"soun"}},
    {"label": "no index", "raw": b"\x00\x00\x00\x10ftypisom\x00\x00\x00\x00" + box(b"mdat", bytes(64))},
    {"label": "a short video", "video": {"samples": 3, "key_every": 2}},
    {"label": "cached index", "video": {}, "cache": {"manifest": "plain"}},
    {"label": "cached index, numbers as text", "video": {}, "cache": {"manifest": "text numbers"}},
    {"label": "cached index, too small", "video": {}, "cache": {"manifest": {"moov_offset": 0, "moov_size": 8}}},
    {"label": "cached index, past the end", "video": {}, "cache": {"manifest": {"moov_offset": 10, "moov_size": 999999}}},
    {"label": "cached index, negative", "video": {}, "cache": {"manifest": {"moov_offset": -1, "moov_size": 100}}},
    {"label": "cached index, no offset", "video": {}, "cache": {"manifest": {"moov_size": 100}}},
    {"label": "cached index, broken number", "video": {}, "cache": {"manifest": {"moov_offset": "x", "moov_size": 100}}},
    {"label": "cached index, a list", "video": {}, "cache": {"manifest": [1, 2]}},
    {"label": "cached index, none", "video": {}, "cache": {"manifest": None}},
    {"label": "cached index, a segment missing", "video": {}, "cache": {"manifest": "plain", "missing": 1}},
    {"label": "cached index, a segment short", "video": {}, "cache": {"manifest": "plain", "short": 1}},
    {"label": "cached index, the wrong bytes", "video": {}, "cache": {"manifest": "shifted"}},
    {"label": "cached index, no key", "video": {}, "cache": {"manifest": "plain", "key": None}},
    {"label": "cached index, a short key", "video": {}, "cache": {"manifest": "plain", "key": [5]}},
    {"label": "persist fails", "video": {}, "persist_fault": True},
    {"label": "a decode fails, retried", "video": {}, "decode": {"3": "fail"}},
    {"label": "a decode fails twice", "video": {}, "decode": {"3": "fail", "36": "fail"}},
    {"label": "a decode times out", "video": {}, "decode": {"0": "timeout"}},
    {"label": "a decode gives nothing", "video": {}, "decode": {"5": "empty"}},
    {"label": "a decode gives no jpeg", "video": {}, "decode": {"5": "badjpeg"}},
    {"label": "a decode error, long", "video": {}, "decode": {"5": "fail:" + "e" * 2000, "36": "fail:   "}},
    {"label": "ten frames lost", "video": {}, "decode": {str(i): "fail" for i in list(range(10)) + list(range(36, 46))}},
    {"label": "no ffmpeg", "video": {}, "no_ffmpeg": True},
    {"label": "a read fails", "video": {}, "range_fault": {"4": "OSError:connection lost"}},
    {"label": "a read floods", "video": {}, "range_fault": {"4": "flood"}},
    {"label": "a read fails, keyframes only, sparse", "video": {"key_every": 24}, "keyframe_only": True, "range_fault": {"2": "ValueError:x"}},
    {"label": "poster taken", "video": {}, "poster": [True]},
    {"label": "poster refused, then taken", "video": {}, "poster": [False, True]},
    {"label": "poster raises", "video": {}, "poster": ["raise", "raise", True]},
    {"label": "poster raises, quiet", "video": {}, "poster": ["raise", True], "quiet": True},
    {"label": "poster after a retry", "video": {}, "poster": [True], "decode": {"0": "fail"}},
    {"label": "progress", "video": {}, "progress": True, "decode": {"2": "fail"}},
    {"label": "progress, cached retry", "video": {"key_every": 24}, "keyframe_only": True, "progress": True, "decode": {"0": "fail"}},
    {"label": "quality 10", "video": {}, "quality": 10},
    {"label": "quality 120", "video": {}, "quality": 120},
    {"label": "width 320", "video": {}, "width": 320},
    {"label": "no frames folder", "video": {}, "frames_dir": False},
    {"label": "old frames cleared", "video": {}, "old": ["frame_01.jpg", "frame_77.jpg", "keep.txt"]},
    {"label": "collapsed, retry better", "video": {}, "collapse": 36},
    {"label": "collapsed, retry no better", "video": {}, "collapse": 999},
    {"label": "collapsed, retry fails", "video": {}, "collapse": 36, "decode": {str(i): "fail" for i in range(36, 80)}},
    {"label": "collapsed, keyframes only", "video": {}, "collapse": 36, "keyframe_only": True},
    {"label": "collapsed, no frames folder", "video": {}, "collapse": 36, "frames_dir": False},
    {"label": "collapsed, short video", "video": {"samples": 6, "key_every": 3}, "collapse": 36},
    {"label": "collapsed, output without suffix", "video": {}, "collapse": 36, "output": "thumb"},
    {"label": "collapsed, old retry folder", "video": {}, "collapse": 36, "stale_retry": True},
    {"label": "prepared index", "video": {}, "prepared": True},
    {"label": "prepared index, quiet, cache unread", "video": {}, "prepared": True, "quiet": True, "cache": {"manifest": "plain"}},
    {"label": "prepared index, no width", "video": {"width": 0}, "prepared": True},
    {"label": "a retry times out", "video": {}, "decode": {"3": "fail", "36": "timeout"}},
    {"label": "a retry gives nothing", "video": {}, "decode": {"3": "fail", "36": "empty"}},
    {"label": "a retry gives no jpeg", "video": {}, "decode": {"3": "fail", "36": "badjpeg"}},
    {"label": "a retry error, long", "video": {}, "decode": {"3": "fail", "36": "fail:" + "".join(chr(65 + i % 26) for i in range(2000))}},
    {"label": "a retry error, blank", "video": {}, "decode": {"3": "fail", "36": "fail: \n "}},
    {"label": "a retry read fails", "video": {}, "range_fault": {"4": "OSError:a", "40": "ConnectionError:b"}},
    {"label": "no key frames", "video": {"no_keys": True}},
    {"label": "no key frames, keyframes only", "video": {"no_keys": True}, "keyframe_only": True},
    {"label": "cached index, no key frames", "video": {"no_keys": True}, "cache": {"manifest": "plain"}},
    {"label": "poster only after a retry", "video": {}, "poster": [False] * 35 + [True], "decode": {"0": "fail"}},
    {"label": "collapsed to nine", "video": {}, "collapse": 28},
    {"label": "collapsed to ten", "video": {}, "collapse": 27},
    {"label": "collapsed, no better, old retry folder", "video": {}, "collapse": 999, "stale_retry": True},
    {"label": "quiet, a retry fails", "video": {}, "quiet": True, "decode": {"3": "fail", "36": "fail"}},
    {"label": "quiet, collapsed (no GOP retry)", "video": {}, "quiet": True, "collapse": 36},
]


class FakeImage:
    def __init__(self, name):
        self.name = name

    def __enter__(self):
        return self

    def __exit__(self, *a):
        return False

    def convert(self, mode):
        return self

    def copy(self):
        return FakeImage(self.name)

    def save(self, path, fmt, quality=None, optimize=None):
        Path(path).write_bytes(f"IMG:{self.name}:q{quality}".encode())


def fake_open(stream):
    data = stream.read() if hasattr(stream, "read") else Path(stream).read_bytes()
    if not data.startswith(b"IMG:"):
        raise OSError("cannot identify image file")
    return FakeImage(data[4:].decode())


def run_case(case: dict, base: Path) -> dict:
    blob = case.get("raw") or video(**case.get("video", {}))
    calls, events = [], []
    counter = {"decode": 0, "range": 0, "clock": 0}

    def norm(text) -> str:
        return str(text).replace(str(base), "<tmp>")

    class Source:
        size = len(blob)
        bytes_received = 0
        rpc_requests = 0
        archive_x_cache_key = tuple(case["cache"]["key"]) if case.get("cache", {}).get("key") else (None if "key" in case.get("cache", {}) else (7, 9))
        message = None

        def get_range_sync(self, offset, length):
            n = counter["range"]
            counter["range"] += 1
            calls.append(["range", offset, length])
            fault = case.get("range_fault", {}).get(str(n))
            if fault == "flood":
                raise t.TelegramRangeFloodError("FLOOD_WAIT_30")
            if fault:
                name, _, text = fault.partition(":")
                raise getattr(builtins, name)(text)
            data = blob[offset:offset + length]
            Source.bytes_received += len(data)
            Source.rpc_requests += 1
            return data

    def decode_run(cmd, input=None, **kw):
        n = counter["decode"]
        counter["decode"] += 1
        calls.append(["decode", cmd, hashlib.sha256(input).hexdigest()[:12], kw.get("timeout")])
        fault = case.get("decode", {}).get(str(n))
        if fault == "timeout":
            raise subprocess.TimeoutExpired(cmd, kw.get("timeout"))
        if fault and fault.startswith("fail"):
            text = fault.split(":", 1)[1] if ":" in fault else "decode error\n"
            return SimpleNamespace(returncode=1, stdout=b"", stderr=text.encode())
        if fault == "empty":
            return SimpleNamespace(returncode=0, stdout=b"", stderr=b"")
        if fault == "badjpeg":
            return SimpleNamespace(returncode=0, stdout=b"XXXX", stderr=b"")
        rank = cmd[cmd.index("-vf") + 1].split(")")[0].split(",")[-1]
        name = "same" if n < case.get("collapse", 0) else hashlib.sha256(input).hexdigest()[:8] + "r" + rank
        return SimpleNamespace(returncode=0, stdout=b"IMG:" + name.encode(), stderr=b"")

    posters = list(case.get("poster", []))

    def poster_cb(image):
        answer = posters.pop(0) if posters else True
        events.append(["poster", image.name])
        if answer == "raise":
            raise ValueError("poster gone")
        return answer

    def progress_cb(done, total):
        events.append(["progress", done, total])

    def clock():
        counter["clock"] += 1
        return counter["clock"] * 0.25

    def persist(source, key, index, moov_bytes, moov_offset):
        events.append(["persist", list(key) if key else None, len(moov_bytes), moov_offset, len(index.get("sizes") or [])])
        if case.get("persist_fault"):
            raise OSError("disk full")

    cache = case.get("cache", {})

    def manifest_value():
        m = cache.get("manifest", "none!")
        if m == "plain":
            return manifest_of(blob)
        if m == "text numbers":
            o, s = moov_span(blob)
            return {"moov_offset": str(o), "moov_size": float(s)}
        if m == "shifted":
            o, s = moov_span(blob)
            return {"moov_offset": o - 16, "moov_size": s}
        if m == "none!":
            return None
        return m

    manifest = manifest_value()

    def read_manifest(cid, mid, size):
        events.append(["manifest", cid, mid, size])
        return manifest

    def load_segment(cid, mid, size, seg, seg_size):
        events.append(["segment", seg, seg_size])
        if cache.get("missing") == seg - moov_span(blob)[0] // SEG:
            return None
        data = blob[seg * seg_size:(seg + 1) * seg_size]
        if cache.get("short") == seg - moov_span(blob)[0] // SEG:
            return data[:10]
        return data

    def diversity(frames_dir):
        paths = sorted(Path(frames_dir).glob("frame_*.jpg"))
        return len(paths), len({p.read_bytes() for p in paths})

    out_dir, frames_dir = base / "out", base / "frames"
    out_dir.mkdir()
    if case.get("old"):
        frames_dir.mkdir()
        for name in case["old"]:
            (frames_dir / name).write_bytes(b"old")
    output = out_dir / case.get("output", "thumb.jpg")
    if case.get("stale_retry"):
        (base / "frames.gop-retry").mkdir()
        (base / "frames.gop-retry" / "frame_01.jpg").write_bytes(b"stale")
        (base / "frames.gop-retry" / "frame_99.jpg").write_bytes(b"stale 99")
        (out_dir / "thumb.gop-retry.jpg").write_bytes(b"stale")
    keep = (t.subprocess, t.Image, t.find_app_ffmpeg, t.time, t._snapshot_frame_diversity, builtins.print, pic.read_manifest, pic.load_segment,
            pic.SEGMENT_SIZE, pic.persist_index_segments, t.av)
    t.subprocess = SimpleNamespace(PIPE=subprocess.PIPE, run=decode_run, TimeoutExpired=subprocess.TimeoutExpired)
    t.Image = SimpleNamespace(open=fake_open)
    t.find_app_ffmpeg = lambda: None if case.get("no_ffmpeg") else "ffmpeg-bin"
    t.time = SimpleNamespace(perf_counter=clock, monotonic=time.monotonic, time=time.time, sleep=time.sleep)
    t._snapshot_frame_diversity = diversity
    builtins.print = lambda *a, end="\n", **k: events.append(["print", norm(" ".join(str(x) for x in a)), end])
    pic.read_manifest, pic.load_segment, pic.SEGMENT_SIZE, pic.persist_index_segments = read_manifest, load_segment, SEG, persist
    t.av = None
    try:
        # only a direct call of the single run can be quiet (internal media's); the app's wrapper never is
        run, extra = (t._smart_thumbnail_from_telegram_once, {"quiet": True}) if case.get("quiet") else (t._smart_thumbnail_from_telegram, {})
        if case.get("prepared"):
            o, n = moov_span(blob)
            run, extra = t._smart_thumbnail_from_telegram_once, {"quiet": case.get("quiet", False), "prepared_moov_bytes": blob[o:o + n],
                                                                 "prepared_index": t._parse_visual_config(blob[o:o + n])}
        answer = run(
            Source(), "Movie.mp4", output, frames_dir=None if case.get("frames_dir") is False else frames_dir,
            keyframe_only=case.get("keyframe_only"), worker_count=1, progress_callback=progress_cb if case.get("progress") else None,
            poster_callback=poster_cb if "poster" in case else None, frame_width=case.get("width"), frame_quality=case.get("quality"), **extra)
        result = {"ok": answer}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": type(exc).__name__, "text": norm(exc)}
    finally:
        (t.subprocess, t.Image, t.find_app_ffmpeg, t.time, t._snapshot_frame_diversity, builtins.print, pic.read_manifest, pic.load_segment,
         pic.SEGMENT_SIZE, pic.persist_index_segments, t.av) = keep
    files = sorted([norm(p), p.read_bytes().decode("latin-1")] for p in base.rglob("*") if p.is_file())
    dirs = sorted(norm(p) for p in base.rglob("*") if p.is_dir())
    shown = {k: (v.hex() if isinstance(v, bytes) else v) for k, v in case.items() if k != "video"}
    shown["video"] = {k: (v.decode() if isinstance(v, bytes) else v) for k, v in case.get("video", {}).items()}
    first_segment = moov_span(blob)[0] // SEG if b"moov" in blob else None
    return {**shown, "blob": blob.hex(), "manifest_value": manifest, "first_segment": first_segment, "calls": calls, "events": events, "files": files, "dirs": dirs, **result}


def build() -> str:
    cases = []
    for case in CASES:
        with tempfile.TemporaryDirectory(prefix="ax-smart-") as tmp:
            cases.append(run_case(case, Path(tmp)))
    return json.dumps({"segment_size": SEG, "cases": cases}, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_smart_thumbnail_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
