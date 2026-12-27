"""Record the Media Manager's duplicate finder (`media_manager/mm_duplicate_finder.py`) for `ax_telegram::duplicate_finder`.

Each case runs Python's `duplicate_finder_main` (or `duplicate_move` alone) with stand-ins for Telegram (the channels chosen, the
scan, the copies, the trash's and the source's messages, the delete), the prompts and the state file, and records every call, the
lines printed, the state saved and the outcome. Messages are built as Telethon's look (`video`, `document`, `photo`, `file`); what
Python's own helpers make of each (`is_video_message`, `message_size`) is recorded with it, as the Rust side's `Item`.

`crates/ax-telegram/tests/duplicate_finder.rs` replays them.

    python tools/parity/gen_duplicate_finder_vectors.py            # rewrite the cases
    python tools/parity/gen_duplicate_finder_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import copy
import json
import sys
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "duplicate_finder_cases.json"

from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402


def msg(spec):
    """A Telethon-like message from a spec (`None` stays `None`)."""
    if spec is None:
        return None
    kind = spec.get("kind", "video")
    name, size = spec.get("name"), spec.get("size", 0)
    mime = {"video": "video/mp4", "doc": "image/jpeg", "file": "application/octet-stream"}.get(kind, "")
    document = SimpleNamespace(mime_type=mime, attributes=[]) if kind in ("video", "doc", "file") else None
    file = None if kind == "nofile" else SimpleNamespace(name=name, size=size, mime_type=mime)
    return SimpleNamespace(id=spec["id"], video=SimpleNamespace() if kind == "video" else None, document=document,
                           photo=SimpleNamespace() if kind == "photo" else None, file=file, media=None)


def item(spec):
    if spec is None:
        return None
    m = msg(spec)
    name = getattr(m.file, "name", None) if m.file is not None else None
    return {"id": m.id, "video": bool(t.is_video_message(m)), "photo": bool(m.photo), "document": bool(m.document),
            "file_name": name, "size": t.message_size(m)}


V = lambda i, name="clip.mp4", size=1000: {"id": i, "kind": "video", "name": name, "size": size}  # noqa: E731
P = lambda i, size=50: {"id": i, "kind": "photo", "size": size}  # noqa: E731
D = lambda i, name="clip.jpg", size=40: {"id": i, "kind": "doc", "name": name, "size": size}  # noqa: E731


def pair(video, thumb, reason="newer copy kept"):
    return {"type": "PAIR_DUPLICATE", "message_ids": [video["id"], thumb["id"]], "video": video, "thumbnail": thumb, "reason": reason}


def single(m, kind="VIDEO_DUPLICATE", reason="duplicate video", as_thumb=False):
    return {"type": kind, "message_ids": [m["id"]], "video": None if as_thumb else m, "thumbnail": m if as_thumb else None, "reason": reason}


SRC = {"id": 100, "title": "Source A", "username": None}
SRC2 = {"id": 200, "title": None, "username": "src_b"}
TRASH = {"id": 900, "title": "Trash", "username": None}
NONAME = {"id": 300, "title": "", "username": ""}

MOVES = [
    {"label": "a pair", "action": pair(V(10), D(11)), "copies": [501, 502], "trash": {"501": V(501), "502": D(502)}},
    {"label": "a pair, a photo thumbnail", "action": pair(V(10), P(11, 40)), "copies": [501, 502], "trash": {"501": V(501), "502": D(502, "telegram_photo_11.jpg", 40)}},
    {"label": "a pair, photo size differs", "action": pair(V(10), P(11, 50)), "copies": [501, 502], "trash": {"501": V(501), "502": D(502, "x.jpg", 40)}},
    {"label": "a pair, not adjacent", "action": pair(V(10), D(11)), "copies": [501, 503], "trash": {"501": V(501), "503": D(503)}},
    {"label": "a pair, the video renamed", "action": pair(V(10), D(11)), "copies": [501, 502], "trash": {"501": V(501, "other.mp4"), "502": D(502)}},
    {"label": "a pair, the name's case differs", "action": pair(V(10, "Clip.MP4"), D(11)), "copies": [501, 502], "trash": {"501": V(501, "clip.mp4"), "502": D(502)}},
    {"label": "a pair, the video size differs", "action": pair(V(10), D(11)), "copies": [501, 502], "trash": {"501": V(501, size=999), "502": D(502)}},
    {"label": "a pair, an unknown size", "action": pair(V(10, size=0), D(11)), "copies": [501, 502], "trash": {"501": V(501, size=7), "502": D(502)}},
    {"label": "a pair, the video not a video", "action": pair(V(10), D(11)), "copies": [501, 502], "trash": {"501": D(501), "502": D(502)}},
    {"label": "a pair, the thumbnail still a photo", "action": pair(V(10), D(11)), "copies": [501, 502], "trash": {"501": V(501), "502": P(502)}},
    {"label": "a pair, the thumbnail no document", "action": pair(V(10), D(11)), "copies": [501, 502], "trash": {"501": V(501), "502": {"id": 502, "kind": "nofile"}}},
    {"label": "a pair, the thumbnail size differs", "action": pair(V(10), D(11, size=40)), "copies": [501, 502], "trash": {"501": V(501), "502": D(502, size=41)}},
    {"label": "a pair, the video missing", "action": pair(V(10), D(11)), "copies": [501, 502], "trash": {"502": D(502)}},
    {"label": "a pair, the video id zero", "action": pair(V(10), D(11)), "copies": [501, 502], "trash": {"501": {"id": 0, "kind": "video", "name": "clip.mp4"}, "502": D(502)}},
    {"label": "a pair, the fetch fails", "action": pair(V(10), D(11)), "copies": [501, 502], "trash": {"501": "raise:ConnectionError:reset", "502": D(502)}},
    {"label": "a pair, resumed after the video", "action": pair(V(10), D(11)), "state": {"actions": {"10,11": {"destination_message_ids": [501]}}},
     "copies": [502], "trash": {"501": V(501), "502": D(502)}},
    {"label": "a pair, resumed after both", "action": pair(V(10), D(11)), "state": {"actions": {"10,11": {"destination_message_ids": [501, 502], "status": "X"}}},
     "copies": [], "trash": {"501": V(501), "502": D(502)}},
    {"label": "a pair, already done", "action": pair(V(10), D(11)), "state": {"actions": {"10,11": {"source_deleted": True}}}, "copies": []},
    {"label": "a pair, the copy fails", "action": pair(V(10), D(11)), "copies": ["raise:RuntimeError:send failed"]},
    {"label": "a pair, the thumbnail copy fails", "action": pair(V(10), D(11)), "copies": [501, "raise:OSError:disk"], "trash": {"501": V(501)}},
    {"label": "a pair, the source stays", "action": pair(V(10), D(11)), "copies": [501, 502], "trash": {"501": V(501), "502": D(502)}, "remaining": [10]},
    {"label": "a pair, the delete fails", "action": pair(V(10), D(11)), "copies": [501, 502], "trash": {"501": V(501), "502": D(502)}, "delete_fault": "RuntimeError:not deleted"},
    {"label": "a pair, ids out of order", "action": {**pair(V(10), D(11)), "message_ids": [11, 10]}, "copies": [501, 502], "trash": {"501": V(501), "502": D(502)}},
    {"label": "a video", "action": single(V(10)), "copies": [501], "trash": {"501": V(501)}},
    {"label": "a video, no name", "action": single({"id": 10, "kind": "video", "name": None, "size": 5}), "copies": [501],
     "trash": {"501": {"id": 501, "kind": "video", "name": "telegram_10.mp4", "size": 5}}},
    {"label": "a thumbnail", "action": single(D(12), "THUMB_DUPLICATE", "same thumbnail", as_thumb=True), "copies": [501], "trash": {"501": D(501)}},
    {"label": "a photo", "action": single(P(12), "THUMB_DUPLICATE", "same photo", as_thumb=True), "copies": [501], "trash": {"501": D(501, size=50)}},
    {"label": "a nameless image", "action": single({"id": 12, "kind": "doc", "name": None, "size": 3}, "IMAGE", "x"), "copies": [501], "trash": {"501": D(501, size=3)}},
    {"label": "a file without a name", "action": single({"id": 13, "kind": "nofile"}, "IMAGE", "x"), "copies": [501], "trash": {"501": D(501)}},
    {"label": "a generic file", "action": single({"id": 14, "kind": "file", "name": "movie.mkv", "size": 9}), "copies": [501], "trash": {"501": V(501, "movie.mkv", 9)}},
    {"label": "a video, resumed", "action": single(V(10)), "state": {"actions": {"10": {"destination_message_ids": [777], "error": "old"}}}, "copies": [], "trash": {"777": V(777)}},
    {"label": "only an id of zero", "action": {**single(V(10)), "message_ids": [0]}, "copies": [501], "trash": {"501": V(501)}},
    {"label": "a video, an id of zero kept", "action": {**single(V(10)), "message_ids": [10, 0]}, "copies": [501], "trash": {"501": V(501)}},
]

MAINS = [
    {"label": "startup errors", "startup_errors": ["Pillow missing", "Telethon missing"]},
    {"label": "one source, interactive", "inputs": ["1"], "yes": [True, True], "choose": [SRC, TRASH],
     "scans": {"100": {"n": 1234, "actions": [pair(V(10), D(11)), single(V(5), reason="older")]}}, "copies": [501, 502, 503],
     "trash": {"501": V(501), "502": D(502), "503": V(503)}},
    {"label": "two sources", "inputs": [" 2 "], "yes": [True, True, True], "choose": [SRC, SRC2, TRASH],
     "scans": {"100": {"n": 3, "actions": [single(V(5))]}, "200": {"n": 4000000, "actions": [single(V(5))]}}, "copies": [501, 601],
     "trash": {"501": V(501), "601": V(601)}},
    {"label": "no count", "inputs": ["x"]},
    {"label": "zero sources", "inputs": ["0"]},
    {"label": "input ends", "inputs": ["raise:EOFError:"]},
    {"label": "cancelled", "inputs": ["1"], "yes": [False], "choose": [SRC, TRASH]},
    {"label": "a source skipped", "inputs": ["1"], "yes": [True, False], "choose": [SRC, TRASH], "scans": {"100": {"n": 2, "actions": [single(V(5))]}}},
    {"label": "nothing pending", "inputs": ["1"], "yes": [True], "choose": [SRC, TRASH], "scans": {"100": {"n": 0, "actions": []}}},
    {"label": "done before (namespaced)", "inputs": ["1"], "yes": [True], "choose": [SRC, TRASH], "scans": {"100": {"n": 9, "actions": [single(V(5))]}},
     "state": {"version": 2, "actions": {"100:5": {"source_deleted": True}}}},
    {"label": "done before (legacy)", "inputs": ["1"], "yes": [True], "choose": [SRC, TRASH], "scans": {"100": {"n": 9, "actions": [single(V(5))]}},
     "state": {"actions": {"5": {"source_deleted": True}}}},
    {"label": "namespaced record empty, legacy done", "inputs": ["1"], "yes": [True], "choose": [SRC, TRASH], "scans": {"100": {"n": 9, "actions": [single(V(5))]}},
     "state": {"actions": {"100:5": {}, "5": {"source_deleted": True}}}},
    {"label": "a move fails", "inputs": ["1"], "yes": [True, True], "choose": [SRC, TRASH],
     "scans": {"100": {"n": 2, "actions": [single(V(7)), single(V(3))]}}, "copies": [501, "raise:ValueError:bad"], "trash": {"501": V(501)}},
    {"label": "auto, given source and trash", "opts": {"has_client": True, "source": SRC, "trash": TRASH, "auto_confirm": True},
     "scans": {"100": {"n": 5, "actions": [single(V(5))]}}, "copies": [501], "trash": {"501": V(501)}},
    {"label": "given source, trash chosen", "opts": {"has_client": True, "source": NONAME, "auto_confirm": True}, "choose": [TRASH],
     "scans": {"300": {"n": 5, "actions": []}}},
    {"label": "own client disconnected", "opts": {"disconnect": True}, "inputs": ["1"], "yes": [False], "choose": [SRC, TRASH]},
    {"label": "own client kept", "opts": {"disconnect": False}, "inputs": ["1"], "yes": [False], "choose": [SRC, TRASH]},
    {"label": "login fails", "login_fault": "ConnectionError:offline"},
    {"label": "the scan fails", "opts": {"disconnect": True}, "inputs": ["1"], "yes": [True], "choose": [SRC, TRASH], "scans": {"100": "raise:TimeoutError:slow"}},
    {"label": "trash given, sources asked", "opts": {"trash": TRASH}, "inputs": ["1"], "yes": [False], "choose": [SRC]},
    {"label": "state not an object", "inputs": ["1"], "yes": [True], "choose": [SRC, TRASH], "scans": {"100": {"n": 0, "actions": []}}, "state": [1, 2]},
    {"label": "many pending, sorted", "opts": {"has_client": True, "source": SRC, "trash": TRASH, "auto_confirm": True},
     "scans": {"100": {"n": 12345, "actions": [single(V(30)), pair(V(8), D(9)), single(V(20))]}}, "copies": [501, 502, 503, 504],
     "trash": {"501": V(501), "502": D(502), "503": V(503), "504": V(504)}},
]


def maybe_raise(value):
    if isinstance(value, str) and value.startswith("raise:"):
        _, name, text = value.split(":", 2)
        raise getattr(builtins, name)(text)
    return value


def run(case: dict, mode: str) -> dict:
    events = []
    disk = {"state": copy.deepcopy(case.get("state", {})) if "state" in case else None}
    copies = list(case.get("copies", []))
    inputs = list(case.get("inputs", []))
    yes = list(case.get("yes", []))
    choose = list(case.get("choose", []))
    deleted = set()

    def chan(spec):
        return SimpleNamespace(**spec)

    async def get_messages(entity, ids=None):
        if isinstance(ids, list):
            events.append(["get_many", entity.id, ids])
            still = set(case.get("remaining", []))
            return [msg({"id": i, "kind": "video"}) if i in still else None for i in ids]
        events.append(["get", entity.id, ids])
        return msg(maybe_raise(case.get("trash", {}).get(str(ids))))

    async def disconnect():
        events.append(["disconnect"])

    client = SimpleNamespace(get_messages=get_messages, disconnect=disconnect)

    def load_json(path, default):
        if path == t.DUPLICATE_STATE_FILE:
            events.append(["load_state"])
            return copy.deepcopy(disk["state"]) if disk["state"] is not None else default
        return default

    def save_json(path, data):
        events.append(["save_state", json.loads(json.dumps(data))])
        disk["state"] = json.loads(json.dumps(data))

    async def login(config):
        events.append(["login"])
        if case.get("login_fault"):
            maybe_raise("raise:" + case["login_fault"])
        return client

    async def catalog(c):
        events.append(["catalog"])
        return []

    async def choose_channel(c, cat, label, blocked_ids=None, show_catalog=True, source_id=None):
        events.append(["choose", label, sorted(blocked_ids or []), show_catalog, source_id])
        return chan(choose.pop(0))

    def fake_input(prompt):
        events.append(["input", prompt])
        return maybe_raise(inputs.pop(0))

    def ask(prompt, default=False):
        events.append(["ask", prompt, default])
        return yes.pop(0)

    async def scan(c, source):
        events.append(["scan", source.id])
        audit = maybe_raise(case["scans"][str(source.id)])
        acts = [{**a, "video": msg(a["video"]), "thumbnail": msg(a["thumbnail"])} for a in audit["actions"]]
        return {"actions": acts, "stats": {"messages_scanned": audit["n"]}}

    def next_copy():
        return maybe_raise(copies.pop(0))

    async def copy_doc(c, destination, source, message, name, tempdir):
        events.append(["copy_doc", source.id, destination.id, message.id, name])
        return SimpleNamespace(id=next_copy())

    async def forward(c, destination, source, message):
        events.append(["forward", source.id, destination.id, message.id])
        return next_copy()

    async def delete(c, source, ids):
        events.append(["delete", source.id, ids])
        if case.get("delete_fault"):
            maybe_raise("raise:" + case["delete_fault"])
        deleted.update(ids)

    names = ["STARTUP_IMPORT_ERRORS", "load_json", "save_json", "login_and_get_client", "load_channel_catalog", "choose_channel_from_catalog",
             "ask_yes_no", "duplicate_scan", "copy_thumbnail_as_document_canonical", "forward_without_tag_safe", "delete_source_after_verify", "time"]
    keep = {n: getattr(t, n) for n in names}
    keep_print, keep_input = builtins.print, builtins.input
    t.STARTUP_IMPORT_ERRORS = list(case.get("startup_errors", []))
    t.load_json, t.save_json, t.login_and_get_client, t.load_channel_catalog = load_json, save_json, login, catalog
    t.choose_channel_from_catalog, t.ask_yes_no, t.duplicate_scan = choose_channel, ask, scan
    t.copy_thumbnail_as_document_canonical, t.forward_without_tag_safe, t.delete_source_after_verify = copy_doc, forward, delete
    t.time = SimpleNamespace(strftime=lambda fmt: "2026-12-26T10:11:12")
    builtins.print = lambda *a, **k: events.append(["print", " ".join(str(x) for x in a)])
    builtins.input = fake_input
    try:
        if mode == "move":
            state = t.duplicate_state_load()
            action = {**case["action"], "video": msg(case["action"]["video"]), "thumbnail": msg(case["action"]["thumbnail"])}
            answer = asyncio.run(t.duplicate_move(client, chan(SRC), chan(TRASH), action, state, "/tmp/unused"))
            result = {"ok": answer}
        else:
            o = case.get("opts", {})
            asyncio.run(t.duplicate_finder_main(client_override=client if o.get("has_client") else None,
                                                source_override=chan(o["source"]) if o.get("source") else None,
                                                trash_override=chan(o["trash"]) if o.get("trash") else None,
                                                auto_confirm=o.get("auto_confirm", False), disconnect_client=o.get("disconnect", True)))
            result = {"ok": None}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": type(exc).__name__, "text": str(exc)}
    finally:
        for n, v in keep.items():
            setattr(t, n, v)
        builtins.print, builtins.input = keep_print, keep_input

    def items_of(a):
        return {**a, "video": item(a["video"]), "thumbnail": item(a["thumbnail"])}

    shown = dict(case)
    if "action" in shown:
        shown["action"] = items_of(shown["action"])
    if "scans" in shown:
        shown["scans"] = {k: (v if isinstance(v, str) else {**v, "actions": [items_of(a) for a in v["actions"]]}) for k, v in shown["scans"].items()}
    if "trash" in shown:
        shown["trash"] = {k: (v if isinstance(v, str) else item(v)) for k, v in shown["trash"].items()}
    return {**shown, "events": events, "disk": disk["state"], **result}


def build() -> str:
    specs = [V(1), V(2, None), V(3, "a.mkv"), V(4, "notes.txt"), D(5), D(6, None), D(7, ""), P(8), {"id": 9, "kind": "nofile"},
             {"id": 10, "kind": "file", "name": "x.avi"}, {"id": 11, "kind": "file", "name": "x.bin"}]
    names = [{"item": item(sp), "name": t.duplicate_destination_filename(msg(sp))} for sp in specs]
    data = {"names": names, "moves": [run(c, "move") for c in MOVES], "mains": [run(c, "main") for c in MAINS]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_duplicate_finder_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
