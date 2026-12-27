"""Record the smart video router's scan, records, classification, dry run and state defaults (`media_manager/mm_smart_router.py`:
`image_message`, `effective_orientation`, `streamable_status`, `source_video_record`, `scan_source_router`, `classify_record`,
`classification_label`, `print_router_dry_run`, `load_router_state`) for `ax_telegram::smart_router`.

Messages are Telethon-like stand-ins: Telegram's video and photo flags, a document with typed attributes (a video attribute's size,
rotation and streaming flag), the file's name, type, size and picture size, the media's own attributes and the date. Recorded: each
message's record and classification, whole scans with what they print, dry runs over saved states, and the state's defaults.

`crates/ax-telegram/tests/smart_router.rs` replays them.

    python tools/parity/gen_smart_router_vectors.py            # rewrite the cases
    python tools/parity/gen_smart_router_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import datetime as dt
import json
import random
import sys
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "smart_router_cases.json"

from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

TYPES = {}
FIELDS = ("w", "h", "rotation", "supports_streaming")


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
        for k in ("width", "height"):
            if k in f:
                setattr(file, k, f[k])
    media = SimpleNamespace(document=SimpleNamespace(attributes=[attr(a) for a in spec.get("media", [])]))
    date = dt.datetime.fromisoformat(spec["date"]) if spec.get("date") else None
    return SimpleNamespace(id=spec["id"], video=object() if spec.get("video") else None, photo=object() if spec.get("photo") else None,
                           document=doc, file=file, media=media, date=date)


def describe(spec):
    m = message(spec)
    out = {"image": t.image_message(m), "video_candidate": t.video_candidate_message(m)}
    if out["video_candidate"]:
        rec = t.source_video_record(m)
        out["record"] = rec
        out["orientation"] = list(t.effective_orientation(m))
        out["category"] = t.classify_record(rec)
        out["label"] = t.classification_label(rec)
    return out


V = "DocumentAttributeVideo"


def video(mid, name, w=1920, h=1080, streaming=True, native=True, **extra):
    a = {"class": V, "w": w, "h": h}
    if streaming is not None:
        a["supports_streaming"] = streaming
    spec = {"id": mid, "video": native, "document": [a], "file": {"name": name, "mime": "video/mp4", "size": 1000 + mid},
            "date": "2024-01-02T03:04:05+00:00"}
    spec.update(extra)
    return spec


def image(mid, name, mime="image/jpeg"):
    return {"id": mid, "document": [{"class": "DocumentAttributeFilename"}], "file": {"name": name, "mime": mime, "size": 10}}


def photo(mid):
    return {"id": mid, "photo": True, "file": {"name": None, "mime": "image/jpeg", "size": 5}}


MESSAGES = [
    video(1, "Clip.mp4"),
    video(2, "Tall.mp4", w=720, h=1280),
    video(3, "Rotated.mp4", w=1920, h=1080, rotation=90, document=[{"class": V, "w": 1920, "h": 1080, "rotation": 90, "supports_streaming": True}]),
    video(4, "NoFlag.mp4", streaming=None),
    video(5, "NoFlag.mkv", streaming=None),
    video(6, "NoFlag.MOV", streaming=None),
    video(7, "Flagged.mkv", streaming=False),
    video(8, "Doc.mp4", native=False),
    video(9, "Square.mp4", w=500, h=500),
    {"id": 10, "video": True, "document": [], "file": {"name": "nodims.mp4", "mime": "video/mp4", "size": 1, "width": 0, "height": 300}},
    {"id": 11, "video": True, "document": [], "file": {"name": "filedims.m4v", "mime": "video/mp4", "width": 300, "height": 600}},
    {"id": 12, "video": True, "document": [], "file": None, "media": [{"class": "X", "w": 10, "h": 20, "supports_streaming": "yes"}]},
    {"id": 13, "document": [{"class": V, "w": 1, "h": 2}], "file": {"name": "x.bin", "mime": "application/octet-stream"}},
    image(14, "pic.JPG", mime=""),
    image(15, "pic.tiff", mime="image/tiff"),
    image(16, "notes.txt", mime="text/plain"),
    photo(17),
    {"id": 18, "file": {"name": "x.jpg", "mime": "image/jpeg"}},
    {"id": 19, "video": True, "document": [{"class": V, "w": 0, "h": 0}], "file": {"name": "", "mime": "video/mp4"}, "date": None},
    {"id": 20, "video": True, "document": [{"class": V, "w": "640", "h": "x", "supports_streaming": 1}], "file": {"name": "odd.mp4", "mime": "video/mp4"}},
]

SCANS = [
    {"label": "empty", "messages": []},
    {"label": "exact names and the next message", "messages": [
        video(1, "A.mp4"), image(2, "A.jpg"), video(3, "B.mp4"), photo(4), video(5, "C.mp4"), image(7, "C.mp4.jpg"),
        video(8, "D.mp4"), image(30, "D.jpg"), None, image(31, "lost.jpg")]},
    {"label": "the nearest exact name wins", "messages": [
        video(1, "E.mp4"), video(2, "E.mp4"), image(3, "e.jpg"), image(4, " E_mp4.JPG ")]},
    {"label": "the next message goes to the newest", "messages": [
        video(1, "F.mp4"), video(2, "G.mp4"), image(3, "unrelated.jpg"), image(4, "unrelated.jpg")]},
    {"label": "beyond the look-ahead", "messages": [video(1, "H.mp4"), {"id": 11, "text": "x"}, image(12, "H.jpg"), video(20, "I.mp4"),
                                                    image(30, "I.jpg")]},
    {"label": "a taken video", "messages": [video(1, "J.mp4"), image(2, "J.jpg"), image(3, "J.jpg")]},
    {"label": "a video that looks like a picture", "messages": [
        video(1, "B.mp4"), {"id": 2, "document": [{"class": V, "w": 1, "h": 1}], "file": {"name": "B.jpg", "mime": "image/jpeg"}}]},
    {"label": "ids out of order", "messages": [video(20, "P.mp4"), video(5, "Q.mp4"), image(6, "Q.jpg")]},
    {"label": "odd sizes", "messages": [MESSAGES[9], MESSAGES[18], MESSAGES[19], video(30, "Fine.mp4")]},
]


def random_scan(seed, n):
    rng = random.Random(seed)
    out, mid = [], 0
    for _ in range(n):
        mid += rng.choice([1, 1, 1, 2, 5, 12])
        r = rng.random()
        name = rng.choice(["K", "L", "M", "N"])
        if r < 0.4:
            out.append(video(mid, f"{name}.mp4", w=rng.choice([1920, 720]), h=rng.choice([1080, 1280]),
                             streaming=rng.choice([True, False, None]), native=rng.random() < 0.8))
        elif r < 0.75:
            out.append(image(mid, rng.choice([f"{name}.jpg", f"{name}.mp4.jpg", "other.jpg"])))
        elif r < 0.9:
            out.append(photo(mid))
        elif r < 0.95:
            out.append(None)
        else:
            out.append({"id": mid, "text": "x"})
    return {"label": f"random {seed}", "messages": out}


ODD = len(SCANS) - 1
SCANS += [random_scan(seed, n) for seed, n in [(1, 40), (2, 120)]]

DESTS = {"MAIN_STREAMABLE": {"id": -1, "title": "Main"}, "MISSING_THUMBNAIL": {"id": -2, "title": None, "username": "missing"},
         "VERTICAL": {"id": -3, "title": "Vertical"}, "NON_STREAMABLE_FILE": {"id": -4}}

STATES = [None, {}, {"items": {"1": {"status": "COMPLETE"}, "3": {"status": "ERROR"}, "5": {}}}, {"items": {"1": {"status": 7}}},
          {"items": {"1": {"status": None}, "2": {"status": True}}},
          {"items": []}, {"items": {"1": 5}}, {"items": None}, [], "x"]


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
        records, stats = asyncio.run(t.scan_source_router(Client(), None))
    finally:
        t.time, builtins.print = keep
    return {**case, "messages": [None if m is None else {**m, **describe(m)} for m in case["messages"]], "lines": lines,
            "records": records, "stats": stats}


def dry_run(records, state, stats):
    lines = []
    keep = builtins.print
    builtins.print = lambda *a, **k: lines.append(" ".join(str(x) for x in a))
    dests = {role: SimpleNamespace(id=d["id"], title=d.get("title"), username=d.get("username")) for role, d in DESTS.items()}
    try:
        t.print_router_dry_run(records, state, dests, stats)
        error = None
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        error = [type(exc).__name__, str(exc)]
    finally:
        builtins.print = keep
    return {"state": state, "lines": lines, "error": error}


def router_state(saved):
    keep = t.load_json
    t.load_json = lambda path, default: default if saved is None else json.loads(json.dumps(saved))
    try:
        return {"saved": saved, "state": t.load_router_state()}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        return {"saved": saved, "error": [type(exc).__name__, str(exc)]}
    finally:
        t.load_json = keep


def build() -> str:
    scans = [scan(c) for c in SCANS]
    big = scans[-1]
    data = {
        "messages": [{**m, **describe(m)} for m in MESSAGES],
        "scans": scans,
        "destinations": DESTS,
        "dry_runs": [dry_run(big["records"], s, big["stats"]) for s in STATES if isinstance(s, dict)]
        + [dry_run(scans[1]["records"], s, scans[1]["stats"]) for s in STATES if not isinstance(s, dict)]
        + [dry_run(scans[ODD]["records"], {}, scans[ODD]["stats"])],
        "dry_run_scan": [len(scans) - 1] * sum(isinstance(s, dict) for s in STATES) + [1] * sum(not isinstance(s, dict) for s in STATES)
        + [ODD],
        "states": [router_state(s) for s in STATES],
    }
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_smart_router_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
