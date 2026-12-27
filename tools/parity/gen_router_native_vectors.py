"""Record the smart router's move of a natively streamable video (`media_manager/mm_smart_router.py`: `process_native_pair`) for
`ax_telegram::router_native`.

Every step the move is made of (the caption, the contact sheet, the sends, the checks, the deletes, the saved state) is a stand-in that
answers or fails as each case says, so the cases pin down the order of the steps, what the state entry holds at each save, and where a
failure stops the move.

`crates/ax-telegram/tests/router_native.rs` replays them.

    python tools/parity/gen_router_native_vectors.py            # rewrite the cases
    python tools/parity/gen_router_native_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import copy
import json
import sys
from contextlib import asynccontextmanager
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "router_native_cases.json"

from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402


def raise_if(a):
    if isinstance(a, str) and a.startswith("error:"):
        _, cls, text = a.split(":", 2)
        raise (getattr(builtins, cls, None) or type(cls, (Exception,), {}))(text)
    return a


SHEET = {"data": "GRID", "kind": "playback-contact-sheet-36", "path": "Clip_contact-sheet.jpg"}
SOURCE = {"id": -100, "title": "Source", "username": None}
DEST = {"id": -200, "title": "Main", "username": None}


def run(case):
    calls = []
    entry = copy.deepcopy(case.get("entry", {}))
    saves = [0]
    src = SimpleNamespace(**SOURCE)
    dest = SimpleNamespace(**case.get("dest", DEST))

    def message(spec):
        return None if spec is None else SimpleNamespace(id=spec["id"], file=SimpleNamespace(name=spec.get("name")))

    async def get_messages(entity, ids=None):
        calls.append(["get", entity.id, ids])
        return message(raise_if(case.get("get", {"id": 5, "name": "Clip.mp4"})))

    async def caption(db, source, video):
        calls.append(["caption", source.id, video.id])
        return raise_if(case.get("caption", "CAP"))

    async def sheet(client, source, video, td, explicit_thumbnail_id=None, generate_fallback=None, force_snapshot=None):
        calls.append(["sheet", source.id, video.id, explicit_thumbnail_id, generate_fallback, force_snapshot,
                      Path(td).is_dir() and Path(td).name.startswith("tg_router_")])
        a = raise_if(case.get("sheet", SHEET))
        return (a["data"].encode(), a["kind"], None if a["path"] is None else Path(td) / a["path"], None)

    async def watchdog(work, timeout=None, label=None):
        calls.append(["watchdog", timeout, label])
        return await work

    @asynccontextmanager
    async def lock(destination):
        calls.append(["lock", destination.id])
        try:
            yield
        finally:
            calls.append(["unlock", destination.id])

    async def send(client, destination, video, cover, caption=None):
        calls.append(["send", destination.id, video.id, cover.decode(), caption])
        return SimpleNamespace(id=raise_if(case.get("send", 50)))

    async def delete_dest(client, destination, ids):
        calls.append(["delete_dest", destination.id, ids])
        raise_if(case.get("delete_dest"))

    async def upload(client, destination, cover, video_name):
        calls.append(["upload", destination.id, cover.decode(), video_name])
        a = raise_if(case.get("upload", 51))
        return None if a is None else SimpleNamespace(id=a)

    async def verify(client, destination, video_id, thumbnail_id, expected_video_name=None, destination_mode=None,
                     expected_source=None, require_adjacent=True):
        calls.append(["verify", destination.id, video_id, thumbnail_id, expected_video_name, destination_mode, expected_source.id,
                      require_adjacent])
        return tuple(raise_if(case.get("verify", [True, "video + thumbnail pair verified"])))

    async def resolve(client, source, video, db, known_message_id=None):
        calls.append(["resolve", source.id, video.id, known_message_id])
        return raise_if(case.get("resolve"))

    async def store(db, destination, video_id, thumb_id, source=None, source_video=None, generated_sheet=None):
        calls.append(["store", destination.id, video_id, thumb_id, source.id, source_video.id,
                      None if generated_sheet is None else Path(generated_sheet).name])
        return raise_if(case.get("store", True))

    def cleanup(source, video, db=None):
        calls.append(["cleanup", source.id, video.id])

    async def delete_source(client, source, ids):
        calls.append(["delete_source", source.id, ids])
        raise_if(case.get("delete_source"))

    def mark(db, source, message_id):
        calls.append(["mark", source.id, message_id])
        raise_if(case.get("mark"))

    def save(state):
        saves[0] += 1
        calls.append(["save", copy.deepcopy(entry)])
        if case.get("fail_save") == saves[0]:
            raise OSError("disk full")

    patches = {
        "_prepare_transfer_catalogue_caption": caption,
        "_select_manager_thumbnail_with_retry": sheet,
        "_await_thumbnail_watchdog": watchdog,
        "_destination_delivery_lock": lock,
        "send_existing_video_with_cover": send,
        "delete_messages": delete_dest,
        "upload_thumbnail_bytes_document": upload,
        "verify_destination_pair": verify,
        "_resolve_associated_source_thumbnail_for_move": resolve,
        "_store_delivery_representative_snapshot": store,
        "_cleanup_verified_delivery_artifacts": cleanup,
        "delete_source_after_verify": delete_source,
        "_mark_moved_source_thumbnail_deleted": mark,
        "save_router_state": save,
    }
    keep = {k: getattr(t, k) for k in patches}
    keep_print = builtins.print
    for k, v in patches.items():
        setattr(t, k, v)
    builtins.print = lambda *a, **k: calls.append(["print", " ".join(str(x) for x in a)])
    try:
        asyncio.run(t.process_native_pair(SimpleNamespace(get_messages=get_messages), src, dest, case.get("record", {"message_id": 5}),
                                          entry, "MAIN_STREAMABLE", db=None))
        error = None
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        error = [type(exc).__name__, str(exc)]
    finally:
        for k, v in keep.items():
            setattr(t, k, v)
        builtins.print = keep_print
    return {**case, "error": error, "calls": calls, "final": entry}


LEGACY = {"destination_video_id": 50, "destination_thumbnail_id": 49, "thumbnail_kind": "photo", "status": "PAIR_COPIED"}
CASES = [
    {"label": "fresh", "record": {"message_id": 5, "thumbnail_id": 6}, "resolve": 6},
    {"label": "source gone", "get": None},
    {"label": "source read fails", "get": "error:ConnectionError:reset"},
    {"label": "id as text", "record": {"message_id": "5"}},
    {"label": "id not a number", "record": {"message_id": "five"}},
    {"label": "no id", "record": {}},
    {"label": "nameless video", "get": {"id": 5, "name": None}},
    {"label": "caption fails", "caption": "error:ValueError:bad"},
    {"label": "sheet unavailable", "sheet": "error:ContactSheetUnavailable:Needs snapshots"},
    {"label": "sheet empty", "sheet": {"data": "", "kind": "playback-contact-sheet-36", "path": None}},
    {"label": "sheet with no path", "sheet": {"data": "GRID", "kind": "playback-contact-sheet-36", "path": None}},
    {"label": "already there", "entry": {"destination_video_id": 50, "destination_thumbnail_id": 51, "thumbnail_kind": "playback-contact-sheet-36",
                                         "status": "PAIR_COPIED", "error": "old"}},
    {"label": "legacy thumbnail", "entry": LEGACY, "upload": 52},
    {"label": "legacy, no kind", "entry": {"destination_video_id": 50, "destination_thumbnail_id": 49}, "upload": 52},
    {"label": "legacy delete fails", "entry": LEGACY, "delete_dest": "error:RuntimeError:not allowed"},
    {"label": "legacy id as text", "entry": {**LEGACY, "destination_thumbnail_id": "49"}, "upload": 52},
    {"label": "legacy id not a number", "entry": {**LEGACY, "destination_thumbnail_id": "x"}},
    {"label": "video only", "entry": {"destination_video_id": 50, "status": "VIDEO_COPIED"}},
    {"label": "video id as text", "entry": {"destination_video_id": "50"}, "upload": 51},
    {"label": "video id not a number", "entry": {"destination_video_id": "fifty"}},
    {"label": "video id zero", "entry": {"destination_video_id": 0}},
    {"label": "thumbnail before video", "entry": {"destination_video_id": 60}, "upload": 59},
    {"label": "thumbnail same as video", "upload": 50},
    {"label": "no thumbnail message", "upload": None},
    {"label": "no thumbnail message, negative video id", "entry": {"destination_video_id": -5}, "upload": None},
    {"label": "send fails", "send": "error:ConnectionError:reset"},
    {"label": "upload fails", "upload": "error:TimeoutError:slow"},
    {"label": "verify fails", "verify": [False, "thumbnail filename mismatch"]},
    {"label": "verify raises", "verify": "error:RuntimeError:boom"},
    {"label": "known source thumbnail", "entry": {"source_thumbnail_message_id_to_delete": 6}, "resolve": 6},
    {"label": "known one gone", "entry": {"source_thumbnail_message_id_to_delete": 6}, "resolve": None},
    {"label": "known one replaced", "entry": {"source_thumbnail_message_id_to_delete": 6}, "resolve": 7},
    {"label": "known as text", "entry": {"source_thumbnail_message_id_to_delete": "6"}, "resolve": "6"},
    {"label": "known not a number", "entry": {"source_thumbnail_message_id_to_delete": "x"}},
    {"label": "thumbnail is the video", "resolve": 5},
    {"label": "resolved zero", "resolve": 0},
    {"label": "resolve fails", "resolve": "error:KeyError:x"},
    {"label": "store fails", "resolve": 6, "store": "error:RuntimeError:db"},
    {"label": "delete fails", "resolve": 6, "delete_source": "error:RuntimeError:still there"},
    {"label": "mark fails", "resolve": 6, "mark": "error:ValueError:no"},
    {"label": "first save fails", "fail_save": 1},
    {"label": "last save fails", "fail_save": 3},
    {"label": "verify-failed save fails", "verify": [False, "x"], "fail_save": 3},
    {"label": "username destination", "dest": {"id": -300, "title": None, "username": "vids"}},
    {"label": "bare destination", "dest": {"id": -400, "title": None, "username": None}},
]


def build() -> str:
    data = {"source": SOURCE, "destination": DEST, "cases": [run(c) for c in CASES]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_router_native_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
