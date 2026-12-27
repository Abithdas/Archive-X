"""Record the vertical mover's source scan (`media_manager/mm_vertical_mover.py`: `vertical_mobile_is_candidate`,
`is_document_video_message`, `vertical_mobile_scan`; `is_transient_telegram_connection_error`; `media_utils.is_video_message`) for
`ax_telegram::mover_scan`.

A scripted fake client gives windows of messages and fails where each case says (a dropped connection, a FloodWait, any other
error); the clock moves a fixed step per reading.

`crates/ax-telegram/tests/mover_scan.rs` replays them.

    python tools/parity/gen_mover_scan_vectors.py            # rewrite the cases
    python tools/parity/gen_mover_scan_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import json
import sys
import time
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "mover_scan_cases.json"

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
    f = spec.get("file")
    file = None
    if f is not None:
        file = SimpleNamespace(name=f.get("name"), mime_type=f.get("mime"), size=f.get("size", 0))
        for k in ("width", "height"):
            if k in f:
                setattr(file, k, f[k])
    doc = None
    if spec.get("document") is not None:
        doc = SimpleNamespace(attributes=[attr(a) for a in spec["document"]], mime_type=(f or {}).get("mime"))
    media = None
    if spec.get("media"):
        media = SimpleNamespace(document=SimpleNamespace(attributes=[attr(a) for a in spec["media"]], mime_type=(f or {}).get("mime")))
    return SimpleNamespace(id=spec["id"], video=object() if spec.get("video") else None, photo=None, document=doc, file=file, media=media)


VA = "DocumentAttributeVideo"


def vid(mid, w=1080, h=1920, native=True, name=None, mime="video/mp4", rotation=0, attrs=True):
    document = [{"class": VA, "w": w, "h": h, "rotation": rotation}] if attrs else [{"class": "DocumentAttributeFilename"}]
    return {"id": mid, "video": native, "document": document, "file": {"name": name or f"v{mid}.mp4", "mime": mime, "size": 1000}}


MESSAGES = [
    vid(1), vid(2, 1920, 1080), vid(3, native=False, name="f3.mkv", mime="application/octet-stream"),
    vid(4, native=False, w=720, h=1280, name="doc4.bin", mime="application/octet-stream"),
    vid(5, native=False, w=0, h=0, name="nodims.mov"), vid(6, w=1920, h=1080, rotation=90), None,
    {"id": 8, "photo": True}, {"id": 9, "document": [{"class": "DocumentAttributeFilename"}], "file": {"name": "notes.txt", "mime": "text/plain"}},
    vid(10, native=False, w=600, h=900, name="weird.dat", mime="", attrs=True),
    vid(11, native=False, name="x.MP4", mime="APPLICATION/X", attrs=False),
    {"id": 12, "media": [{"class": VA, "w": 100, "h": 200}], "file": {"name": "m.bin", "mime": ""}},
    {"id": 13, "document": [{"class": "DocumentAttributeFilename"}], "file": {"name": " clip.webm ", "mime": " Video/WebM "}},
    {"id": 14, "document": [{"class": VA, "w": 300, "h": 500}], "file": {"name": "y.mp4", "mime": "video/mp4", "width": 1, "height": 9}},
    {"id": 15, "document": [{"class": "DocumentAttributeFilename"}], "file": {"name": "a.bin", "mime": " Video/MP4 "}},
]

PREDICATE_MODES = [None, "FILE", "VIDEO", "OTHER"]
PREDICATE_ORIENTATIONS = [None, "", "VERTICAL", "horizontal", "BOTH", "UNKNOWN"]


def predicates():
    out = []
    for spec in MESSAGES:
        m = message(spec)
        if m is None:
            continue
        row = {"message": spec, "video": t.is_video_message(m), "document_video": t.is_document_video_message(m), "candidate": []}
        for mode in PREDICATE_MODES:
            for orient in PREDICATE_ORIENTATIONS:
                row["candidate"].append([mode, orient, t.vertical_mobile_is_candidate(m, mode, orient)])
        out.append(row)
    return out


ERRORS = [("ConnectionError", ""), ("OSError", "x"), ("ConnectionResetError", "r"), ("TimeoutError", ""), ("RuntimeError", "Server closed the connection"),
          ("RuntimeError", "WinError 121 x"), ("ValueError", "boom"), ("RPCError", "A wait of 7 seconds is required"), ("RuntimeError", "TIMED OUT"),
          ("KeyError", "'x'"), ("RuntimeError", "cannot connect now"), ("PermissionError", "no"), ("RuntimeError", "")]


def transient():
    out = []
    for cls, text in ERRORS:
        exc = (getattr(builtins, cls, None) or type(cls, (Exception,), {}))(text)
        out.append([cls, str(exc), t.is_transient_telegram_connection_error(exc)])
    return out


class Fault(Exception):
    pass


def make_error(spec):
    cls = getattr(builtins, spec["class"], None) or type(spec["class"], (Exception,), {})
    exc = cls(spec["text"])
    if spec.get("seconds"):
        exc.seconds = spec["seconds"]
    return exc


def run(case):
    calls = []
    messages = [message(s) for s in case.get("messages", MESSAGES)]
    ids = [s["id"] if s else None for s in case.get("messages", MESSAGES)]
    plan = list(case.get("plan", []))  # per iter_messages call: {"after": n, "error": {...}} or None
    connected = {"v": case.get("connected", True)}
    clock = {"t": 100.0}
    step = case.get("step", 0.3)

    def monotonic():
        clock["t"] += step
        return clock["t"]

    class Client:
        def is_connected(self):
            calls.append(["is_connected", connected["v"]])
            return connected["v"]

        async def disconnect(self):
            calls.append(["disconnect"])
            connected["v"] = False

        def iter_messages(self, source, reverse=True, min_id=0, limit=None):
            calls.append(["iter", min_id, limit])
            p = plan.pop(0) if plan else None

            async def gen():
                # Telethon gives the messages above min_id; an empty message keeps its place by its index.
                start = 0
                for i, mid in enumerate(ids):
                    if mid is not None and mid <= min_id:
                        start = i + 1
                given = 0
                for m in messages[start:start + limit]:
                    if p and given == p.get("after", 0) and p.get("error"):
                        raise make_error(p["error"])
                    given += 1
                    yield m
                if p and p.get("error") and given == p.get("after", 0):
                    raise make_error(p["error"])
            return gen()

    async def connect(client, label="", **kw):
        calls.append(["connect", label])
        connected["v"] = True
        if case.get("connect_fails") and label in case["connect_fails"]:
            raise make_error(case["connect_fails"][label])

    async def sleep(seconds):
        calls.append(["sleep", seconds])

    async def on_empty(client, source, mode, any_orientation):
        calls.append(["on_empty", any_orientation])
        if case.get("on_empty_error"):
            raise make_error(case["on_empty_error"])

    keep = {"connect_with_retry": t.connect_with_retry, "ON_EMPTY_SCAN": t.ON_EMPTY_SCAN, "MOVER_ANY_ORIENTATION": t.MOVER_ANY_ORIENTATION}
    keep_print, keep_sleep, keep_mono, keep_flood = builtins.print, asyncio.sleep, time.monotonic, t._transfer_timing.TIMER.flood
    t.connect_with_retry = connect
    t.ON_EMPTY_SCAN = on_empty if case.get("on_empty", True) else None
    t.MOVER_ANY_ORIENTATION = case.get("any", False)
    builtins.print = lambda *a, end="\n", flush=False, **k: calls.append(["print", " ".join(str(x) for x in a), end])
    time.monotonic = monotonic
    t._transfer_timing.TIMER.flood = lambda seconds: calls.append(["flood", seconds])
    real_sleep = keep_sleep
    try:
        t.asyncio.sleep = sleep

        async def main():
            return await t.vertical_mobile_scan(Client(), SimpleNamespace(id=-100), case.get("mode", "VIDEO"))
        found = real_sleep and asyncio.run(main())
        result = {"ok": [m.id for m in found]}
    except BaseException as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": [type(exc).__name__, str(exc)]}
    finally:
        t.asyncio.sleep = real_sleep
        for k, v in keep.items():
            setattr(t, k, v)
        builtins.print, time.monotonic, t._transfer_timing.TIMER.flood = keep_print, keep_mono, keep_flood
    return {**case, "result": result, "calls": calls}


def many(n, start=100):
    return [vid(start + i, w=(1080 if i % 3 else 1920), h=(1920 if i % 3 else 1080)) for i in range(n)]


CASES = [
    {"label": "native videos"},
    {"label": "files", "mode": "FILE"},
    {"label": "other mode", "mode": "BOTH"},
    {"label": "any orientation", "any": True},
    {"label": "any orientation, files", "any": True, "mode": "FILE"},
    {"label": "nothing found", "messages": [vid(1, 1920, 1080)]},
    {"label": "one found", "messages": [vid(1)]},
    {"label": "nothing found, no hook", "messages": [vid(1, 1920, 1080)], "on_empty": False},
    {"label": "nothing found, hook fails", "messages": [], "on_empty_error": {"class": "RuntimeError", "text": "diag"}},
    {"label": "disconnected at start", "connected": False},
    {"label": "two windows", "messages": many(450), "step": 0.25},
    {"label": "exactly one window", "messages": many(200), "step": 2.0},
    {"label": "dropped mid-window", "messages": many(250), "plan": [{"after": 120, "error": {"class": "ConnectionResetError", "text": "reset"}}]},
    {"label": "dropped by text", "plan": [{"after": 3, "error": {"class": "RuntimeError", "text": "Server closed the connection"}}]},
    {"label": "flood by seconds", "plan": [{"after": 2, "error": {"class": "FloodWaitError", "text": "flood", "seconds": 5}}]},
    {"label": "flood by text", "plan": [{"after": 0, "error": {"class": "RPCError", "text": "FLOOD_WAIT_3"}}]},
    {"label": "other error", "plan": [{"after": 4, "error": {"class": "ValueError", "text": "bad"}}]},
    {"label": "repeated drops", "plan": [{"after": 1, "error": {"class": "OSError", "text": "x"}}] * 10},
    {"label": "reconnect fails", "plan": [{"after": 1, "error": {"class": "OSError", "text": "x"}}],
     "connect_fails": {"scan reconnect #1": {"class": "RuntimeError", "text": "no login"}}},
    {"label": "connect fails inside", "connected": False,
     "connect_fails": {"scan reconnect #1": {"class": "ConnectionError", "text": "down"}}},
    {"label": "slow clock", "step": 40.0},
    {"label": "only empty messages", "messages": [None, None, None]},
]


def build() -> str:
    data = {"predicates": predicates(), "transient": transient(), "cases": [run(c) for c in CASES]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_mover_scan_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
