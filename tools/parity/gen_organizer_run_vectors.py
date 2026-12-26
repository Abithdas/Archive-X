"""Record the channel organizer's repair, trash and entry steps (`media_manager/mm_channel_organizer.py`:
`organizer_verify_repair_pair`, `organizer_copy_and_repair_video`, `organizer_copy_orphan_to_trash`,
`telegram_channel_organizer_main`) for `ax_telegram::organizer_run`.

Each case is a small Telegram world: the source channel's messages, the repair and trash channels (stores that the sends add to), the
saved state, the answers typed, and faults by message id (a send or fetch that fails, a thumbnail not made, a copy with the wrong name,
a thumbnail that does not land right after its video, a trash copy that is a photo, an interrupt). Python's entry point runs against
it with the real audit; every call, line printed and state saved is recorded. `verify` cases check the pair check alone.

`crates/ax-telegram/tests/organizer_run.rs` replays them over the same world.

    python tools/parity/gen_organizer_run_vectors.py            # rewrite the cases
    python tools/parity/gen_organizer_run_vectors.py --check    # fail when they are out of date (CI)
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

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "organizer_run_cases.json"

from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

ATTR_TYPES = {name: type(name, (), {}) for name in ("DocumentAttributeVideo", "DocumentAttributeFilename")}


def message(spec):
    if spec is None:
        return None
    doc = None if spec.get("document") is None else SimpleNamespace(attributes=[ATTR_TYPES[a]() for a in spec["document"]])
    file = None if spec.get("file") is None else SimpleNamespace(name=spec["file"].get("name"), mime_type=spec["file"].get("mime"))
    return SimpleNamespace(id=spec["id"], video=object() if spec.get("video") else None, photo=object() if spec.get("photo") else None,
                           document=doc, file=file, spec=spec)


def chan(cid, title):
    return SimpleNamespace(id=cid, title=title, username=None)


SOURCE, REPAIR, TRASH = chan(-100, "Source"), chan(-200, "Repair"), chan(-300, "Trash")


class Interrupt(KeyboardInterrupt):
    pass


class World:
    """The fake Telegram the organizer runs against; `crates/ax-telegram/tests/organizer_run.rs` has the same one."""

    def __init__(self, case):
        self.case = case
        self.faults = case.get("faults", {})
        self.events = []
        self.stores = {REPAIR.id: {}, TRASH.id: {}}
        for cid, msgs in (case.get("stores") or {}).items():
            for m in msgs:
                self.stores[int(cid)][m["id"]] = m
        self.next_id = {cid: max([start, *(i + 1 for i in self.stores[cid])]) for cid, start in ((REPAIR.id, 1000), (TRASH.id, 5000))}
        self.answers = list(case.get("answers", []))
        self.channels = {"SOURCE": SOURCE, "REPAIR DESTINATION": REPAIR, "TRASH DESTINATION": TRASH}

    def fault(self, name, key):
        return key in self.faults.get(name, [])

    def raise_for(self, name, key, cls=RuntimeError):
        if self.fault(name, key):
            raise cls(f"{name} {key}")

    def add(self, cid, spec):
        if self.fault("gap", cid):
            self.next_id[cid] += 1
        spec = {**spec, "id": self.next_id[cid]}
        self.next_id[cid] += 1
        self.stores[cid][spec["id"]] = spec
        return spec["id"]

    # the stand-ins -------------------------------------------------------
    async def login(self, config):
        self.events.append(["login"])
        self.raise_for("login", 0)
        return self.client

    async def get_me(self):
        self.events.append(["get_me"])
        me = self.case.get("me", {})
        return SimpleNamespace(first_name=me.get("first_name"), username=me.get("username"))

    async def load_catalog(self, client):
        self.events.append(["load_catalog"])
        return ["catalog"]

    async def choose(self, client, catalog, label, *, blocked_ids, source_id, show_catalog):
        self.events.append(["choose", label, sorted(blocked_ids), source_id, show_catalog, catalog is not None])
        if self.fault("interrupt_choose", label):
            raise Interrupt()
        return self.channels[label]

    async def forward(self, client, destination, source, video):
        self.events.append(["forward", destination.id, video.id])
        self.raise_for("forward", video.id)
        spec = copy.deepcopy(video.spec)
        if self.fault("rename", video.id):
            spec["file"] = {**spec["file"], "name": "renamed.mp4"}
        if self.fault("not_video", video.id):
            spec = {"document": [], "file": {"name": "not-a-video.zip", "mime": "application/zip"}}
        new_id = self.add(destination.id, spec)
        return SimpleNamespace(id=new_id)

    async def generate(self, client, source, video, tempdir):
        self.events.append(["generate", video.id])
        self.raise_for("generate", video.id)
        if self.fault("interrupt_generate", video.id):
            raise Interrupt()
        name = t.thumbnail_name_for_video(t.safe_video_name(video))
        if self.fault("no_thumb", video.id):
            return None
        (Path(tempdir) / name).write_bytes(b"" if self.fault("empty_thumb", video.id) else b"JPEG")
        return None

    async def upload(self, client, destination, path):
        path = Path(path)
        self.events.append(["upload", destination.id, path.name, path.read_bytes().decode()])
        self.raise_for("upload", path.name)
        name = "wrong.jpg" if self.fault("thumb_rename", path.name) else path.name
        spec = {"photo": True} if self.fault("thumb_photo", path.name) else {"document": ["DocumentAttributeFilename"], "file": {"name": name, "mime": "image/jpeg"}}
        return SimpleNamespace(id=self.add(destination.id, spec))

    async def get_messages(self, entity, ids=None):
        self.events.append(["get_message", entity.id, ids])
        self.raise_for("fetch", ids, ConnectionError)
        return message(self.stores.get(entity.id, {}).get(ids))

    async def delete(self, client, source, ids):
        self.events.append(["delete", source.id, list(ids)])
        self.raise_for("delete", ids[0])

    async def copy_existing(self, client, trash, source, image, name, tempdir):
        self.events.append(["copy_existing", trash.id, image.id, name])
        self.raise_for("copy", image.id)
        if self.fault("trash_missing", image.id):
            return SimpleNamespace(id=9999)
        spec = {"photo": True} if self.fault("trash_photo", image.id) else {"document": ["DocumentAttributeFilename"], "file": {"name": name, "mime": "image/jpeg"}}
        if self.fault("trash_photo_doc", image.id):
            spec = {"photo": True, "document": []}
        new_id = self.add(trash.id, spec)
        if self.fault("trash_zero_id", image.id):
            self.stores[trash.id][new_id]["id"] = 0
        return SimpleNamespace(id=new_id)

    async def disconnect(self):
        self.events.append(["disconnect"])


def run(case):
    world = World(case)
    lines = []
    saves = []
    clock = iter([float(i) * 0.5 for i in range(100000)])
    world.client = SimpleNamespace(get_me=world.get_me, get_messages=world.get_messages, disconnect=world.disconnect,
                                   iter_messages=None)
    source_messages = [message(m) for m in case["source"]]

    async def iter_messages(entity, reverse=False):
        world.events.append(["iter_messages", entity.id])
        for m in source_messages:
            yield m

    world.client.iter_messages = iter_messages
    patches = {
        "login_and_get_client": world.login, "load_channel_catalog": world.load_catalog, "choose_channel_from_catalog": world.choose,
        "forward_without_tag_safe": world.forward, "generate_thumbnail_with_timeout": world.generate,
        "upload_thumbnail_document": world.upload, "delete_source_after_verify": world.delete, "copy_existing_thumbnail": world.copy_existing,
        "organizer_state_save": lambda state: saves.append(json.loads(json.dumps(state))),
        "load_json": lambda path, default: (copy.deepcopy(case["state"]) if case.get("state") is not None else default)
        if path == t.ORGANIZER_STATE_FILE else {},
        "time": SimpleNamespace(monotonic=lambda: next(clock), strftime=lambda fmt: "2026-12-26T12:00:00"),
        "ORGANIZER_STATE_FILE": t.ORGANIZER_STATE_FILE,
    }
    keep = {k: getattr(t, k) for k in patches}
    keep_print, keep_input = builtins.print, builtins.input

    def fake_input(prompt=""):
        world.events.append(["input", prompt])
        if not world.answers:
            raise EOFError("EOF when reading a line")
        return world.answers.pop(0)

    for k, v in patches.items():
        setattr(t, k, v)
    builtins.print = lambda *a, end="\n", flush=False: lines.append(" ".join(str(x) for x in a))
    builtins.input = fake_input
    opts = case.get("options", {})
    try:
        asyncio.run(t.telegram_channel_organizer_main(
            client_override=world.client if opts.get("has_client") else None,
            source_override=SOURCE if opts.get("source") else None,
            repair_override=REPAIR if opts.get("repair") else None,
            trash_override=TRASH if opts.get("trash") else None,
            auto_confirm=opts.get("auto_confirm", False),
            disconnect_client=opts.get("disconnect_client", True)))
    finally:
        for k, v in keep.items():
            setattr(t, k, v)
        builtins.print, builtins.input = keep_print, keep_input
    state_file = str(t.ORGANIZER_STATE_FILE)
    return {**case, "lines": [ln.replace(state_file, "<state file>") for ln in lines], "events": world.events, "saves": saves,
            "stores_after": {str(k): sorted(v.values(), key=lambda m: m["id"]) for k, v in world.stores.items()}}


def vid(mid, name):
    return {"id": mid, "video": True, "document": ["DocumentAttributeVideo"], "file": {"name": name, "mime": "video/mp4"}}


def img(mid, name):
    return {"id": mid, "document": ["DocumentAttributeFilename"], "file": {"name": name, "mime": "image/jpeg"}}


def photo(mid):
    return {"id": mid, "photo": True, "file": {"name": None, "mime": "image/jpeg"}}


BASE = [vid(1, "A.mp4"), img(2, "A.jpg"), vid(3, "B.mp4"), vid(5, "C.mkv"), img(10, "orphan.jpg"), photo(11)]
AUTO = {"auto_confirm": True}
ALL = {"source": True, "repair": True, "trash": True, "auto_confirm": True, "has_client": True}

CASES = [
    {"label": "full run, auto", "source": BASE, "options": AUTO, "me": {"first_name": "Ann"}},
    {"label": "overrides and own client", "source": BASE, "options": ALL, "me": {"username": "ann"}},
    {"label": "own client, no disconnect", "source": BASE, "options": {**ALL, "has_client": False, "disconnect_client": False}},
    {"label": "source given, others chosen", "source": BASE, "options": {"source": True, "auto_confirm": True}},
    {"label": "nothing to do", "source": [vid(1, "A.mp4"), img(2, "A.jpg")], "options": AUTO},
    {"label": "answer yes", "source": BASE, "answers": [" YES "]},
    {"label": "answer no", "source": BASE, "answers": ["n"]},
    {"label": "no answer", "source": BASE, "answers": []},
    {"label": "resumed from the state", "source": BASE, "options": AUTO, "state": {
        "items": {"3": {"source_deleted": True}, "5": {"destination_video_id": 1000, "status": "VIDEO_COPIED"}},
        "orphan_items": {"11": {"destination_message_id": 5000, "status": "COPIED"}}},
     "stores": {"-200": [vid(1000, "C.mkv")], "-300": [img(5000, "x.jpg")]}},
    {"label": "resumed with both ids", "source": [vid(5, "C.mkv")], "options": AUTO,
     "state": {"items": {"5": {"destination_video_id": "1000", "destination_thumbnail_id": 1001}}},
     "stores": {"-200": [vid(1000, "C.mkv"), img(1001, "C.jpg")]}},
    {"label": "saved id is not a number", "source": [vid(5, "C.mkv")], "options": AUTO,
     "state": {"items": {"5": {"destination_video_id": "abc", "destination_thumbnail_id": 1001}}}},
    {"label": "state with a broken section", "source": BASE, "options": AUTO, "state": {"items": [], "version": 2}},
    {"label": "state with a broken record", "source": BASE, "options": AUTO, "state": {"items": {"3": 7}}},
    {"label": "state not an object", "source": [vid(1, "A.mp4"), img(2, "A.jpg")], "options": AUTO, "state": ["x"]},
    {"label": "faults", "source": [vid(1, "A.mp4"), vid(3, "B.mp4"), vid(5, "C.mp4"), vid(7, "D.mp4"), vid(9, "E.mp4"), vid(11, "F.mp4"),
                                   vid(13, "G.mp4"), vid(15, "H.mp4"), vid(17, "I.mp4"), vid(19, "J.mp4"), img(30, "o1.jpg"), img(32, "o2.jpg"),
                                   photo(34), img(36, "o4.jpg"), img(38, "o5.jpg")],
     "options": AUTO, "faults": {"forward": [1], "no_thumb": [3], "empty_thumb": [5], "rename": [7], "upload": ["J.jpg"],
                                 "thumb_rename": ["F.jpg"], "thumb_photo": ["G.jpg"], "delete": [15, 36], "not_video": [17],
                                 "copy": [30], "trash_missing": [32], "trash_photo": [34], "fetch": [5001]}},
    {"label": "thumbnail not next to its video", "source": [vid(1, "A.mp4")], "options": AUTO, "faults": {"gap": [-200]}},
    {"label": "generation fails", "source": [vid(1, "A.mp4")], "options": AUTO, "faults": {"generate": [1]}},
    {"label": "interrupted while choosing", "source": BASE, "faults": {"interrupt_choose": ["REPAIR DESTINATION"]}},
    {"label": "interrupted while repairing", "source": BASE, "options": AUTO, "faults": {"interrupt_generate": [3]}},
    {"label": "login fails", "source": BASE, "options": AUTO, "faults": {"login": [0]}},
    {"label": "falsy saved ids", "source": [vid(5, "C.mkv"), vid(7, "D.mp4")], "options": AUTO,
     "state": {"items": {"5": {"destination_video_id": 0, "destination_thumbnail_id": ""}, "7": {"source_deleted": False, "error": "old",
                                                                                                     "status": "ERROR"}}}},
    {"label": "orphans only", "source": [vid(1, "A.mp4"), img(2, "A.jpg"), img(3, "x.jpg"), photo(4), img(6, "y.jpg")], "options": AUTO,
     "state": {"orphan_items": {"4": {"source_deleted": True}, "6": {"source_deleted": 0}}}},
    {"label": "trash copies checked", "source": [img(3, "x.jpg"), img(5, "y.jpg")], "options": AUTO,
     "faults": {"trash_zero_id": [3], "trash_photo_doc": [5]}},
    {"label": "a blank first name", "source": [], "options": AUTO, "me": {"first_name": "", "username": "bob"}},
    {"label": "an anonymous image document", "source": [{"id": 4, "document": [], "file": {"name": "", "mime": "image/png"}}], "options": AUTO},
]

VERIFY = [
    {"label": "ok", "ids": [1000, 1001], "store": [vid(1000, "A.mp4"), img(1001, "A.jpg")], "expected": "A.mp4"},
    {"label": "no ids", "ids": [0, 1001], "store": [], "expected": "A.mp4"},
    {"label": "no thumb id", "ids": [1000, None], "store": [], "expected": "A.mp4"},
    {"label": "video missing", "ids": [1000, 1001], "store": [img(1001, "A.jpg")], "expected": "A.mp4"},
    {"label": "thumb missing", "ids": [1000, 1001], "store": [vid(1000, "A.mp4")], "expected": "A.mp4"},
    {"label": "not adjacent", "ids": [1000, 1002], "store": [vid(1000, "A.mp4"), img(1002, "A.jpg")], "expected": "A.mp4"},
    {"label": "not a video", "ids": [1000, 1001], "store": [img(1000, "A.zip"), img(1001, "A.jpg")], "expected": "A.mp4"},
    {"label": "a video by its name", "ids": [1000, 1001], "store": [img(1000, "A.mp4"), img(1001, "A.jpg")], "expected": "A.mp4"},
    {"label": "name differs in case only", "ids": [1000, 1001], "store": [vid(1000, "a.MP4"), img(1001, "A.jpg")], "expected": "A.mp4"},
    {"label": "name differs", "ids": [1000, 1001], "store": [vid(1000, "B.mp4"), img(1001, "A.jpg")], "expected": "A.mp4"},
    {"label": "thumb a photo", "ids": [1000, 1001], "store": [vid(1000, "A.mp4"), photo(1001)], "expected": "A.mp4"},
    {"label": "thumb no file", "ids": [1000, 1001], "store": [vid(1000, "A.mp4"), {"id": 1001, "document": []}], "expected": "A.mp4"},
    {"label": "thumb wrong name", "ids": [1000, 1001], "store": [vid(1000, "A.mp4"), img(1001, "B.jpg")], "expected": "A.mp4"},
    {"label": "ids as text", "ids": ["1000", "1001"], "store": [vid(1000, "A.mp4"), img(1001, "A.mp4.jpg")], "expected": "A.mp4"},
    {"label": "id not a number", "ids": ["x", 1001], "store": [], "expected": "A.mp4"},
    {"label": "video id zero", "ids": [1000, 1001], "store": [{**vid(0, "A.mp4"), "key": 1000}, img(1001, "A.jpg")], "expected": "A.mp4"},
    {"label": "thumb id zero", "ids": [1000, 1001], "store": [vid(1000, "A.mp4"), {**img(0, "A.jpg"), "key": 1001}], "expected": "A.mp4"},
    {"label": "thumb photo and document", "ids": [1000, 1001], "store": [vid(1000, "A.mp4"), {**img(1001, "A.jpg"), "photo": True}],
     "expected": "A.mp4"},
]


def verify(case):
    store = {m.get("key", m["id"]): {k: v for k, v in m.items() if k != "key"} for m in case["store"]}

    async def get_messages(entity, ids=None):
        return message(store.get(ids))

    ok, reason = asyncio.run(t.organizer_verify_repair_pair(SimpleNamespace(get_messages=get_messages), REPAIR, case["ids"][0],
                                                            case["ids"][1], case["expected"]))
    return {**case, "ok": ok, "reason": reason}


def build() -> str:
    data = {"runs": [run(c) for c in CASES], "verify": [verify(c) for c in VERIFY]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_organizer_run_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
