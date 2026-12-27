"""Record the vertical archiver's shared parts (`media_manager/mm_vertical_archiver.py`) for `ax_telegram::vertical_archiver`.

- `get_video_dimensions` over Telethon-like messages built from each case's attributes (typed classes, so the attribute's type name
  is real), file sizes and media attributes;
- the three sends (`forward_without_tag_safe`, `upload_thumbnail_document`, `upload_thumbnail_bytes_document`) over a stand-in client
  that answers or raises as the case says (FloodWaits, Telegram's refusal of an uploaded sheet, other errors), with the waits, the
  transfer timer and cover reuse recorded;
- `_await_thumbnail_watchdog` over real timed work.

`crates/ax-telegram/tests/vertical_archiver.rs` replays them.

    python tools/parity/gen_vertical_archiver_vectors.py            # rewrite the cases
    python tools/parity/gen_vertical_archiver_vectors.py --check    # fail when they are out of date (CI)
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

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "vertical_archiver_cases.json"

from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

FIELDS = ("w", "h", "rotation", "supports_streaming")


def attr(spec):
    cls = type(spec["class"], (), {})
    obj = cls()
    for k in FIELDS:
        if k in spec:
            setattr(obj, k, spec[k])
    return obj


def message(case):
    doc = SimpleNamespace(attributes=[attr(a) for a in case["document"]]) if case.get("document") is not None else None
    file = SimpleNamespace(**{k: case[k] for k in ("width", "height") if k in case})
    media = SimpleNamespace(document=SimpleNamespace(attributes=[attr(a) for a in case.get("media", [])]))
    return SimpleNamespace(document=doc, file=file, media=media)


VID = "DocumentAttributeVideo"
DIMS = [
    {"label": "landscape", "document": [{"class": VID, "w": 1920, "h": 1080, "supports_streaming": True}]},
    {"label": "portrait", "document": [{"class": VID, "w": 720, "h": 1280}]},
    {"label": "rotated 90", "document": [{"class": VID, "w": 1920, "h": 1080, "rotation": 90}]},
    {"label": "rotated -90", "document": [{"class": VID, "w": 1920, "h": 1080, "rotation": -90}]},
    {"label": "rotated 450", "document": [{"class": VID, "w": 1920, "h": 1080, "rotation": 450}]},
    {"label": "rotated 180", "document": [{"class": VID, "w": 1920, "h": 1080, "rotation": 180}]},
    {"label": "rotated with a zero side", "document": [{"class": VID, "w": 0, "h": 1080, "rotation": 270}]},
    {"label": "rotation as text", "document": [{"class": VID, "w": 10, "h": 20, "rotation": "90"}]},
    {"label": "rotation broken", "document": [{"class": VID, "w": 10, "h": 20, "rotation": "x"}]},
    {"label": "rotation a float", "document": [{"class": VID, "w": 10, "h": 20, "rotation": 270.9}]},
    {"label": "sizes as text and floats", "document": [{"class": VID, "w": "640", "h": 480.7}]},
    {"label": "sizes broken", "document": [{"class": VID, "w": "wide", "h": [1]}]},
    {"label": "a filename first", "document": [{"class": "DocumentAttributeFilename"}, {"class": VID, "w": 5, "h": 6}]},
    {"label": "another video attribute", "document": [{"class": "VideoSize", "w": 7, "h": 8}]},
    {"label": "a video name without a size", "document": [{"class": "VideoSize", "w": 7}, {"class": "MyVideo", "w": 1, "h": 2}]},
    {"label": "the video attribute without a size", "document": [{"class": VID}], "width": 300, "height": 400},
    {"label": "no document", "document": None, "width": 300, "height": 200},
    {"label": "no document, no file size", "document": None},
    {"label": "only the media's", "document": [], "media": [{"class": "X", "w": 11, "h": 22, "rotation": 90, "supports_streaming": False}]},
    {"label": "the media fills in", "document": [{"class": VID, "w": 9}], "media": [{"class": "A", "h": None}, {"class": "B", "h": 33, "rotation": 0}]},
    {"label": "a None size falls through", "document": [{"class": VID, "w": None, "h": 5}], "width": 44},
    {"label": "the media does not override", "document": [{"class": VID, "w": 5, "h": 6, "rotation": 90, "supports_streaming": True}],
     "media": [{"class": "X", "w": 100, "h": 200, "rotation": 0, "supports_streaming": False}]},
    {"label": "booleans", "document": [{"class": VID, "w": True, "h": False}]},
]

NAMES = ["Movie.mp4", "a/b/c.mkv", "", "  ", ".hidden", "noext", "x.tar.gz", "/", "dir/"]
SHEETS = ["Movie_contact-sheet.jpg", "Movie_telegram_archive_contact_sheet.jpg", "_contact-sheet.jpg", "plain.jpg",
          "a_telegram_archive_contact_sheet.jpg_contact-sheet.jpg", "x.png"]

SENDS = [
    {"label": "forward", "op": "forward", "answers": [501]},
    {"label": "forward, a list", "op": "forward", "answers": [[502, 503]]},
    {"label": "forward, a flood", "op": "forward", "answers": ["flood:5", 504]},
    {"label": "forward, a flood in the text", "op": "forward", "answers": ["text:RPCError:A wait of 7 seconds is required", 505]},
    {"label": "forward, an error", "op": "forward", "answers": ["text:ValueError:no media"]},
    {"label": "sheet", "op": "sheet", "file": "Movie_contact-sheet.jpg", "bytes": "JPGDATA", "answers": [601]},
    {"label": "sheet, a flood", "op": "sheet", "file": "Movie_contact-sheet.jpg", "bytes": "JPGDATA", "answers": ["flood:3", "flood:1", 602]},
    {"label": "sheet, empty", "op": "sheet", "file": "Movie_contact-sheet.jpg", "bytes": "", "answers": []},
    {"label": "sheet, missing", "op": "sheet", "file": None, "answers": []},
    {"label": "sheet, an error", "op": "sheet", "file": "a.jpg", "bytes": "J", "answers": ["text:ConnectionError:reset"]},
    {"label": "bytes", "op": "bytes", "video": "Clip.MP4", "bytes": "THUMB", "answers": [701]},
    {"label": "bytes, no name", "op": "bytes", "video": " ", "bytes": "THUMB", "answers": [702]},
    {"label": "bytes, empty", "op": "bytes", "video": "Clip.mp4", "bytes": "", "answers": []},
    {"label": "bytes, a flood", "op": "bytes", "video": "Clip.mp4", "bytes": "T", "answers": ["flood:2", 703]},
    {"label": "reused", "op": "bytes", "video": "Clip.mp4", "bytes": "T", "uploaded": True, "answers": [801]},
    {"label": "reused, a flood", "op": "bytes", "video": "Clip.mp4", "bytes": "T", "uploaded": True, "answers": ["flood:4", 802]},
    {"label": "reuse refused", "op": "bytes", "video": "Clip.mp4", "bytes": "T", "uploaded": True, "answers": ["text:FileReferenceExpiredError:expired", 803]},
    {"label": "reuse refused by its text", "op": "bytes", "video": "Clip.mp4", "bytes": "T", "uploaded": True,
     "answers": ["text:RPCError:MEDIA_EMPTY", 804]},
    {"label": "reuse fails otherwise", "op": "bytes", "video": "Clip.mp4", "bytes": "T", "uploaded": True, "answers": ["text:OSError:boom"]},
    {"label": "reuse off", "op": "bytes", "video": "Clip.mp4", "bytes": "T", "uploaded": True, "reuse": False, "answers": [805]},
    {"label": "no handle", "op": "bytes", "video": "Clip.mp4", "bytes": "T", "uploaded": False, "answers": [806]},
]

WATCH = [
    {"label": "quick", "delay": 0.0, "timeout": 0.5},
    {"label": "slow", "delay": 0.3, "timeout": 0.1},
    {"label": "slow, a fraction", "delay": 0.3, "timeout": 0.15},
    {"label": "fails quickly", "delay": 0.0, "timeout": 0.5, "raise": "nope"},
    {"label": "fails slowly", "delay": 0.3, "timeout": 0.1, "raise": "late"},
]


def dims(case):
    w, h, r, s = t.get_video_dimensions(message(case))
    return {**case, "out": [w, h, r, s]}


class Flood(Exception):
    def __init__(self, seconds):
        super().__init__(f"A wait of {seconds} seconds is required (caused by SendMediaRequest)")
        self.seconds = seconds


def send(case):
    events = []
    answers = list(case["answers"])

    def answer():
        a = answers.pop(0)
        if isinstance(a, str) and a.startswith("flood:"):
            raise Flood(int(a.split(":")[1]))
        if isinstance(a, str) and a.startswith("text:"):
            _, name, text = a.split(":", 2)
            raise (getattr(builtins, name, None) or type(name, (Exception,), {}))(text)
        if isinstance(a, list):
            return [SimpleNamespace(id=i) for i in a]
        return SimpleNamespace(id=a)

    async def send_file(destination, file, **kw):
        if isinstance(file, SimpleNamespace) and getattr(file, "kind", None) == "media":
            events.append(["send_media", destination, file.message, kw])
        elif isinstance(file, SimpleNamespace) and getattr(file, "kind", None) == "uploaded":
            names = [a.file_name for a in kw.pop("attributes")]
            events.append(["send_uploaded", destination, names, kw])
        else:
            file.seek(0)
            kw["progress_callback"] = kw.get("progress_callback") is not None
            events.append(["send_bytes", destination, file.read().decode(), file.name, kw])
        return answer()

    async def sleep(seconds):
        events.append(["sleep", seconds])

    timer = SimpleNamespace(flood=lambda s: events.append(["timer_flood", s]), reuse=lambda ok: events.append(["timer_reuse", ok]))
    client = SimpleNamespace(send_file=send_file)
    keep = (t._transfer_timing, asyncio.sleep, builtins.print, t.CoverReuse.enabled)
    t._transfer_timing = SimpleNamespace(TIMER=timer)
    asyncio.sleep = sleep
    builtins.print = lambda *a, **k: events.append(["print", " ".join(str(x) for x in a)])
    t.CoverReuse.enabled = case.get("reuse", True)
    try:
        with tempfile.TemporaryDirectory(prefix="ax-sheet-") as tmp:
            if case["op"] == "forward":
                coro = t.forward_without_tag_safe(client, 900, None, SimpleNamespace(media=SimpleNamespace(kind="media", message=42)))
            elif case["op"] == "sheet":
                path = Path(tmp) / (case["file"] or "absent.jpg")
                if case["file"]:
                    path.write_bytes(case["bytes"].encode())
                coro = t.upload_thumbnail_document(client, 900, path)
            else:
                uploaded = SimpleNamespace(kind="uploaded") if case.get("uploaded") else None
                coro = t.upload_thumbnail_bytes_document(client, 900, case["bytes"].encode(), case["video"], uploaded=uploaded)
            got = asyncio.run(coro)
            result = {"ok": got.id}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": type(exc).__name__, "text": str(exc)}
    finally:
        reuse_after = t.CoverReuse.enabled
        t._transfer_timing, asyncio.sleep, builtins.print, t.CoverReuse.enabled = keep
    return {**case, "events": events, "reuse_after": reuse_after, **result}


def watch(case):
    lines = []

    async def work():
        await asyncio.sleep(case["delay"])
        if case.get("raise"):
            raise ValueError(case["raise"])
        return "done"

    keep = builtins.print
    builtins.print = lambda *a, **k: lines.append(" ".join(str(x) for x in a))
    try:
        result = {"ok": asyncio.run(t._await_thumbnail_watchdog(work(), timeout=case["timeout"], label="clip.mp4"))}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": type(exc).__name__, "text": str(exc)}
    finally:
        builtins.print = keep
    return {**case, "lines": lines, **result}


def build() -> str:
    data = {
        "dims": [dims(c) for c in DIMS],
        "names": [],
        "thumb_names": [],
        "sends": [send(c) for c in SENDS],
        "watch": [watch(c) for c in WATCH],
        "keys": [[s, d, m, t.state_key(SimpleNamespace(id=s), SimpleNamespace(id=d), m)] for s, d, m in [(1, 2, 3), (-100123, 5, 0)]],
    }
    # the two names the sends compute, recorded through the sends themselves
    for n in NAMES:
        data["thumb_names"].append(send({"label": f"name {n!r}", "op": "bytes", "video": n, "bytes": "T", "answers": [1]}))
    for f in SHEETS:
        data["names"].append(send({"label": f"sheet {f!r}", "op": "sheet", "file": f, "bytes": "J", "answers": [1]}))
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_vertical_archiver_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
