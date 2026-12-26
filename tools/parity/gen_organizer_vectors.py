"""Record the channel organizer's names, state and full-channel audit (`media_manager/mm_channel_organizer.py`, with the
`mm_smart_router.py` name helpers it uses) for `ax_telegram::organizer`.

Messages are Telethon-like stand-ins: Telegram's video and photo flags, a document with typed attributes, and the file's name and
type. Recorded: every message's classification and names, plain names and thumbnail-name matches, the state file's loading, and whole
audits (what they print, their matches, missing videos and orphans) over hand-made channels and seeded random ones.

Python tried a video's candidate names in a set's order, so the audits are recorded under several hash seeds and must agree.

`crates/ax-telegram/tests/organizer.rs` replays them.

    python tools/parity/gen_organizer_vectors.py            # rewrite the cases
    python tools/parity/gen_organizer_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import json
import os
import random
import subprocess
import sys
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "organizer_cases.json"

from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

ATTR_TYPES = {name: type(name, (), {}) for name in ("DocumentAttributeVideo", "DocumentAttributeFilename", "DocumentAttributeImageSize")}


def message(spec):
    if spec is None:
        return None
    doc = None
    if spec.get("document") is not None:
        doc = SimpleNamespace(attributes=[ATTR_TYPES[a]() for a in spec["document"]])
    file = None
    if spec.get("file") is not None:
        file = SimpleNamespace(name=spec["file"].get("name"), mime_type=spec["file"].get("mime"))
    return SimpleNamespace(id=spec["id"], video=object() if spec.get("video") else None, photo=object() if spec.get("photo") else None,
                           document=doc, file=file)


def describe(spec):
    m = message(spec)
    return {
        "video_candidate": t.video_candidate_message(m),
        "thumbnail_document": t.organizer_is_thumbnail_document(m),
        "thumbnail_candidate": t.organizer_thumbnail_candidate(m),
        "image_filename": t.organizer_image_filename(m),
        "mime": t.message_mime_local(m),
        "safe_video_name": t.safe_video_name(m),
    }


def f(name=None, mime=None):
    return {"name": name, "mime": mime}


MESSAGES = [
    {"id": 1, "video": True, "document": ["DocumentAttributeVideo"], "file": f("Clip.mp4", "video/mp4")},
    {"id": 2, "document": ["DocumentAttributeFilename"], "file": f(" Clip.jpg ", "image/jpeg")},
    {"id": 3, "photo": True, "file": f(None, "image/jpeg")},
    {"id": 4, "photo": True, "document": [], "file": f("p.jpg", "image/jpeg")},
    {"id": 5, "document": [], "file": f("a.BIN", "Video/X-Matroska")},
    {"id": 6, "document": ["DocumentAttributeVideo"], "file": f("a.bin", "application/octet-stream")},
    {"id": 7, "document": [], "file": f("Movie.MKV", "application/octet-stream")},
    {"id": 8, "document": [], "file": f("pic.GIF", "")},
    {"id": 9, "document": [], "file": f("", "image/png")},
    {"id": 10, "document": [], "file": f("notes.txt", "text/plain")},
    {"id": 11, "document": [], "file": None},
    {"id": 12, "file": f("x.mp4", "video/mp4")},
    {"id": 13, "document": [], "file": f(None, None)},
    {"id": 14, "document": ["DocumentAttributeImageSize"], "file": f("shot.tiff", "application/octet-stream")},
    {"id": 15, "video": True, "file": None},
    {"id": 16, "document": [], "file": f("dir/x.webp", None)},
]

KEYS = ["", "  ", "Clip.mp4", "Clip.mp4.jpg", "Clip_mp4.jpg", "clip.jpg", "Clip - Thumbnail.JPEG", "clip_thumb.png", "clip.mkv.poster.jpg",
        "a/b/Clip.mp4", "Clip.preview", "x.verylong", "x.ab", "Ünïcode Name.mp4", "clip.mpeg2", "clip mpeg2.jpg", "...", "__a__b__",
        "clip\n.jpg", "clip thumb\n.jpg", "clip.ts.jpg", "clip.mp4 .jpg", "x.abcde", "x.abcdef"]

NORM = ["", " A.JPG ", "a.jpg.jpg", "a b-c.jpg", "a.png", "__x__", "Ü.jpg"]

MATCHES = [
    ("Clip.mp4", "Clip.mp4.jpg"), ("Clip.mp4", "clip.jpg"), ("Clip.mp4", "Clip_mp4.jpg"), ("Clip.mp4", "clip mp4.jpg"),
    ("Clip.mp4", "Clip"), ("Clip.mp4", "Other.jpg"), ("Clip.mp4", ""), ("Clip.mp4", "Clip - thumbnail.png"),
    ("My Video.mkv", "my_video.jpg"), ("My Video.mkv", "My-Video_mkv.jpg"), ("a/b/c.mp4", "c.jpg"), ("x.mp4", "x.mp4.png"),
    ("telegram_5.mp4", "telegram_5.jpg"), ("clip.mpeg2", "clip.mpeg2.jpg"), ("clip.mpeg2", "clip_mpeg.jpg"), ("Clip.mp4", "   "),
    ("", "a.jpg"), ("clip.MP4", "clip_MP4.jpg"), ("....mp4", "..."),
]

STATES = [None, [], "text", {}, {"version": 1}, {"items": {"a": 1}, "extra": True}, {"version": 2, "items": {}, "orphan_items": {"x": {}}}]


def doc_video(mid, name):
    return {"id": mid, "video": True, "document": ["DocumentAttributeVideo"], "file": f(name, "video/mp4")}


def doc_image(mid, name):
    return {"id": mid, "document": ["DocumentAttributeFilename"], "file": f(name, "image/jpeg")}


def photo(mid):
    return {"id": mid, "photo": True, "file": f(None, "image/jpeg")}


SCANS = [
    {"label": "empty", "messages": []},
    {"label": "named and next", "messages": [
        doc_video(1, "A.mp4"), doc_image(2, "A.jpg"), doc_video(3, "B.mp4"), photo(4), doc_video(5, "C.mp4"), {"id": 6, "file": None},
        doc_image(7, "C.mp4.jpg"), doc_video(9, "D.mp4"), doc_image(20, "orphan.jpg"), photo(21), None, doc_video(30, "E.mp4")]},
    {"label": "the nearest of several", "messages": [
        doc_image(1, "F.jpg"), doc_video(10, "F.mp4"), doc_image(12, "F_mp4.jpg"), doc_video(30, "F.mp4"), doc_image(50, "F.mp4.jpg")]},
    {"label": "a taken picture is not reused", "messages": [
        doc_video(1, "G.mp4"), doc_video(2, "G.mp4"), doc_image(3, "G.jpg")]},
    {"label": "an image without a name pairs only as the next message", "messages": [
        doc_video(1, "H.mp4"), {"id": 2, "document": [], "file": f("", "image/png")}, doc_video(5, "I.mp4"),
        {"id": 9, "document": [], "file": f("", "image/png")}]},
    {"label": "plain names", "messages": [
        doc_video(1, "My Movie (2020).mkv"), doc_image(9, "my_movie_2020_thumbnail.jpg"), doc_video(10, "Other.mp4"),
        doc_image(40, "Other - Poster.png")]},
    {"label": "videos sent as files", "messages": [
        {"id": 1, "document": [], "file": f("K.mkv", "application/octet-stream")}, doc_image(2, "K.jpg"),
        {"id": 3, "document": ["DocumentAttributeVideo"], "file": f("L.bin", "application/octet-stream")}, doc_image(4, "L.bin.jpg")]},
]

NAMES = ["Alpha.mp4", "Beta.mkv", "gamma.mp4", "Delta", None]
IMAGES = ["Alpha.jpg", "Alpha.mp4.jpg", "Beta_mkv.jpg", "beta.jpg", "gamma thumb.png", "Delta.jpg", "other.jpg", ""]


def random_scan(seed, n):
    rng = random.Random(seed)
    out, mid = [], 0
    for _ in range(n):
        mid += rng.choice([1, 1, 1, 2, 4])
        r = rng.random()
        if r < 0.4:
            name = rng.choice(NAMES)
            out.append(doc_video(mid, name) if name else {"id": mid, "video": True, "file": f(None, "video/mp4")})
        elif r < 0.75:
            out.append(doc_image(mid, rng.choice(IMAGES)))
        elif r < 0.9:
            out.append(photo(mid))
        elif r < 0.95:
            out.append(None)
        else:
            out.append({"id": mid, "file": None})
    return {"label": f"random {seed}", "messages": out}


SCANS += [random_scan(seed, n) for seed, n in [(1, 40), (2, 90), (3, 160)]]


def scan(case):
    lines = []
    clock = iter([float(i) * 0.5 for i in range(100000)])
    msgs = [message(m) for m in case["messages"]]

    class Client:
        async def iter_messages(self, source, reverse=False):
            assert reverse
            for m in msgs:
                yield m

    keep = (t.time, builtins.print)
    t.time = SimpleNamespace(monotonic=lambda: next(clock))
    builtins.print = lambda *a, end="\n", flush=False: lines.append([" ".join(str(x) for x in a), end])
    try:
        got = asyncio.run(t.organizer_scan_full_channel(Client(), None))
    finally:
        t.time, builtins.print = keep

    def ids(items):
        return [m.id for m in items]

    return {
        "label": case["label"],
        "messages": [None if m is None else {**m, **describe(m)} for m in case["messages"]],
        "lines": lines,
        "videos": ids(got["videos"]),
        "images": ids(got["images"]),
        "matches": [[v, m.id] for v, m in got["matches"].items()],
        "missing": ids(got["missing"]),
        "orphan_named_docs": ids(got["orphan_named_docs"]),
        "orphan_photos": ids(got["orphan_photos"]),
        "orphan_images": ids(got["orphan_images"]),
        "stats": got["stats"],
    }


def state_load(saved):
    keep = t.load_json
    t.load_json = lambda path, default: default if saved is None else json.loads(json.dumps(saved))
    try:
        return t.organizer_state_load()
    finally:
        t.load_json = keep


def build() -> str:
    data = {
        "messages": [{**m, **describe(m)} for m in MESSAGES],
        "keys": [[k, t.organizer_canonical_key(k)] for k in KEYS],
        "normalized": [[k, t.normalized_thumbnail_filename(k)] for k in NORM],
        "matches": [[v, i, t.thumbnail_filename_matches(v, i), t.organizer_thumbnail_matches(v, i)] for v, i in MATCHES],
        "states": [[s, state_load(s)] for s in STATES],
        "scans": [scan(c) for c in SCANS],
    }
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    if os.environ.get("AX_ORGANIZER_CHILD"):
        sys.stdout.write(build())
        return
    text = build()
    for seed in ("0", "1", "12345"):
        other = subprocess.run([sys.executable, __file__], env={**os.environ, "AX_ORGANIZER_CHILD": "1", "PYTHONHASHSEED": seed},
                               capture_output=True, text=True, encoding="utf-8", check=True).stdout
        if other != text:
            sys.exit(f"the audit depends on the hash seed ({seed}): change the cases")
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_organizer_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
