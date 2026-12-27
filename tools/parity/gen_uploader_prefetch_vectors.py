"""Record the local uploader's prefetch of file details (`engines/uploader.py`, `_prefetch_local_upload_manifest`) for
`ax_telegram::uploader::prefetch_local_upload_manifest`.

Each case reads a few files in a temporary folder: their size and modified time from the disk, the probe, content hash and
rotation from stand-ins whose calls are recorded (sorted: Python reads six files at once). The job's reports and saved states are
recorded in order, against a clock that moves a fixed step each time it is read, with the manifest and state after it.

`crates/ax-telegram/tests/uploader_prefetch.rs` replays them.

    python tools/parity/gen_uploader_prefetch_vectors.py            # rewrite the cases
    python tools/parity/gen_uploader_prefetch_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import contextlib
import copy
import json
import os
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools" / "parity"))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "uploader_prefetch_cases.json"

from gen_uploader_prepare_vectors import norm  # noqa: E402

from telegram_archive.engines import uploader as u  # noqa: E402
from telegram_archive.metadata import fingerprint  # noqa: E402

MTIME_NS = 1_700_000_000_123_456_700   # a multiple of 100 ns: what Windows keeps
HD = {"width": 1920, "height": 1080, "duration": 12.5, "video_codec": "h264", "audio_codec": "aac", "format_name": "mp4", "extra": 1}
SD = {"width": 640, "height": 480, "duration": 3.0, "codec": "mpeg4"}
FILES = [{"name": "a.mp4", "size": 5}, {"name": "b.mp4", "size": 2000, "probe": SD}]

CASES = [
    {"label": "two files read"},
    {"label": "no files", "files": []},
    {"label": "a file gone", "files": [{"name": "a.mp4", "size": 5}, {"name": "gone.mp4", "size": None}]},
    {"label": "only gone files, an old manifest kept", "files": [{"name": "gone.mp4", "size": None}],
     "state": {"file_manifest": {"old.mp4": {"size": 9}}, "other": 1}},
    {"label": "the probe failing", "files": [{"name": "a.mp4", "size": 5, "probe": "fail"}, FILES[1]]},
    {"label": "the probe not a dict", "files": [{"name": "a.mp4", "size": 5, "probe": [1, 2]}]},
    {"label": "the hash failing", "files": [{"name": "a.mp4", "size": 5, "oshash": "fail"}]},
    {"label": "a 1080p filter", "filter": "1080p"},
    {"label": "a 480 filter", "filter": "480"},
    {"label": "a filter on dimensions as text", "filter": "1080P", "files": [{"name": "a.mp4", "size": 5, "probe": {"width": "1920", "height": "1080"}}]},
    {"label": "a filter on dimensions that do not read", "filter": "1080P", "files": [{"name": "a.mp4", "size": 5, "probe": {"width": "wide", "height": 1080}}]},
    {"label": "a filter on missing dimensions", "filter": "720P", "files": [{"name": "a.mp4", "size": 5, "probe": {}}]},
    {"label": "an unknown filter", "filter": "900"},
    {"label": "an empty filter", "filter": ""},
    {"label": "the rotation read", "orientation": "portrait", "files": [{"name": "a.mp4", "size": 5, "rotation": 90}, FILES[1]]},
    {"label": "the rotation failing", "orientation": "LANDSCAPE", "files": [{"name": "a.mp4", "size": 5, "rotation": "fail", "oshash": "fail"}]},
    {"label": "both orientations", "orientation": "both"},
    {"label": "no orientation", "orientation": None},
    {"label": "an earlier entry updated", "state": {"file_manifest": {"{a}": {"metadata_status": "OLD", "caption": "kept?", "extra": 1}}}},
    {"label": "an earlier entry of pairs", "state": {"file_manifest": {"{a}": [["note", "pair"]]}}},
    {"label": "an earlier entry that is not a dict", "state": {"file_manifest": {"{a}": "x"}}},
    {"label": "a manifest that is not a dict", "state": {"file_manifest": 5}},
    {"label": "saved every file", "step": 5.0},
    {"label": "never saved while reading", "step": 0.0},
    {"label": "saved every third file", "files": [{"name": f"f{i}.mp4", "size": i + 1} for i in range(7)]},
    {"label": "a slow clock", "step": 0.0004},
    {"label": "sizes in each unit", "files": [{"name": "k.mp4", "size": 1023}, {"name": "l.mp4", "size": 1024}, {"name": "m.mp4", "size": 1536000}]},
    {"label": "another total", "total": 10},
    {"label": "seven files at once", "files": [{"name": f"g{i}.mp4", "size": 3} for i in range(7)], "parallel": 7},
    {"label": "one file at a time", "parallel": 1},
]


def files_of(case):
    return case.get("files", FILES)


async def run_case(case: dict) -> dict:
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        videos = []
        for f in files_of(case):
            video = folder / f["name"]
            videos.append(video)
            if f.get("size") is not None:
                video.write_bytes(b"v" * f["size"])
                os.utime(video, ns=(MTIME_NS, MTIME_NS))
        by_name = {f["name"]: f for f in files_of(case)}
        state = json.loads(json.dumps(case.get("state", {})).replace("{a}", str(folder / "a.mp4").replace("\\", "\\\\")))
        events, calls = [], []
        clock = {"t": 0.0}

        def monotonic():
            now = clock["t"]
            clock["t"] += case.get("step", 1.0)
            return now

        def probe(ffprobe, path):
            calls.append(["probe", [ffprobe, str(path)]])
            got = by_name[Path(path).name].get("probe", HD)
            if got == "fail":
                raise RuntimeError("ffprobe failed")
            return copy.deepcopy(got)

        def oshash_file(path):
            calls.append(["oshash_file", str(path)])
            if by_name[Path(path).name].get("oshash") == "fail":
                raise OSError(5, "Input/output error")
            return f"{Path(path).stem}-oshash"

        def rotation(path):
            calls.append(["display_rotation", str(path)])
            got = by_name[Path(path).name].get("rotation", 0)
            if got == "fail":
                raise ValueError("no display matrix")
            return got

        async def blocking(fn, *args):
            return fn(*args)

        async def to_thread(fn, *args):
            return fn(*args)

        ctx = SimpleNamespace(
            blocking=blocking, save_state=lambda s: events.append(["save_state", copy.deepcopy(s)]),
            report=lambda **kw: events.append(["report", [kw["completed"], kw["total"], kw["current_item"], kw["operation"]]]),
        )
        patches = [(u, "probe", probe), (fingerprint, "oshash_file", oshash_file), (u, "display_rotation", rotation),
                   (u, "time", SimpleNamespace(monotonic=monotonic)),
                   (u, "asyncio", SimpleNamespace(Semaphore=asyncio.Semaphore, gather=asyncio.gather, to_thread=to_thread))]
        saved = [(m, n, getattr(m, n)) for m, n, _ in patches]
        for m, n, f in patches:
            setattr(m, n, f)
        kw = {"total": case.get("total", len(videos))}
        if "filter" in case:
            kw["resolution_filter"] = case["filter"]
        if "orientation" in case:
            kw["orientation"] = case["orientation"]
        try:
            got = await u._prefetch_local_upload_manifest(ctx, videos, "/usr/bin/ffprobe", state, **kw)
            result = {"ok": got}
        except Exception as exc:  # noqa: BLE001 - the error is what is recorded
            result = {"error": type(exc).__name__, "text": str(exc)}
        finally:
            for m, n, f in saved:
                setattr(m, n, f)
        return norm({**case, "result": result, "events": events, "calls": sorted(calls, key=json.dumps), "final_state": state}, folder)


async def record() -> dict:
    return {"mtime": MTIME_NS, "hd": HD, "files": FILES, "prefetches": [await run_case(case) for case in CASES]}


def main() -> int:
    text = json.dumps(asyncio.run(record()), sort_keys=True, indent=1, ensure_ascii=False) + "\n"
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            print(f"{OUT.relative_to(ROOT)} is out of date: run python {Path(__file__).relative_to(ROOT)}")
            return 1
        print("up to date")
        return 0
    OUT.write_text(text, encoding="utf-8")
    print(f"wrote {OUT}")
    return 0


if __name__ == "__main__":
    with contextlib.suppress(KeyboardInterrupt):
        sys.exit(main())
