"""Record the transfer job's copy of one message to its destination (`media_manager/mm_vertical_mover.py`:
`copy_media_to_destination`) for `ax_telegram::transfer_copy`.

The sends and the download are stand-ins that answer as each case says (a FloodWait, another error, a list of messages); the
prepared and downloaded files are real files in a temporary folder, recorded as `TMP`.

`crates/ax-telegram/tests/transfer_copy.rs` replays them.

    python tools/parity/gen_transfer_copy_vectors.py            # rewrite the cases
    python tools/parity/gen_transfer_copy_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import json
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(Path(__file__).resolve().parent))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "transfer_copy_cases.json"

import gen_mover_scan_vectors as scan  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

VIDEO = scan.vid(7, name="Clip One.mp4")
FILE = scan.vid(8, native=False, name="Source File.mkv", mime="application/octet-stream")
NONAME = scan.vid(9, native=False, name=None)
COVER = "cover-bytes"


def run(case):
    calls = []
    answers = {k: list(v) for k, v in case.get("answers", {}).items()}

    def answer(kind):
        queue = answers.get(kind) or []
        a = queue.pop(0) if queue else {"id": 100}
        if "error" in a:
            raise scan.make_error(a["error"])
        if "list" in a:
            return [SimpleNamespace(id=i) for i in a["list"]]
        return SimpleNamespace(id=a["id"])

    with tempfile.TemporaryDirectory() as base:
        rel = lambda v: v.replace(base, "TMP") if isinstance(v, str) else v  # noqa: E731
        for name, size in case.get("files", {}).items():
            p = Path(base) / name
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_bytes(b"x" * size)
        (Path(base) / "work").mkdir(exist_ok=True)

        class Client:
            async def send_file(self, destination, media, caption="", parse_mode=None, force_document=False, allow_cache=False, thumb=None):
                calls.append(["send_document", None if thumb is None else [thumb.read().decode(), thumb.name], caption, parse_mode, force_document, allow_cache])
                return answer("document")

        async def send_existing(client, destination, message, cover, caption="", cover_upload=None):
            calls.append(["send_existing_video", cover.decode(), caption])
            return answer("existing")

        async def send_local(client, destination, path, cover, *, caption="", progress_callback=None, status_callback=None, supports_streaming=False,
                             video_meta=None, file_name_override=None, **kw):
            prepared = None if file_name_override is None else [video_meta, file_name_override]
            calls.append(["send_local_video", rel(str(path)), cover.decode(), caption, prepared, supports_streaming])
            return answer("local")

        async def download(client, message, file=None, progress_callback=None):
            calls.append(["download", rel(file)])
            d = case.get("download", {"writes": 50})
            if "error" in d:
                raise scan.make_error(d["error"])
            if d.get("writes"):
                Path(file).write_bytes(b"y" * d["writes"])
            given = d.get("returns", "same")
            return file if given == "same" else (given.replace("TMP", base) if isinstance(given, str) else given)

        async def sleep(seconds):
            calls.append(["sleep", seconds])

        keep = {k: getattr(t, k) for k in ("send_existing_video_with_cover", "send_local_video_with_cover", "_download_media_governed")}
        keep_print, keep_sleep, keep_flood = builtins.print, t.asyncio.sleep, t._transfer_timing.TIMER.flood
        t.send_existing_video_with_cover, t.send_local_video_with_cover, t._download_media_governed = send_existing, send_local, download
        builtins.print = lambda *a, end="\n", flush=False, **k: calls.append(["print", rel(" ".join(str(x) for x in a))])
        t._transfer_timing.TIMER.flood = lambda seconds: calls.append(["flood", seconds])
        t.asyncio.sleep = sleep
        prepared = case.get("prepared")
        try:
            sent = asyncio.run(t.copy_media_to_destination(
                Client(), SimpleNamespace(id=-1003), SimpleNamespace(id=-1002), scan.message(case.get("message", VIDEO)), case.get("mode", "VIDEO"),
                str(Path(base) / "work"), cover_bytes=case.get("cover", COVER).encode() if case.get("cover", COVER) is not None else None,
                caption=case.get("caption", "<b>c</b>"),
                prepared_local_video=None if prepared is None else prepared.replace("TMP", base),
                prepared_video_meta=case.get("meta"), prepared_display_name=case.get("display")))
            result = {"ok": sent.id}
        except BaseException as exc:  # noqa: BLE001 - every failure is recorded
            result = {"error": [type(exc).__name__, rel(str(exc))]}
        finally:
            for k, v in keep.items():
                setattr(t, k, v)
            builtins.print, t.asyncio.sleep, t._transfer_timing.TIMER.flood = keep_print, keep_sleep, keep_flood
        left = sorted(str(p.relative_to(base)) for p in Path(base).rglob("*") if p.is_file())
    return {**case, "result": result, "calls": calls, "files_left": left}


FLOOD = {"error": {"class": "FloodWaitError", "text": "flood", "seconds": 3}}
FLOOD_TEXT = {"error": {"class": "RPCError", "text": "A wait of 5 seconds is required"}}
OTHER = {"error": {"class": "ValueError", "text": "bad"}}
CASES = [
    {"label": "file copy", "mode": "FILE"},
    {"label": "file copy without a cover", "mode": "FILE", "cover": None},
    {"label": "file copy, empty cover", "mode": "FILE", "cover": ""},
    {"label": "file copy gives a list", "mode": "FILE", "answers": {"document": [{"list": [5, 6]}]}},
    {"label": "file copy gives an empty list", "mode": "FILE", "answers": {"document": [{"list": []}]}},
    {"label": "file copy waits out floods", "mode": "FILE", "answers": {"document": [FLOOD, FLOOD_TEXT, {"id": 9}]}},
    {"label": "file copy fails", "mode": "FILE", "answers": {"document": [OTHER]}},
    {"label": "file copy of a file", "mode": "FILE", "message": FILE, "caption": ""},
    {"label": "video again with cover"},
    {"label": "video without a cover", "cover": None},
    {"label": "video send fails, not retried", "answers": {"existing": [FLOOD]}},
    {"label": "file without a cover", "message": FILE, "cover": ""},
    {"label": "prepared upload", "message": FILE, "prepared": "TMP/prep/Out.mp4", "files": {"prep/Out.mp4": 2048}, "meta": {"width": 1}, "display": "Nice.mp4"},
    {"label": "prepared upload, no display name", "message": FILE, "prepared": "TMP/prep/Out.mp4", "files": {"prep/Out.mp4": 5}, "display": ""},
    {"label": "prepared upload waits out floods", "message": FILE, "prepared": "TMP/p.mp4", "files": {"p.mp4": 9}, "answers": {"local": [FLOOD, {"id": 4}]}},
    {"label": "prepared upload fails", "message": FILE, "prepared": "TMP/p.mp4", "files": {"p.mp4": 9}, "answers": {"local": [OTHER]}},
    {"label": "prepared output missing", "message": FILE, "prepared": "TMP/none.mp4"},
    {"label": "prepared output empty", "message": FILE, "prepared": "TMP/e.mp4", "files": {"e.mp4": 0}},
    {"label": "download and upload", "message": FILE},
    {"label": "download and upload, no name", "message": NONAME},
    {"label": "download elsewhere", "message": FILE, "download": {"returns": "TMP/other.mkv"}, "files": {"other.mkv": 3}},
    {"label": "download gives nothing", "message": FILE, "download": {"returns": None}},
    {"label": "download gives an empty path", "message": FILE, "download": {"returns": ""}},
    {"label": "download gives a missing file", "message": FILE, "download": {"returns": "TMP/gone.mkv"}},
    {"label": "download fails", "message": FILE, "download": {"error": {"class": "ConnectionError", "text": "down"}}},
    {"label": "download, upload waits out floods", "message": FILE, "answers": {"local": [FLOOD, FLOOD, {"id": 3}]}},
    {"label": "download, upload fails", "message": FILE, "answers": {"local": [OTHER]}},
    {"label": "another mode is video", "mode": "BOTH", "message": FILE},
]


def build() -> str:
    data = {"cases": [run(c) for c in CASES]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_transfer_copy_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
