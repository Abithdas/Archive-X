"""Record the smart router's checks and copies before a source is deleted (`media_manager/mm_smart_router.py`:
`_telegram_video_signature`, `verify_destination_pair`, `verify_pair_messages`, `delete_source_after_verify`,
`copy_thumbnail_as_document_canonical`) for `ax_telegram::router_verify`.

Messages are the same Telethon-like stand-ins as `gen_smart_router_vectors.py`, with lengths. The client is a stand-in that answers,
raises or waits (FloodWait) as each case says.

`crates/ax-telegram/tests/router_verify.rs` replays them.

    python tools/parity/gen_router_verify_vectors.py            # rewrite the cases
    python tools/parity/gen_router_verify_vectors.py --check    # fail when they are out of date (CI)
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

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "router_verify_cases.json"

from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

TYPES = {}
FIELDS = ("w", "h", "rotation", "supports_streaming", "duration")


def attr(spec):
    cls = TYPES.setdefault(spec["class"], type(spec["class"], (), {}))
    a = cls()
    for k in FIELDS:
        if k in spec:
            setattr(a, k, spec[k])
    return a


def message(spec):
    if spec is None:
        return None
    doc = None if spec.get("document") is None else SimpleNamespace(attributes=[attr(a) for a in spec["document"]])
    file = None
    if spec.get("file") is not None:
        f = spec["file"]
        file = SimpleNamespace(name=f.get("name"), mime_type=f.get("mime"), size=f.get("size", 0))
        for k in ("width", "height", "duration"):
            if k in f:
                setattr(file, k, f[k])
    media = SimpleNamespace(document=SimpleNamespace(attributes=[attr(a) for a in spec.get("media", [])]))
    return SimpleNamespace(id=spec["id"], video=object() if spec.get("video") else None, photo=object() if spec.get("photo") else None,
                           document=doc, file=file, media=media, date=None)


V = "DocumentAttributeVideo"


def video(mid, name="A.mp4", w=1920, h=1080, duration=60.0, native=True):
    return {"id": mid, "video": native, "document": [{"class": V, "w": w, "h": h, "duration": duration}],
            "file": {"name": name, "mime": "video/mp4"}}


def thumb(mid, name="A.jpg", photo=False):
    spec = {"id": mid, "document": [{"class": "DocumentAttributeFilename"}], "file": {"name": name, "mime": "image/jpeg"}}
    if photo:
        spec["photo"] = True
    return spec


SIGS = [video(1), video(2, w=0, h=0), {"id": 3, "document": [{"class": V, "w": 1, "h": 2}], "file": {"name": "x.mp4", "duration": 7.5}},
        {"id": 4, "document": [{"class": V, "w": 1, "h": 2, "duration": "bad"}], "file": {"name": "x.mp4", "duration": "3"}},
        {"id": 5, "document": [], "file": {"name": "x.mp4", "width": 5, "height": 6, "duration": None}},
        {"id": 6, "document": [{"class": V, "w": 1, "h": 2, "duration": 0}], "file": {"name": "x.mp4", "duration": True}},
        {"id": 7, "file": None}]

PAIRS = [
    {"label": "ok", "video": video(10), "thumb": thumb(11)},
    {"label": "no video", "video": None, "thumb": thumb(11)},
    {"label": "video id zero", "video": video(0), "thumb": thumb(11)},
    {"label": "no thumb", "video": video(10), "thumb": None},
    {"label": "thumb before", "video": video(10), "thumb": thumb(10)},
    {"label": "not adjacent, allowed", "video": video(10), "thumb": thumb(13)},
    {"label": "not adjacent", "video": video(10), "thumb": thumb(13), "o": {"require_adjacent": True}},
    {"label": "mode video, a document", "video": video(10, native=False), "thumb": thumb(11), "o": {"destination_mode": "VIDEO"}},
    {"label": "mode video", "video": video(10), "thumb": thumb(11), "o": {"destination_mode": "VIDEO"}},
    {"label": "mode file, a video", "video": video(10), "thumb": thumb(11), "o": {"destination_mode": "FILE"}},
    {"label": "mode file", "video": video(10, native=False), "thumb": thumb(11), "o": {"destination_mode": "FILE"}},
    {"label": "mode file, no document", "video": {"id": 10, "file": {"name": "A.mp4"}}, "thumb": thumb(11), "o": {"destination_mode": "FILE"}},
    {"label": "native wanted", "video": video(10, native=False), "thumb": thumb(11)},
    {"label": "fallback, a document", "video": video(10, native=False), "thumb": thumb(11), "o": {"require_native_video": False}},
    {"label": "fallback, no media", "video": {"id": 10, "file": {"name": "A.mp4"}}, "thumb": thumb(11), "o": {"require_native_video": False}},
    {"label": "fallback, native without a document", "video": {"id": 10, "video": True, "file": {"name": "A.mp4"}}, "thumb": thumb(11),
     "o": {"require_native_video": False}},
    {"label": "source width unknown", "video": video(10), "thumb": thumb(11), "o": {"expected_source": video(1, w=0)}},
    {"label": "other mode", "video": video(10, native=False), "thumb": thumb(11), "o": {"destination_mode": "OTHER", "require_native_video": False}},
    {"label": "name", "video": video(10, "a.MP4"), "thumb": thumb(11), "o": {"expected_video_name": "A.mp4"}},
    {"label": "name differs", "video": video(10, "B.mp4"), "thumb": thumb(11), "o": {"expected_video_name": "A.mp4"}},
    {"label": "empty name given", "video": video(10, "B.mp4"), "thumb": thumb(11, "B.jpg"), "o": {"expected_video_name": ""}},
    {"label": "source matches", "video": video(10), "thumb": thumb(11), "o": {"expected_source": video(1, duration=61.5)}},
    {"label": "source width", "video": video(10), "thumb": thumb(11), "o": {"expected_source": video(1, w=1280)}},
    {"label": "source height", "video": video(10), "thumb": thumb(11), "o": {"expected_source": video(1, h=720)}},
    {"label": "source length", "video": video(10), "thumb": thumb(11), "o": {"expected_source": video(1, duration=63.0)}},
    {"label": "source unknown sizes", "video": video(10, w=0, h=0, duration=0), "thumb": thumb(11), "o": {"expected_source": video(1, w=5, h=5)}},
    {"label": "meta matches", "video": video(10), "thumb": thumb(11), "o": {"expected_meta": {"width": "1920", "height": 1080.0, "duration": "59"}}},
    {"label": "meta width", "video": video(10), "thumb": thumb(11), "o": {"expected_meta": {"width": 1280}}},
    {"label": "meta height", "video": video(10), "thumb": thumb(11), "o": {"expected_meta": {"height": 720}}},
    {"label": "meta length", "video": video(10), "thumb": thumb(11), "o": {"expected_meta": {"duration": 10.25}}},
    {"label": "meta empty", "video": video(10), "thumb": thumb(11), "o": {"expected_meta": {"width": None, "height": 0, "duration": ""}}},
    {"label": "meta not a number", "video": video(10), "thumb": thumb(11), "o": {"expected_meta": {"width": "wide"}}},
    {"label": "meta length not a number", "video": video(10), "thumb": thumb(11), "o": {"expected_meta": {"duration": "long"}}},
    {"label": "thumb a photo", "video": video(10), "thumb": thumb(11, photo=True)},
    {"label": "thumb not a document", "video": video(10), "thumb": {"id": 11, "photo": True}},
    {"label": "thumb wrong name", "video": video(10), "thumb": thumb(11, "B.jpg")},
    {"label": "thumb no name", "video": video(10), "thumb": {"id": 11, "document": [], "file": None}},
    {"label": "thumb name by the expected", "video": video(10, "Z.mp4"), "thumb": thumb(11, "A.mp4.jpg"), "o": {"expected_video_name": "Z.mp4"}},
    {"label": "thumb mismatch, expected names", "video": video(10, "My Clip.mkv"), "thumb": thumb(11, "x.jpg")},
]


class Flood(Exception):
    def __init__(self, seconds):
        super().__init__(f"A wait of {seconds} seconds is required")
        self.seconds = seconds


def raise_answer(a):
    if isinstance(a, str) and a.startswith("flood:"):
        raise Flood(int(a.split(":")[1]))
    if isinstance(a, str) and a.startswith("error:"):
        _, cls, text = a.split(":", 2)
        raise (getattr(builtins, cls, None) or type(cls, (Exception,), {}))(text)


def options(o):
    o = dict(o or {})
    if "expected_source" in o:
        o["expected_source"] = message(o["expected_source"])
    return o


def pair(case):
    try:
        ok, reason = t.verify_pair_messages(message(case["video"]), message(case["thumb"]), **options(case.get("o")))
        return {**case, "ok": ok, "reason": reason}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        return {**case, "error": [type(exc).__name__, str(exc)]}


DEST = [
    {"label": "ok", "ids": [10, 11], "answer": [video(10), thumb(11)]},
    {"label": "missing ids", "ids": [10, 0], "answer": []},
    {"label": "missing video id", "ids": [None, 11], "answer": []},
    {"label": "ids as text", "ids": ["10", "11"], "answer": [video(10), thumb(11)]},
    {"label": "id not a number", "ids": ["ten", 11], "answer": []},
    {"label": "fetch fails", "ids": [10, 11], "answer": "error:ConnectionError:reset"},
    {"label": "one answer", "ids": [10, 11], "answer": [video(10)]},
    {"label": "a single message", "ids": [10, 11], "answer": "single"},
    {"label": "not adjacent", "ids": [10, 12], "answer": [video(10), thumb(12)]},
    {"label": "not adjacent, allowed", "ids": [10, 12], "answer": [video(10), thumb(12)], "o": {"require_adjacent": False}},
]


def dest(case):
    calls = []

    async def get_messages(entity, ids=None):
        calls.append([entity.id, ids])
        a = case["answer"]
        if a == "single":
            return message(video(10))
        raise_answer(a)
        return [message(m) for m in a]

    client = SimpleNamespace(get_messages=get_messages)
    try:
        ok, reason = asyncio.run(t.verify_destination_pair(client, SimpleNamespace(id=-5), case["ids"][0], case["ids"][1], **options(case.get("o"))))
        return {**case, "calls": calls, "ok": ok, "reason": reason}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        return {**case, "calls": calls, "error": [type(exc).__name__, str(exc)]}


DELETES = [
    {"label": "gone", "ids": [1, 2], "left": [None, None]},
    {"label": "nothing to delete", "ids": [0], "left": []},
    {"label": "zero dropped", "ids": [0, 3], "left": [None]},
    {"label": "still there", "ids": [1, 2], "left": [video(1), None]},
    {"label": "an empty message", "ids": [1], "left": [video(0)]},
    {"label": "the delete fails", "ids": [1], "left": [], "delete": "error:ValueError:refused"},
    {"label": "the check fails", "ids": [1], "left": "error:ConnectionError:reset"},
    {"label": "the check fails as RuntimeError", "ids": [1], "left": "error:RuntimeError:busy"},
    {"label": "a single answer", "ids": [1], "left": "single"},
]


def delete(case):
    calls = []

    async def delete_messages(client, source, ids):
        calls.append(["delete", source.id, ids])
        if case.get("delete"):
            raise_answer(case["delete"])

    async def get_messages(entity, ids=None):
        calls.append(["get", entity.id, ids])
        a = case["left"]
        if a == "single":
            return message(video(1))
        raise_answer(a)
        return [message(m) for m in a]

    keep = t.delete_messages
    t.delete_messages = delete_messages
    try:
        asyncio.run(t.delete_source_after_verify(SimpleNamespace(get_messages=get_messages), SimpleNamespace(id=-7), case["ids"]))
        return {**case, "calls": calls, "error": None}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        return {**case, "calls": calls, "error": [type(exc).__name__, str(exc)]}
    finally:
        t.delete_messages = keep


COPIES = [
    {"label": "its own name", "thumb": thumb(5, " Pic.JPG "), "video_name": "A.mp4", "download": ["ok"], "send": [100]},
    {"label": "a photo", "thumb": {"id": 5, "photo": True, "file": {"name": None}}, "video_name": "dir/My Clip.mkv", "download": ["ok"], "send": [101]},
    {"label": "a jpeg", "thumb": thumb(5, "p.jpeg"), "video_name": "A.mp4", "download": ["ok"], "send": [106]},
    {"label": "not an image name", "thumb": thumb(5, "pic.gif"), "video_name": "A.mp4", "download": ["ok"], "send": [102]},
    {"label": "floods", "thumb": thumb(5, "p.png"), "video_name": "A.mp4", "download": ["flood:3", "ok"], "send": ["flood:2", "flood:1", 103]},
    {"label": "flood in the text", "thumb": thumb(5, "p.webp"), "video_name": "A.mp4", "download": ["error:RPCError:FLOOD_WAIT_4", "ok"], "send": [104]},
    {"label": "nothing downloaded", "thumb": thumb(5, "p.jpg"), "video_name": "A.mp4", "download": ["none"], "send": []},
    {"label": "downloaded nowhere", "thumb": thumb(5, "p.jpg"), "video_name": "A.mp4", "download": ["missing"], "send": []},
    {"label": "download fails", "thumb": thumb(5, "p.jpg"), "video_name": "A.mp4", "download": ["error:ConnectionError:reset"], "send": []},
    {"label": "send fails", "thumb": thumb(5, "p.jpg"), "video_name": "A.mp4", "download": ["ok"], "send": ["error:ValueError:bad"]},
    {"label": "no file", "thumb": {"id": 5, "document": [], "file": None}, "video_name": "", "download": ["ok"], "send": [105]},
]


def copy(case):
    events = []
    downloads = list(case["download"])
    sends = list(case["send"])

    async def download(client, message_obj, file=None, progress_callback=None):
        a = downloads.pop(0)
        events.append(["download", message_obj.id, Path(file).name, progress_callback == "THUMBNAIL DL"])
        raise_answer(a)
        if a == "none":
            return None
        if a == "missing":
            return str(Path(file).with_name("elsewhere.jpg"))
        Path(file).write_bytes(b"IMG")
        return file

    async def send_file(entity, path, force_document=False, attributes=None, progress_callback=None):
        a = sends.pop(0)
        events.append(["send", entity.id, Path(path).name, Path(path).exists(), force_document, attributes, progress_callback == "THUMBNAIL UP"])
        raise_answer(a)
        return SimpleNamespace(id=a)

    async def sleep(s):
        events.append(["sleep", s])

    keep = (t._download_media_governed, t.progress_printer, t.telethon_lazy, asyncio.sleep, builtins.print)
    t._download_media_governed = download
    t.progress_printer = lambda label: label
    t.telethon_lazy = SimpleNamespace(document_attribute_filename=lambda: (lambda name: ["filename", name]))
    asyncio.sleep = sleep
    builtins.print = lambda *a, **k: events.append(["print", " ".join(str(x) for x in a)])
    try:
        with tempfile.TemporaryDirectory() as td:
            got = asyncio.run(t.copy_thumbnail_as_document_canonical(SimpleNamespace(send_file=send_file), SimpleNamespace(id=-9), None,
                                                                     message(case["thumb"]), case["video_name"], td))
            left = sorted(p.name for p in Path(td).iterdir())
        result = {"ok": got.id}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": [type(exc).__name__, str(exc)]}
        left = None
    finally:
        t._download_media_governed, t.progress_printer, t.telethon_lazy, asyncio.sleep, builtins.print = keep
    return {**case, **result, "events": events, "left": left}


def build() -> str:
    data = {
        "signatures": [{"message": m, "signature": t._telegram_video_signature(message(m))} for m in SIGS],
        "pairs": [pair(c) for c in PAIRS],
        "destinations": [dest(c) for c in DEST],
        "deletes": [delete(c) for c in DELETES],
        "copies": [copy(c) for c in COPIES],
    }
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_router_verify_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
