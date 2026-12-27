"""Record the second half of moving posted items in a transfer (`media_manager/mm_vertical_mover.py`: `_fetch_messages`,
`_bookkeep_verified_move`, `_complete_deleted_move`, `_media_finish_moves`) for `ax_telegram::transfer_finish`.

The pair checks are Python's own (`verify_pair_messages`); every other collaborator is a stand-in that records what it was given:
the Telegram reads and deletes, the per-video lock, the records of the copy (ledger, hidden source, snapshot, registry, clean-up), the
job state and each video's clock. `time.monotonic` is a counter.

`crates/ax-telegram/tests/transfer_finish.rs` replays them.

    python tools/parity/gen_transfer_finish_vectors.py            # rewrite the cases
    python tools/parity/gen_transfer_finish_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import contextlib
import copy
import json
import sys
import time
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(Path(__file__).resolve().parent))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "transfer_finish_cases.json"

import gen_mover_scan_vectors as scan  # noqa: E402
from telegram_archive.engines import delivery_ledger  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

DEST_ID = 3003


def src(n, name=None, **kw):
    v = scan.vid(n, name=name or f"Clip {n}.mp4", **kw)
    return v


def dvid(mid, name, w=1080, h=1920, native=True, duration=None):
    attr = {"class": "DocumentAttributeVideo", "w": w, "h": h, "rotation": 0}
    if duration is not None:
        attr["duration"] = duration
    return {"id": mid, "video": native, "document": [attr], "file": {"name": name, "mime": "video/mp4", "size": 1000}}


def dthumb(mid, name):
    return {"id": mid, "document": [{"class": "DocumentAttributeFilename"}], "file": {"name": name, "mime": "image/jpeg", "size": 10}}


def item(n, **kw):
    """A posted item: source message n, its pair at 100+2n / 101+2n."""
    it = {"n": n, "message": src(n), "video": 100 + 2 * n, "thumb": 101 + 2 * n, "created": True, "entry": {"status": "PAIR_COPIED"},
          "meta": None, "display": None, "local": None, "generated": None, "dvm": True}
    it.update(kw)
    return it


def pair(it, video=None, thumb=None):
    name = it["display"] or it["message"]["file"]["name"]
    stem = name.rsplit(".", 1)[0]
    return {str(it["video"]): video if video is not None else dvid(it["video"], name), str(it["thumb"]): thumb if thumb is not None else dthumb(it["thumb"], stem + ".jpg")}


def error(spec):
    raise (getattr(builtins, spec["class"], None) or type(spec["class"], (Exception,), {}))(spec["text"])


def run(case):
    calls = []
    items = case["items"]
    destination = {}
    for it in items:
        destination.update(pair(it))
    destination.update(case.get("destination", {}))
    left = set(case.get("source_left", []))
    fail = case.get("fail", {})
    reads = {"n": 0}
    count = {"n": 0}

    def monotonic():
        count["n"] += 1
        n = count["n"]
        return 10.0 + 0.5 * n + (0.25 if n % 3 == 0 else 0.0)

    def maybe(step, mid):
        spec = fail.get(f"{step}:{mid}")
        if spec:
            error(spec)

    class Client:
        async def get_messages(self, chat, ids=None):
            which = "source" if chat is source else "destination"
            reads["n"] += 1
            calls.append(["get_messages", which, list(ids)])
            spec = fail.get(f"get_messages:{reads['n']}")
            if spec:
                error(spec)
            short = case.get("short_read", {}).get(str(reads["n"]))
            if which == "destination":
                got = [scan.message(destination.get(str(i))) if destination.get(str(i)) is not None else None for i in ids]
            else:
                got = [SimpleNamespace(id=i) if i in left else None for i in ids]
            if short is not None:
                got = got[:short] if short >= 0 else got[0]
            return got

    source = SimpleNamespace(id=-1002)
    dest = SimpleNamespace(id=DEST_ID)

    class Clock:
        def __init__(self, key):
            self.key = key

        def resume(self):
            calls.append(["clock", self.key, "resume"])

        def pause(self):
            calls.append(["clock", self.key, "pause"])

        def add(self, step, seconds):
            calls.append(["clock", self.key, "add", step, seconds])

        def mark(self, step):
            calls.append(["clock", self.key, "mark", step])

        def text(self):
            return f"clock {self.key}"

    class Timer:
        def finish(self, clock):
            calls.append(["clock", clock.key, "finish"])

    class Workdir:
        def __init__(self, path):
            self.path = path

        def cleanup(self):
            calls.append(["cleanup_workdir", self.path])

    @contextlib.asynccontextmanager
    async def held(mid):
        calls.append(["lock_video", mid])
        try:
            yield
        finally:
            calls.append(["unlock_video", mid])

    def lock_for(db, source, message):
        return held(message.id)

    async def resolve(client, source, message, db, known_message_id=None):
        calls.append(["resolve_source_thumbnail", message.id, known_message_id])
        maybe("resolve", message.id)
        return case.get("thumbs", {}).get(str(message.id), 0)

    async def record(db, source, message, destination, video_id, thumb_id, client=None, action=None, caption=None, video_meta=None, filename=None,
                     file_path=None, destination_message=None):
        calls.append(["record_verified", message.id, video_id, thumb_id, caption, video_meta, filename, file_path,
                      None if destination_message is None else destination_message.id])
        maybe("record", message.id)

    def hide(db, source_channel=None, source_message_id=None, destination_channel=None, destination_message_id=None, source_deleted=None):
        calls.append(["hide_source", source_message_id, destination_message_id, source_deleted])
        maybe(f"hide{int(source_deleted)}", source_message_id)

    async def snapshot(db, destination, video_id, thumb_id, source=None, source_video=None, generated_sheet=None, local_video_path=None):
        calls.append(["store_snapshot", source_video.id, video_id, thumb_id, generated_sheet, local_video_path])
        maybe("snapshot", source_video.id)

    async def registry(db, client, destination, video_id, thumb_id, destination_message=None):
        calls.append(["sync_registry", video_id, thumb_id, None if destination_message is None else destination_message.id])
        maybe("registry", video_id)

    def cleanup(source, message, local_video_path=None, db=None, temporary_local_video=False):
        calls.append(["cleanup_artifacts", message.id, local_video_path, temporary_local_video])
        maybe("cleanup", message.id)

    def mark_deleted(db, source, thumbnail_message_id):
        calls.append(["mark_source_thumbnail_deleted", thumbnail_message_id])

    async def delete(client, source, ids):
        calls.append(["delete_source_messages", list(ids)])
        maybe("delete", "group")

    async def delete_one(client, source, ids):
        calls.append(["delete_source_after_verify", list(ids)])
        maybe("delete_one", ids[0])

    async def to_thread(fn, *a, **k):
        return fn(*a, **k)

    saves = {"n": 0}

    def save(state):
        saves["n"] += 1
        calls.append(["save_state", copy.deepcopy(state)])
        if saves["n"] in case.get("fail_saves", []):
            raise OSError("disk full")

    state = copy.deepcopy(case.get("state", {}))
    state.setdefault("items", {})
    pendings = []
    for it in items:
        key = f"k{it['n']}"
        state["items"][key] = copy.deepcopy(it["entry"])
        p = t._PendingMove.__new__(t._PendingMove)
        p.__dict__.update(key=key, entry=state["items"][key], message=scan.message(it["message"]), caption=f"caption {it['n']}",
                          dest_video_id=it["video"], dest_thumb_id=it["thumb"], created_media=it["created"],
                          destination_video_message=SimpleNamespace(id=it["video"]) if it["dvm"] else None, prepared_local_video=it["local"],
                          prepared_video_meta=it["meta"], prepared_display_name=it["display"], generated=it["generated"],
                          workdir=Workdir(f"wd{it['n']}"), clock=Clock(key), source_ids=[])
        pendings.append(p)
    db = object() if case.get("db", True) else None

    names = ["_video_lock_for", "_resolve_associated_source_thumbnail_for_move", "_record_verified_transfer_location", "_store_delivery_representative_snapshot",
             "_sync_verified_transfer_destination_registry", "_cleanup_verified_delivery_artifacts", "_mark_moved_source_thumbnail_deleted", "delete_messages",
             "delete_source_after_verify"]
    keep = {k: getattr(t, k) for k in names}
    keep_timer, keep_hide, keep_print, keep_thread, keep_mono = t._transfer_timing.TIMER, delivery_ledger.mark_verified_transfer_source_hidden, builtins.print, asyncio.to_thread, time.monotonic
    (t._video_lock_for, t._resolve_associated_source_thumbnail_for_move, t._record_verified_transfer_location, t._store_delivery_representative_snapshot,
     t._sync_verified_transfer_destination_registry, t._cleanup_verified_delivery_artifacts, t._mark_moved_source_thumbnail_deleted, t.delete_messages,
     t.delete_source_after_verify) = (lock_for, resolve, record, snapshot, registry, cleanup, mark_deleted, delete, delete_one)
    t._transfer_timing.TIMER = Timer()
    delivery_ledger.mark_verified_transfer_source_hidden = hide
    builtins.print = lambda *a, end="\n", flush=False, **k: calls.append(["print", " ".join(str(x) for x in a)])
    asyncio.to_thread = to_thread
    loop = asyncio.new_event_loop()
    loop.time = keep_mono
    time.monotonic = monotonic
    try:
        got = loop.run_until_complete(t._media_finish_moves(Client(), source, dest, pendings, state, case.get("source_mode", "VIDEO"),
                                                            case.get("destination_mode", "VIDEO"), db=db, save_state_fn=save))
        result = {"ok": [None if r is None else [type(r).__name__, str(r)] for r in got]}
    except BaseException as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": [type(exc).__name__, str(exc)]}
    finally:
        time.monotonic = keep_mono
        loop.close()
        for k, v in keep.items():
            setattr(t, k, v)
        t._transfer_timing.TIMER, delivery_ledger.mark_verified_transfer_source_hidden, builtins.print, asyncio.to_thread = keep_timer, keep_hide, keep_print, keep_thread
    return {**case, "result": result, "calls": calls, "final": state, "source_ids": [p.source_ids for p in pendings]}


KEEP = {"config": {"delete_source": False}}
FAIL = {"class": "RuntimeError", "text": "boom"}
CASES = [
    {"label": "one item", "items": [item(1)]},
    {"label": "one item, no database", "items": [item(1)], "db": False},
    {"label": "three items", "items": [item(1), item(2), item(3)]},
    {"label": "no items", "items": []},
    {"label": "source picture found", "items": [item(1)], "thumbs": {"1": 9}},
    {"label": "source picture as text", "items": [item(1)], "thumbs": {"1": "9"}},
    {"label": "source picture is the video", "items": [item(1)], "thumbs": {"1": 1}},
    {"label": "source picture known already", "items": [item(1, entry={"source_thumbnail_message_id_to_delete": 9})], "thumbs": {"1": 9}},
    {"label": "source picture known, now gone", "items": [item(1, entry={"source_thumbnail_message_id_to_delete": "9"})]},
    {"label": "source picture negative", "items": [item(1)], "thumbs": {"1": -4}},
    {"label": "known picture not a number", "items": [item(1, entry={"source_thumbnail_message_id_to_delete": "x"})]},
    {"label": "converted item", "items": [item(1, display="Clip 1 new.mp4", local="/tmp/c.mp4", meta={"width": 1080, "height": 1920, "duration": 0},
                                               generated="/tmp/s.jpg", dvm=False)]},
    {"label": "keeps sources", "items": [item(1), item(2)], "state": KEEP, "thumbs": {"2": 30}},
    {"label": "keeps sources, one fails", "items": [item(1), item(2)], "state": KEEP, "destination": {"104": None}},
    {"label": "delete_source true moves", "items": [item(1)], "state": {"config": {"delete_source": True}}},
    {"label": "pair missing", "items": [item(1)], "destination": {"102": None}},
    {"label": "thumbnail missing", "items": [item(1)], "destination": {"103": None}},
    {"label": "not adjacent", "items": [item(1, thumb=104)]},
    {"label": "not adjacent, resumed", "items": [item(1, thumb=104, created=False)]},
    {"label": "thumbnail before the video", "items": [item(1, video=102, thumb=101)]},
    {"label": "wrong name", "items": [item(1)], "destination": {"102": dvid(102, "Other.mp4")}},
    {"label": "wrong width", "items": [item(1)], "destination": {"102": dvid(102, "Clip 1.mp4", w=720)}},
    {"label": "not native", "items": [item(1)], "destination": {"102": dvid(102, "Clip 1.mp4", native=False)}},
    {"label": "file destination", "items": [item(1)], "destination_mode": "FILE"},
    {"label": "file destination, document", "items": [item(1)], "destination_mode": "FILE", "destination": {"102": dvid(102, "Clip 1.mp4", native=False)}},
    {"label": "converted width mismatch", "items": [item(1, meta={"width": 720})]},
    {"label": "converted meta not a number", "items": [item(1, meta={"width": "wide"})]},
    {"label": "middle one fails to verify", "items": [item(1), item(2), item(3)], "destination": {"104": None}},
    {"label": "destination read fails", "items": [item(1), item(2)], "fail": {"get_messages:1": {"class": "ConnectionError", "text": "down"}}},
    {"label": "destination read short", "items": [item(1)], "short_read": {"1": 1}},
    {"label": "destination read single", "items": [item(1)], "short_read": {"1": -1}},
    {"label": "120 items read in two parts", "items": [item(i) for i in range(1, 61)]},
    {"label": "resolve fails", "items": [item(1), item(2)], "fail": {"resolve:1": FAIL}},
    {"label": "ledger fails", "items": [item(1), item(2)], "fail": {"record:2": FAIL}},
    {"label": "hide source fails", "items": [item(1)], "fail": {"hide0:1": FAIL}},
    {"label": "snapshot fails", "items": [item(1)], "fail": {"snapshot:1": FAIL}},
    {"label": "registry fails", "items": [item(1)], "fail": {"registry:102": FAIL}},
    {"label": "cleanup fails", "items": [item(1)], "fail": {"cleanup:1": FAIL}},
    {"label": "save after verify fail fails", "items": [item(1), item(2)], "destination": {"102": None}, "fail_saves": [1]},
    {"label": "save in records fails", "items": [item(1), item(2)], "fail_saves": [1]},
    {"label": "last save in records fails", "items": [item(1)], "thumbs": {"1": 9}, "fail_saves": [3]},
    {"label": "source still there", "items": [item(1), item(2)], "thumbs": {"2": 30}, "source_left": [30]},
    {"label": "shared source picture", "items": [item(1), item(2)], "thumbs": {"1": 30, "2": 30}},
    {"label": "group delete fails", "items": [item(1), item(2)], "fail": {"delete:group": {"class": "FloodWaitError", "text": "wait"}}},
    {"label": "group delete fails, one by one fails", "items": [item(1), item(2)], "fail": {"delete:group": FAIL, "delete_one:2": FAIL}},
    {"label": "group confirm fails", "items": [item(1), item(2)], "fail": {"get_messages:2": {"class": "TimeoutError", "text": ""}}},
    {"label": "final hide fails", "items": [item(1), item(2)], "fail": {"hide1:1": FAIL}},
    {"label": "final save fails", "items": [item(1)], "fail_saves": [3]},
    {"label": "destination video with id 0", "items": [item(1)], "destination": {"102": dvid(0, "Clip 1.mp4")}},
    {"label": "known picture dropped, then ledger fails", "items": [item(1, entry={"source_thumbnail_message_id_to_delete": 9})], "fail": {"record:1": FAIL}},
    {"label": "other destination mode, document", "items": [item(1)], "destination_mode": "BOTH", "destination": {"102": dvid(102, "Clip 1.mp4", native=False)}},
    {"label": "picture deleted marked", "items": [item(1)], "thumbs": {"1": 9}, "db": False},
]


def build() -> str:
    data = {"destination": DEST_ID, "cases": [run(c) for c in CASES]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_transfer_finish_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
