"""Record the duplicate finder's full-channel scan (`media_manager/mm_channel_organizer.py`, "Duplicate scan") for
`ax_telegram::duplicate_scan`.

Messages are Telethon-like stand-ins: a photo with its size, a document with its type and attributes, Telegram's video with its own
attributes and size, the file's name and size. Each message's `is_video_message` is recorded with it (the Rust scan takes it as
given). Recorded: the names, plain keys and signatures of every message, then whole scans (what they print, their pairs, actions and
counts) over hand-made channels and over seeded random ones.

Python tried a video's candidate names in a set's order, so the scans are recorded under several hash seeds and must agree.

`crates/ax-telegram/tests/duplicate_scan.rs` replays them.

    python tools/parity/gen_duplicate_scan_vectors.py            # rewrite the cases
    python tools/parity/gen_duplicate_scan_vectors.py --check    # fail when they are out of date (CI)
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

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "duplicate_scan_cases.json"

from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402


class DocumentAttributeVideo:
    pass


class DocumentAttributeImageSize:
    pass


class DocumentAttributeFilename:
    pass


def attr(spec):
    cls = {"video": DocumentAttributeVideo, "image": DocumentAttributeImageSize}.get(spec.get("kind"), DocumentAttributeFilename)
    a = cls()
    for k in ("w", "h", "duration"):
        if k in spec:
            setattr(a, k, spec[k])
    return a


def message(spec):
    photo = SimpleNamespace(w=spec["photo"][0], h=spec["photo"][1]) if spec.get("photo") else None
    doc = spec.get("document")
    document = SimpleNamespace(mime_type=doc["mime"], attributes=[attr(a) for a in doc.get("attributes", [])]) if doc else None
    vid = spec.get("video")
    video = SimpleNamespace(attributes=[attr(a) for a in vid.get("attributes", [])], w=vid.get("w", 0), h=vid.get("h", 0),
                            duration=vid.get("duration", 0)) if vid else None
    file = SimpleNamespace(name=spec.get("name", ""), size=spec.get("size", 0), mime_type=doc["mime"] if doc else "")
    return SimpleNamespace(id=spec["id"], photo=photo, document=document, video=video, file=file, media=None)


def describe(spec):
    m = message(spec)
    vsig = t.dup_video_signature(m)
    tsig = t.dup_thumbnail_signature(m)
    return {
        "is_video": bool(t.is_video_message(m)),
        "is_thumbnail": t.dup_is_thumbnail_message(m),
        "safe_video_name": t.dup_safe_video_name(m),
        "thumbnail_name": t.dup_thumbnail_name(m),
        "video_signature": [vsig[0], vsig[1], vsig[2], vsig[3], f"{vsig[4]:.2f}"],
        "thumbnail_signature": list(tsig),
    }


def vdoc(w, h, duration, mime="video/mp4"):
    return {"mime": mime, "attributes": [{"kind": "video", "w": w, "h": h, "duration": duration}]}


IMG = {"mime": "image/jpeg", "attributes": [{"kind": "image", "w": 320, "h": 180}]}

MESSAGES = [
    {"id": 1, "name": "Clip.mp4", "size": 1000, "document": vdoc(1920, 1080, 12.345)},
    {"id": 2, "name": "Clip.jpg", "size": 50, "document": IMG},
    {"id": 3, "photo": [800, 600], "size": 70},
    {"id": 4, "photo": [0, 0]},
    {"id": 5, "name": "", "size": 9, "document": vdoc(1, 2, 3.0)},
    {"id": 6, "name": "weird.bin", "document": {"mime": "application/octet-stream", "attributes": [{"kind": "video", "w": 4, "h": 5}]}},
    {"id": 7, "name": "a.PNG", "document": {"mime": "application/octet-stream"}},
    {"id": 8, "name": "b.gif", "document": {"mime": ""}},
    {"id": 9, "name": "c.tiff", "document": {"mime": ""}},
    {"id": 10, "name": "d.jpg", "document": {"mime": "video/mp4"}},
    {"id": 11, "name": "e.txt", "document": {"mime": "Image/PNG"}},
    {"id": 12, "name": "Movie_THUMBNAIL.jpg", "document": IMG},
    {"id": 13, "name": "Movie - Poster.webp", "document": IMG},
    {"id": 14, "name": "Movie.preview", "document": {"mime": "text/plain"}},
    {"id": 15, "name": "dir/sub/Ünïcode Name!.mkv", "document": vdoc(10, 10, 0)},
    {"id": 16, "name": "x.mp4.thumb\n", "document": {"mime": "image/jpeg"}},
    {"id": 17, "name": "plain", "video": {"w": 640, "h": 360, "duration": 2.005}, "document": {"mime": "video/mp4"}},
    {"id": 18, "name": "v.mov", "document": {"mime": "video/quicktime", "attributes": []},
     "video": {"attributes": [{"kind": "video", "w": 7, "h": 8, "duration": 9.999}], "w": 1, "h": 1, "duration": 1}},
    {"id": 19, "name": "multi.mp4", "document": {"mime": "video/mp4", "attributes": [
        {"kind": "video", "w": 100, "h": 200, "duration": 5}, {"kind": "filename"}, {"kind": "image", "w": 0, "h": 0}]},
     "video": {"w": 50, "h": 60, "duration": 7}},
    {"id": 20, "name": "durations.mp4", "document": {"mime": "video/mp4", "attributes": [{"kind": "video", "duration": 4.5}, {"kind": "x", "w": 3, "h": 4}]}},
    {"id": 21, "name": "imgdoc.jpg", "document": {"mime": "image/jpeg", "attributes": [{"kind": "filename"}, {"kind": "image", "w": 9, "h": 9}, {"kind": "image", "w": 1, "h": 1}]}},
    {"id": 22, "name": ".mp4", "document": vdoc(1, 1, 1)},
    {"id": 23, "name": "clip.", "document": vdoc(1, 1, 1)},
    {"id": 24},
    {"id": 25, "name": "neg.mp4", "document": vdoc(1, 1, -0.001)},
    {"id": 26, "name": "half.mp4", "document": vdoc(1, 1, 2.675)},
    {"id": 27, "name": "twolengths.mp4", "document": {"mime": "video/mp4", "attributes": [{"kind": "video", "w": 1, "h": 1, "duration": 3},
     {"kind": "video", "w": 2, "h": 2, "duration": 5}]}},
]

NORMALIZE = ["", "Clip.MP4", "Clip_thumbnail.jpg", "clip-thumb", "clip  Preview.png", "clip.poster.jpeg", "thumbthumb", "x.verylongext",
             "x.ab12", "a\n", "a.mp4\n", "a thumb\n", "ÄBC_def", "dir/file.jpg", "...", "_thumbnail", "name.thumbnail.jpg"]

SCANS = [
    {"label": "empty", "messages": []},
    {"label": "one pair, no duplicate", "messages": [
        {"id": 1, "name": "A.mp4", "size": 10, "document": vdoc(1, 2, 3)},
        {"id": 2, "name": "A.jpg", "size": 1, "document": IMG}]},
    {"label": "duplicate pairs, keep newest", "messages": [
        {"id": 1, "name": "A.mp4", "size": 10, "document": vdoc(1, 2, 3)},
        {"id": 2, "name": "A.jpg", "size": 1, "document": IMG},
        {"id": 5, "name": "A.mp4", "size": 10, "document": vdoc(1, 2, 3)},
        {"id": 6, "name": "A.jpg", "size": 1, "document": IMG},
        {"id": 9, "name": "A.mp4", "size": 10, "document": vdoc(1, 2, 3)},
        {"id": 10, "name": "A.jpg", "size": 1, "document": IMG}]},
    {"label": "lone duplicate videos and pictures", "messages": [
        {"id": 1, "name": "B.mp4", "size": 10, "document": vdoc(1, 2, 3)},
        {"id": 3, "name": "B.mp4", "size": 10, "document": vdoc(1, 2, 3)},
        {"id": 4, "name": "B.mp4", "size": 11, "document": vdoc(1, 2, 3)},
        {"id": 6, "name": "Z.jpg", "size": 5, "document": IMG},
        {"id": 8, "name": "Z.jpg", "size": 5, "document": IMG},
        {"id": 9, "photo": [1, 1], "size": 3},
        {"id": 11, "photo": [1, 1], "size": 3},
        {"id": 12, "text": "a message without media"}]},
    {"label": "photos pair by the next message", "messages": [
        {"id": 1, "name": "C.mp4", "size": 10, "document": vdoc(1, 2, 3)},
        {"id": 2, "photo": [5, 5], "size": 3},
        {"id": 3, "name": "C.mp4", "size": 10, "document": vdoc(1, 2, 3)},
        {"id": 4, "photo": [5, 5], "size": 3}]},
    {"label": "the nearest named thumbnail", "messages": [
        {"id": 1, "name": "D_thumb.jpg", "size": 1, "document": IMG},
        {"id": 5, "name": "D.mp4", "size": 10, "document": vdoc(1, 2, 3)},
        {"id": 6, "name": "D.jpg", "size": 1, "document": IMG},
        {"id": 20, "name": "D.mp4", "size": 10, "document": vdoc(1, 2, 3)},
        {"id": 40, "name": "D_mp4.jpg", "size": 2, "document": IMG}]},
    {"label": "a pair duplicate also a video duplicate", "messages": [
        {"id": 1, "name": "E.mp4", "size": 10, "document": vdoc(1, 2, 3)},
        {"id": 2, "name": "E.jpg", "size": 1, "document": IMG},
        {"id": 3, "name": "E.mp4", "size": 10, "document": vdoc(1, 2, 3)},
        {"id": 4, "name": "E.mp4", "size": 10, "document": vdoc(1, 2, 3)},
        {"id": 5, "name": "E.jpg", "size": 1, "document": IMG}]},
    {"label": "out of order ids", "messages": [
        {"id": 30, "name": "F.mp4", "size": 10, "document": vdoc(1, 2, 3)},
        {"id": 10, "name": "F.mp4", "size": 10, "document": vdoc(1, 2, 3)},
        {"id": 31, "name": "F.png", "size": 1, "document": IMG},
        {"id": 11, "name": "F.png", "size": 1, "document": IMG}]},
    {"label": "videos sent as files", "messages": [
        {"id": 1, "name": "G.bin", "size": 10, "document": {"mime": "application/octet-stream", "attributes": [{"kind": "video", "w": 1, "h": 1}]}},
        {"id": 2, "name": "G.bin.jpg", "size": 1, "document": IMG},
        {"id": 3, "name": "G.bin", "size": 10, "document": {"mime": "application/octet-stream", "attributes": [{"kind": "video", "w": 1, "h": 1}]}},
        {"id": 4, "name": "G.bin.jpg", "size": 1, "document": IMG}]},
]

SCANS.append({"label": "over a thousand messages", "messages": [{"id": i, "text": "x"} for i in range(1, 1003)]
              + [{"id": 2000, "name": "I.mp4", "size": 1, "document": vdoc(1, 1, 1)}]})

NAME_POOL = ["Alpha.mp4", "Beta.mkv", "Gamma.mp4", "alpha.MP4", "Delta"]
THUMB_POOL = ["Alpha.jpg", "Beta.jpg", "Beta_mkv.jpg", "gamma_thumbnail.png", "Delta.jpg", "Alpha.mp4.jpg", "", None]


def random_scan(seed, n):
    rng = random.Random(seed)
    messages = []
    mid = 0
    for _ in range(n):
        mid += rng.choice([1, 1, 1, 2, 3])
        r = rng.random()
        if r < 0.45:
            name = rng.choice(NAME_POOL)
            messages.append({"id": mid, "name": name, "size": rng.choice([10, 10, 20]),
                             "document": vdoc(rng.choice([1, 2]), 2, rng.choice([3.0, 3.001, 4.0]))})
        elif r < 0.9:
            name = rng.choice(THUMB_POOL)
            if name is None:
                messages.append({"id": mid, "photo": [rng.choice([1, 2]), 1], "size": rng.choice([3, 4])})
            else:
                messages.append({"id": mid, "name": name, "size": rng.choice([1, 2]), "document": IMG})
        else:
            messages.append({"id": mid, "text": "words"})
    return {"label": f"random {seed}", "messages": messages}


SCANS += [random_scan(seed, n) for seed, n in [(1, 30), (2, 60), (3, 120), (4, 160)]]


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
        got = asyncio.run(t.duplicate_scan(Client(), None))
    finally:
        t.time, builtins.print = keep

    def ref(m):
        return None if m is None else m.id

    return {
        "label": case["label"],
        # a long channel records only what the scan takes as given
        "messages": [{**m, **describe(m)} if len(case["messages"]) <= 500 else {**m, "is_video": describe(m)["is_video"]}
                     for m in case["messages"]],
        "lines": lines,
        "videos": [m.id for m in got["videos"]],
        "thumbnails": [m.id for m in got["thumbnails"]],
        "pairs": [[v, th.id] for v, th in got["pairs"].items()],
        "actions": [{"kind": a["type"], "message_ids": a["message_ids"], "video": ref(a["video"]), "thumbnail": ref(a["thumbnail"]),
                     "reason": a["reason"]} for a in got["actions"]],
        "stats": got["stats"],
    }


def build() -> str:
    data = {
        "messages": [{**m, **describe(m)} for m in MESSAGES],
        "normalize": [[v, t.dup_normalize_text(v), t.dup_canonical_key(v)] for v in NORMALIZE],
        "scans": [scan(c) for c in SCANS],
    }
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    if os.environ.get("AX_DUP_SCAN_CHILD"):
        sys.stdout.write(build())
        return
    text = build()
    for seed in ("0", "1", "12345"):
        other = subprocess.run([sys.executable, __file__], env={**os.environ, "AX_DUP_SCAN_CHILD": "1", "PYTHONHASHSEED": seed},
                               capture_output=True, text=True, encoding="utf-8", check=True).stdout
        if other != text:
            sys.exit(f"the scan depends on the hash seed ({seed}): change the cases")
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_duplicate_scan_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
