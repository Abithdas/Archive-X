"""Record the channel cleanup job (`media_manager/mm_vertical_mover.py`: `channel_cleanup_job_main`) for `ax_telegram::channel_cleanup`.

The real job runs, with the organizer's own orphan step, against stand-ins for Telegram, the state files, the caption and the
thumbnail; every call they take is recorded.

`crates/ax-telegram/tests/channel_cleanup.rs` replays them.

    python tools/parity/gen_channel_cleanup_vectors.py            # rewrite the cases
    python tools/parity/gen_channel_cleanup_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import copy
import json
import sys
import time
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(Path(__file__).resolve().parent))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "channel_cleanup_cases.json"

import gen_organizer_run_vectors as org  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

NOW = "2026-12-27T10:00:00"
CHANS = {-100: "Source", -110: "Second", -300: "Trash"}


def chan(cid):
    return org.chan(cid, CHANS[cid])


def message(spec):
    m = org.message(spec)
    if m is not None:
        m.message = spec.get("text")
    return m


def raise_(spec):
    raise (getattr(t, spec["class"], None) or getattr(builtins, spec["class"], None) or type(spec["class"], (Exception,), {}))(spec["text"])


def vid(mid, name, text=None):
    return {**org.vid(mid, name), "text": text}


img, photo = org.img, org.photo
AUDIT = {"videos": [vid(1, "A.mp4", ""), vid(3, "B.mp4", "cap"), vid(5, "C.mkv", "ok")], "matches": {"1": img(2, "A.jpg"), "5": img(6, "C.jpg")},
         "orphans": [img(10, "orphan.jpg"), photo(11)]}


def run(case):
    calls = []
    answers = list(case.get("answers", []))
    choices = [chan(c) for c in case.get("choices", [-100, -300])]
    audits = case.get("audits", {})
    store = {}
    for a in [AUDIT, *audits.values()]:
        for v in a["videos"]:
            store[v["id"]] = v
    store.update({int(k): v for k, v in case.get("store", {}).items()})
    faults = case.get("faults", {})

    def fault(name, key=None):
        spec = faults.get(name if key is None else f"{name}:{key}")
        if spec:
            raise_(spec)

    class Client:
        async def get_messages(self, chat, ids=None):
            if int(chat.id) == -300:
                calls.append(["get_message", int(chat.id), ids])
                spec = case.get("trash_check", {"id": ids, "document": ["DocumentAttributeFilename"], "file": {"name": "x.jpg", "mime": "image/jpeg"}})
                return message(spec) if spec else None
            calls.append(["fetch_video", int(chat.id), ids])
            fault("fetch", ids)
            if ids in case.get("gone", []):
                return None
            return message(store[ids]) if ids in store else None

        async def disconnect(self):
            calls.append(["disconnect"])

    async def login(config):
        calls.append(["login"])
        return Client()

    async def catalog(client):
        calls.append(["load_catalog"])
        return []

    async def choose(client, catalog, label, blocked_ids=None, show_catalog=True):
        calls.append(["choose", label, sorted(blocked_ids or []), show_catalog])
        return choices.pop(0)

    def load_json(path, default):
        if path == t.CHANNEL_CLEANUP_STATE_FILE:
            return copy.deepcopy(case.get("saved", {}))
        if path == t.ORGANIZER_STATE_FILE:
            return copy.deepcopy(case.get("organizer", {}))
        return {}

    async def scan(client, source):
        calls.append(["scan", int(source.id)])
        fault("scan", int(source.id))
        a = audits.get(str(int(source.id)), AUDIT)
        return {"videos": [message(v) for v in a["videos"]], "matches": {int(k): message(v) for k, v in a["matches"].items()},
                "orphan_images": [message(o) for o in a["orphans"]]}

    async def find_thumb(client, source, fresh):
        calls.append(["find_thumb", int(source.id), int(fresh.id)])
        fault("find_thumb", int(fresh.id))
        spec = case.get("old_thumbs", {"1": img(2, "A.jpg")}).get(str(int(fresh.id)))
        return message(spec) if spec else None

    async def caption(client, db, source, fresh):
        calls.append(["caption", int(source.id), int(fresh.id)])
        fault("caption", int(fresh.id))
        return case.get("captions", {}).get(str(int(fresh.id)), f"Title {int(fresh.id)}")

    async def select(client, source, fresh, td, explicit_thumbnail_id=None, generate_fallback=True, force_snapshot=False):
        calls.append(["select_thumb", int(source.id), int(fresh.id)])
        fault("select", int(fresh.id))
        cover = case.get("covers", {}).get(str(int(fresh.id)), f"cover{int(fresh.id)}")
        return (cover.encode() if cover else b"", case.get("kind", "SNAPSHOT"), None, None)

    async def watchdog(coro, timeout=None, label=None):
        return await coro

    async def copy_video(client, source, destination, fresh, mode, td, cover_bytes=None, caption=None):
        calls.append(["copy_video", int(source.id), int(fresh.id), cover_bytes.decode(), caption])
        fault("copy", int(fresh.id))
        new_id = 1000 + int(fresh.id)
        store[new_id] = {**store.get(int(fresh.id), {}), "id": new_id, "text": case.get("verified_text", {}).get(str(int(fresh.id)), caption)}
        return SimpleNamespace(id=new_id)

    async def upload(client, source, cover, name):
        calls.append(["upload_thumb", int(source.id), cover.decode(), name])
        return SimpleNamespace(id=2000 + len([c for c in calls if c[0] == "upload_thumb"]))

    async def verify(client, source, video_id, thumb_id, expected_video_name=None, destination_mode=None, expected_source=None, require_adjacent=False):
        calls.append(["verify", int(source.id), video_id, thumb_id, expected_video_name, int(expected_source.id)])
        fault("verify", video_id - 1000)
        return tuple(case.get("verify", {}).get(str(video_id - 1000), [True, "ok"]))

    async def delete(client, source, ids):
        calls.append(["delete", int(source.id), list(ids)])
        fault("delete", ids[0])

    async def copy_existing(client, trash, source, image, name, td):
        calls.append(["copy_existing", int(trash.id), int(source.id), int(image.id), name])
        fault("copy_existing", int(image.id))
        return SimpleNamespace(id=3000 + int(image.id))

    def ask(prompt, default=False):
        calls.append(["ask_yes_no", prompt, default])
        return answers.pop(0) if answers else True

    def inp(prompt=""):
        calls.append(["input", prompt])
        return case.get("count", "1")

    patches = {"STARTUP_IMPORT_ERRORS": case.get("startup_errors", []), "load_json": load_json, "login_and_get_client": login,
               "load_channel_catalog": catalog, "choose_channel_from_catalog": choose,
               "channel_cleanup_state_save": lambda s: calls.append(["save_cleanup", copy.deepcopy(s)]),
               "organizer_state_save": lambda s: calls.append(["save_state", copy.deepcopy(s)]),
               "organizer_scan_full_channel": scan, "find_source_thumbnail": find_thumb, "_prepare_manager_video_delivery": caption,
               "_select_manager_thumbnail_with_retry": select, "_await_thumbnail_watchdog": watchdog, "copy_media_to_destination": copy_video,
               "upload_thumbnail_bytes_document": upload, "verify_destination_pair": verify, "delete_source_after_verify": delete,
               "copy_existing_thumbnail": copy_existing, "ask_yes_no": ask}
    keep = {k: getattr(t, k) for k in patches}
    keep_print, keep_input, keep_strftime = builtins.print, builtins.input, time.strftime
    for k, v in patches.items():
        setattr(t, k, v)
    builtins.print = lambda *a, end="\n", flush=False, **k: calls.append(["print", " ".join(str(x) for x in a)])
    builtins.input = inp
    time.strftime = lambda fmt, *a: NOW
    o = case.get("options", {})
    try:
        asyncio.run(t.channel_cleanup_job_main(
            client_override=Client() if o.get("has_client") else None,
            source_overrides=[chan(c) for c in o["sources"]] if o.get("sources") is not None else None,
            trash_override=chan(o["trash"]) if o.get("trash") else None,
            auto_confirm=o.get("auto_confirm", False), disconnect_client=o.get("disconnect", True)))
        result = {"ok": True}
    except BaseException as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": [type(exc).__name__, str(exc)]}
    finally:
        for k, v in keep.items():
            setattr(t, k, v)
        builtins.print, builtins.input, time.strftime = keep_print, keep_input, keep_strftime
    return {**case, "store": {str(k): v for k, v in store.items()}, "result": result, "calls": calls}


AUTO = {"auto_confirm": True}
CASES = [
    {"label": "prerequisites missing", "startup_errors": ["telethon is not installed"]},
    {"label": "no channel count", "count": "x"},
    {"label": "a count below one", "count": " 0 "},
    {"label": "cleaned", "options": AUTO},
    {"label": "asked and refused", "answers": [False]},
    {"label": "asked and accepted", "answers": [True]},
    {"label": "two channels chosen", "count": "2", "choices": [-100, -110, -300], "options": AUTO,
     "audits": {"-110": {"videos": [vid(21, "Z.mp4", "")], "matches": {}, "orphans": []}}},
    {"label": "given channels and trash", "options": {"has_client": True, "sources": [-100, -110], "trash": -300, "auto_confirm": True, "disconnect": False},
     "audits": {"-110": {"videos": [], "matches": {}, "orphans": []}}},
    {"label": "given channels, trash chosen", "options": {"sources": [-100], "auto_confirm": True}, "choices": [-300]},
    {"label": "an empty list of given channels", "options": {"sources": [], "auto_confirm": True}},
    {"label": "deleted but not complete", "options": AUTO, "saved": {"items": {"-100:1": {"status": "ERROR", "source_deleted": True}}}},
    {"label": "only orphans", "options": AUTO, "audits": {"-100": {"videos": [vid(5, "C.mkv", "ok")], "matches": {"5": img(6, "C.jpg")}, "orphans": [photo(11)]}}},
    {"label": "nothing to clean", "options": AUTO, "audits": {"-100": {"videos": [vid(5, "C.mkv", "ok")], "matches": {"5": img(6, "C.jpg")}, "orphans": []}}},
    {"label": "already cleaned items", "options": AUTO,
     "saved": {"items": {"-100:1": {"status": "COMPLETE", "source_deleted": True}, "3": {"status": "COMPLETE", "source_deleted": True}}},
     "organizer": {"orphan_items": {"-100:10": {"source_deleted": True}, "11": {"source_deleted": True}}}},
    {"label": "an empty record gives way to the legacy one", "options": AUTO,
     "saved": {"items": {"-100:1": {}, "1": {"status": "COMPLETE", "source_deleted": True}}}, "organizer": {"orphan_items": {"-100:10": None, "10": {"source_deleted": True}}}},
    {"label": "a saved record that is not an object", "options": AUTO, "saved": {"items": {"3": 5}}},
    {"label": "the video is gone", "options": AUTO, "gone": [1]},
    {"label": "no longer a video", "options": AUTO, "store": {"1": img(1, "A.jpg")}},
    {"label": "no old thumbnail found", "options": AUTO, "faults": {"find_thumb:1": {"class": "ConnectionError", "text": "x"}}},
    {"label": "no caption, thumbnail there", "options": AUTO, "captions": {"1": ""}},
    {"label": "no caption, thumbnail missing", "options": AUTO, "captions": {"3": ""}},
    {"label": "no cover", "options": AUTO, "covers": {"1": ""}},
    {"label": "needs snapshots", "options": AUTO, "faults": {"select:1": {"class": "ContactSheetUnavailable", "text": "no saved snapshots"}}},
    {"label": "replacement not verified", "options": AUTO, "verify": {"3": [False, "thumbnail is not adjacent"]}},
    {"label": "caption not kept", "options": AUTO, "verified_text": {"1": "Other"}},
    {"label": "caption kept with spaces", "options": AUTO, "verified_text": {"1": "  Title 1 "}},
    {"label": "deleting fails", "options": AUTO, "faults": {"delete:3": {"class": "PermissionError", "text": "no rights"}}},
    {"label": "copying fails", "options": AUTO, "faults": {"copy:1": {"class": "OSError", "text": "disk"}}},
    {"label": "cancelled while copying", "options": AUTO, "faults": {"copy:1": {"class": "KeyboardInterrupt", "text": ""}}},
    {"label": "orphan copy fails", "options": AUTO, "faults": {"copy_existing:10": {"class": "ConnectionError", "text": "flood"}}},
    {"label": "orphan not in the trash", "options": AUTO, "trash_check": None},
    {"label": "orphan copy not a document", "options": AUTO, "trash_check": {"id": 3010, "photo": True}},
    {"label": "orphan copied before", "options": AUTO, "organizer": {"orphan_items": {"-100:10": {"destination_message_id": 77, "status": "COPIED"}}}},
    {"label": "scan fails", "options": AUTO, "faults": {"scan:-100": {"class": "ConnectionError", "text": "history"}}},
    {"label": "cleanup state not an object", "options": AUTO, "saved": [1, 2]},
]


def build() -> str:
    data = {"audit": AUDIT, "chans": {str(k): v for k, v in CHANS.items()}, "now": NOW, "cases": [run(c) for c in CASES]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_channel_cleanup_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
