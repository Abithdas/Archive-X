"""Record the verified moves of `engines/safe_message_move.py` for `ax_telegram::safe_move`.

Each case runs steps on one fake Telegram (`tools/tests/fake_telegram.py`): copy a message and verify the copy, delete a verified
source, move one message, move a whole split group, and look for the contact sheet posted after a video. A step may alter what the
destination copy reads back as (`tamper`: its size, file name or document, or no media), which the fake alone never does; the Rust
test alters it the same way. What is kept after each step: its answer or error, the calls so far, and what each channel holds.

Error texts of Telegram's own errors are kept as their class (`ChannelPrivateError: <text>`); ours are kept whole.

`crates/ax-telegram/tests/safe_move.rs` replays them.

    python tools/parity/gen_safe_move_vectors.py            # rewrite the cases
    python tools/parity/gen_safe_move_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import copy
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools" / "tests"))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "safe_move_cases.json"

import fake_telegram as fake  # noqa: E402
from telegram_archive.engines import safe_message_move as smm  # noqa: E402

SRC = -1001000000001
DST = -1001000000002


def doc(i, name, size, mime="video/mp4", video=True):
    d = {"id": i, "name": name, "size": size, "mime": mime}
    if video:
        d["video"] = {"duration": 10, "w": 1280, "h": 720}
    return d


def msg(i, document=None, text=""):
    m = {"id": i, "text": text}
    if document is not None:
        m["document"] = document
    return m


WORLD = {"channels": [
    {"id": SRC, "title": "Source", "messages": [
        msg(10, doc(7001, "Movie.mp4", 5000), "a caption"),
        msg(11, doc(7002, "Movie.mp4.jpg", 300, "image/jpeg", False)),
        msg(12, text="just text"),
        msg(20, doc(7010, "Big.part01.mp4", 100)), msg(21, doc(7011, "Big.part02.mp4", 200)), msg(22, doc(7012, "Big.part03.mp4", 300)),
        msg(23, doc(7013, "Big.jpg", 50, "image/jpeg", False)),
        msg(30, doc(7020, "Old.mkv.001", 400, "application/octet-stream", False)),
        msg(31, doc(7021, "Old.mkv.002", 100, "application/octet-stream", False)),
        msg(40, doc(7030, "Clip.mkv", 900)), msg(41, text="next post"),
        msg(50, doc(7040, "A.mp4", 900)), msg(52, doc(7041, "other.jpg", 40, "image/jpeg", False)),
        msg(60, doc(7050, "B Movie.mp4", 900)), msg(61, doc(7051, "b-movie.JPG", 40, "application/octet-stream", False)),
        msg(70, doc(7060, "C.mp4", 900)), msg(71, doc(7061, "", 40, "image/png", False)),
        msg(80, doc(7070, "D.mp4", 900)), msg(82, doc(7071, "", 40, "image/png", False)),
        msg(90, doc(7080, "Clip.mkv", 900)), msg(91, doc(7081, "Clip.mkv.webp", 40, "image/webp", False)),
        msg(100, doc(7090, "mp4", 900)), msg(101, doc(7091, "mp4.jpg", 40, "image/jpeg", False)),
    ]},
    {"id": DST, "title": "Destination", "messages": []},
]}

GROUP = {"group_id": "g1", "logical_filename": "Big.mp4", "total_size": 600, "primary_message_id": 20, "thumbnail_message_id": 23,
         "parts": [{"part_index": 2, "message_id": 21, "size_bytes": 200, "telegram_filename": "Big.part02.mp4"},
                   {"part_index": 1, "message_id": 20, "size_bytes": 100, "telegram_filename": "Big.part01.mp4"},
                   {"part_index": 3, "message_id": 22, "size_bytes": 300, "telegram_filename": "Big.part03.mp4"}]}
LEGACY = {"group_id": "g2", "logical_filename": "Old.mkv", "total_size": 500, "primary_message_id": 30,
          "parts": [{"part_index": 1, "message_id": 30, "size_bytes": 400, "telegram_filename": "Old.mkv.001"},
                    {"part_index": 2, "message_id": 31, "size_bytes": 100, "telegram_filename": "Old.mkv.002"}]}


def group(base, **changes):
    g = copy.deepcopy(base)
    g.update(changes)
    return g


def op(kind, **args):
    return {"op": kind, **args}


CASES = [
    {"name": "a video copied, verified and moved", "faults": [], "ops": [
        op("copy", message=10), op("copy", message=12), op("copy", message=99), op("copy", message=10, expected_name="movie.MP4"),
        op("copy", message=10, expected_name="Other.mp4"), op("move", message=10), op("move", message=11), op("delete", message=10, document="7001"),
    ]},
    {"name": "a copy that does not verify is removed again", "faults": [], "ops": [
        op("copy", message=10, tamper={"size": 4999}), op("copy", message=10, tamper={"document": 9999}),
        op("copy", message=10, tamper={"media": False}), op("copy", message=10, tamper={"name": "Something else.mp4"}),
        op("copy", message=10, tamper={"name": "MOVIE.mp4"}), op("copy", message=10, tamper={"size": 0}),
        op("copy", message=10, expected_name="Movie.mp4", tamper={"name": "movie!.mp4"}),
    ]},
    {"name": "long names Telegram cut short still match", "faults": [], "ops": [
        op("copy", message=10, tamper={"name": "Movie"}),
        op("names", pairs=[["A very long movie name that goes on.mp4", "A very long movie name that goe"],
                           ["A very long movie name that goe", "A very long movie name that goes on.mp4"],
                           ["Short name.mp4", "Short"], ["", "x"], ["x", ""], ["Ünïcode Straße.mp4", "UNICODE STRASSE.MP4"],
                           ["a-b_c.mp4", "ABC.mp4"], ["twentythreecharactersxx", "twentythreecharactersxxyy"],
                           ["twentyfourcharactersxxxx", "twentyfourcharactersxxxxyy"],
                           ["twentythreecharactersxxyy", "twentythreecharactersxx"]]),
    ]},
    {"name": "the source is deleted only when it is still the same", "faults": [], "ops": [
        op("delete", message=10, document="9999"), op("delete", message=10), op("delete", message=10, photo="5"),
        op("delete", message=99, document="1"), op("delete", message=10, document=7001), op("delete", message=10, document="7001"),
    ]},
    {"name": "Telegram errors on the way", "faults": [
        {"method": "get_messages", "call": 1, "error": "channel_private"},
        {"method": "forward_messages", "call": 1, "error": "connection"},
        {"method": "get_messages", "call": 4, "error": "connection"},
        {"method": "delete_messages", "call": 2, "error": "connection"},
        {"method": "get_messages", "call": 7, "error": "flood_wait", "seconds": 7},
    ], "ops": [
        op("copy", message=10), op("copy", message=10), op("copy", message=10), op("copy", message=10),
        op("delete", message=10, document="7001"), op("delete", message=10, document="7001"),
    ]},
    {"name": "a split group moves whole", "faults": [], "ops": [op("split", group=GROUP)]},
    {"name": "an old split group moves whole", "faults": [], "ops": [op("split", group=LEGACY)]},
    {"name": "a split group that cannot move", "faults": [], "ops": [
        op("split", group=group(GROUP, parts=GROUP["parts"][:2])),
        op("split", group=group(GROUP, total_size=601)),
        op("split", group=group(GROUP, primary_message_id=21)),
        op("split", group=group(GROUP, logical_filename="")),
        op("split", group=group(GROUP, parts=[dict(GROUP["parts"][0], part_index=4), GROUP["parts"][1], GROUP["parts"][2]])),
        op("split", group=group(GROUP, parts=[dict(GROUP["parts"][0], size_bytes=0), GROUP["parts"][1], GROUP["parts"][2]], total_size=400)),
        op("split", group=group(GROUP, parts=[dict(GROUP["parts"][0], telegram_filename="Big.part02.mkv"), GROUP["parts"][1], GROUP["parts"][2]])),
        op("split", group=group(GROUP, parts=[dict(GROUP["parts"][0], size_bytes=250), GROUP["parts"][1], dict(GROUP["parts"][2], size_bytes=250)])),
        op("split", group=group(GROUP, parts=[dict(GROUP["parts"][0], message_id=22), GROUP["parts"][1], dict(GROUP["parts"][2], message_id=21)])),
    ]},
    {"name": "a split group whose contact sheet cannot be copied", "faults": [], "ops": [
        op("split", group=group(GROUP, thumbnail_message_id=12)),
    ]},
    {"name": "a split group whose contact sheet is gone, and one with a missing volume", "faults": [], "ops": [
        op("split", group=group(GROUP, thumbnail_message_id=98)),
        op("split", group=group(LEGACY, parts=[LEGACY["parts"][0], dict(LEGACY["parts"][1], message_id=97)])),
    ]},
    {"name": "a split group whose sources stay", "faults": [
        {"method": "delete_messages", "call": 1, "error": "connection"},
        {"method": "delete_messages", "call": 4, "error": "channel_private"},
    ], "ops": [op("split", group=group(GROUP, thumbnail_message_id=12))]},
    {"name": "the contact sheet after a video", "faults": [{"method": "get_messages", "call": 9, "error": "connection"}], "ops": [
        op("discover", video=10, name="Movie.mp4"), op("discover", video=40, name="Clip.mkv"), op("discover", video=50, name="A.mp4"),
        op("discover", video=60, name="B Movie.mp4"), op("discover", video=70, name="C.mp4"), op("discover", video=80, name="D.mp4"),
        op("discover", video=80, name="D.mp4", look_ahead=1), op("discover", video=90, name="Clip.mkv"), op("discover", video=90, name=""),
        op("discover", video=0, name="x"), op("discover", video=10, name="Movie.mp4", look_ahead=0), op("discover", video=100, name="mp4"), op("discover", video=20, name="Big.part01.mp4", look_ahead=0), op("discover", video=22, name="Big"),
    ]},
]

KNOWN = {"ValueError", "RuntimeError"}


def normal_text(text: str) -> str:
    """`<Class>: <text>` of a Telegram or connection error as `<Class>: <text>` with the text left out (its wording is Telethon's)."""
    return re.sub(r"\b(\w+Error): [^;)]*", lambda m: m.group(0) if m.group(1) in KNOWN else f"{m.group(1)}: <text>", text)


def normal(value, key=""):
    if isinstance(value, str):
        if key == "deletion_error":     # the whole field is one error's text
            cls, sep, _ = value.partition(": ")
            return f"{cls}: <text>" if sep and cls.endswith("Error") and cls not in KNOWN else value
        return normal_text(value)
    if isinstance(value, dict):
        return {k: normal(v, k) for k, v in value.items()}
    if isinstance(value, list):
        return [normal(v) for v in value]
    return value


class Tampered:
    """The fake, with the destination copy read back altered once."""

    def __init__(self, tg):
        self.tg = tg
        self.tamper = None

    def __getattr__(self, name):
        return getattr(self.tg, name)

    async def get_messages(self, entity, *args, ids=None, **kw):
        found = await self.tg.get_messages(entity, *args, ids=ids, **kw)
        if self.tamper and fake.marked(getattr(entity, "id", entity)) == DST and found is not None and not isinstance(found, list):
            t, self.tamper = self.tamper, None
            if "size" in t:
                found.file.size = t["size"]
                found.document.size = t["size"]
            if "name" in t:
                found.file.name = t["name"]
            if "document" in t:
                found.document.id = t["document"]
            if t.get("media") is False:
                found.document = found.video = found.file = found.media = None
        return found


def held(tg, peer):
    ch = tg._lookup(peer)
    return [[m["id"], m["document"], m.get("forwarded_from")] for _, m in sorted(ch["messages"].items())]


def error_of(exc):
    if isinstance(exc, (ValueError, RuntimeError)) and type(exc).__name__ in KNOWN:
        return {"error": type(exc).__name__, "text": str(exc)}
    return {"error": type(exc).__name__, "text": "<text>"}


async def run_op(client, o):
    kind = o["op"]
    if kind == "copy":
        client.tamper = o.get("tamper")
        return await smm.copy_message_verified(client, SRC, DST, o["message"], expected_name=o.get("expected_name", ""))
    if kind == "delete":
        return await smm.delete_verified_source(client, SRC, o["message"], expected_document_id=o.get("document"), expected_photo_id=o.get("photo"))
    if kind == "move":
        return await smm.move_message_verified(client, SRC, DST, o["message"])
    if kind == "split":
        return await smm.move_split_group_verified(client, SRC, DST, o["group"])
    if kind == "discover":
        return await smm.discover_companion_thumbnail(client, SRC, o["video"], o["name"], look_ahead=o.get("look_ahead", 3))
    if kind == "names":
        return [smm._matches_name(a, b) for a, b in o["pairs"]]
    raise AssertionError(kind)


def run_case(case):
    world = json.loads(json.dumps(WORLD))
    world["faults"] = case["faults"]
    tg = fake.FakeTelegram(world)
    client = Tampered(tg)
    results = []
    for o in case["ops"]:
        try:
            answer = {"answer": normal(asyncio.run(run_op(client, o)))}
        except Exception as exc:  # noqa: BLE001 - recorded as the step's answer
            answer = error_of(exc)
        client.tamper = None
        results.append({**answer, "calls": dict(sorted(tg.calls.items())), "held": {"source": held(tg, SRC), "destination": held(tg, DST)}})
    return {**case, "world": world, "results": results}


def build() -> str:
    return json.dumps({"cases": [run_case(c) for c in CASES]}, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text() != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_safe_move_vectors.py")
        print("up to date")
        return
    OUT.write_text(text)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
