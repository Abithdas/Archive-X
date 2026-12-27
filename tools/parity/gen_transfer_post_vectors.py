"""Record the first half of moving one item in a transfer (`media_manager/mm_vertical_mover.py`: `_media_post_pair`) for
`ax_telegram::transfer_post`.

Every collaborator is a stand-in that records what it was given and answers as each case says: the source refresh, the download and
conversion, the delivery assets, the caption, the thumbnail selection, the destination look-up and deletes, the cover pre-upload, the
destination lock, the copy and the picture. The item's folder is a real temporary folder, recorded as `TMP`.

`crates/ax-telegram/tests/transfer_post.rs` replays them.

    python tools/parity/gen_transfer_post_vectors.py            # rewrite the cases
    python tools/parity/gen_transfer_post_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import contextlib
import copy
import json
import shutil
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(Path(__file__).resolve().parent))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "transfer_post_cases.json"

import gen_mover_scan_vectors as scan  # noqa: E402
from telegram_archive.engines import delivery_pipeline  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

SRC_KEY, DEST_KEY = "-1002", "-1003"
SHEET = "playback-contact-sheet-36"


def vid(mid=7, w=1080, h=1920, name="Clip One.mp4", native=True, size=1000, mime="video/mp4"):
    return {"id": mid, "video": native, "document": [{"class": "DocumentAttributeVideo", "w": w, "h": h, "rotation": 0}],
            "file": {"name": name, "mime": mime, "size": size}}


FILE = vid(name="Source File.mkv", native=False, mime="application/octet-stream", size=2 * 1024 * 1024)
SMALL_FILE = vid(name="small.avi", native=False, mime="application/octet-stream", size=500)


def answer(spec, default=None):
    spec = default if spec is None else spec
    if isinstance(spec, dict) and "error" in spec:
        e = spec["error"]
        raise (getattr(builtins, e["class"], None) or type(e["class"], (Exception,), {}))(e["text"])
    return spec


def run(case):
    calls = []
    q = {k: list(v) for k, v in case.get("answers", {}).items()}

    def nxt(kind, default):
        queue = q.get(kind)
        return answer(queue.pop(0) if queue else None, default)

    with tempfile.TemporaryDirectory() as base:
        rel = lambda v: v.replace(base, "TMP") if isinstance(v, str) else v  # noqa: E731
        made = {"n": 0}

        class HeldTempDir:
            def __init__(self, prefix):
                made["n"] += 1
                self.path = str(Path(base) / f"wd{made['n']}")
                Path(self.path).mkdir()
                calls.append(["make_workdir", rel(self.path)])

            def __enter__(self):
                return self.path

            def __exit__(self, exc_type, exc, tb):
                if exc_type is not None:
                    self.cleanup()
                return False

            def cleanup(self):
                calls.append(["cleanup_workdir", rel(self.path)])
                shutil.rmtree(self.path, ignore_errors=True)

        class Clock:
            def mark(self, step):
                calls.append(["clock_mark", step])

            def pause(self):
                calls.append(["clock_pause"])

        src, dest = SimpleNamespace(id=-1002), SimpleNamespace(id=-1003)

        class Client:
            async def get_messages(self, chat, ids=None):
                if chat is src:
                    calls.append(["refresh", ids])
                    got = nxt("refresh", case.get("fresh", case.get("message", vid())))
                    return scan.message(got) if got else None
                calls.append(["destination_caption", ids])
                got = nxt("destination", case.get("destination"))
                return None if got is None else SimpleNamespace(id=ids, message=got.get("message"))

        async def download(client, source, message, path, progress_callback=None):
            calls.append(["download_source", message.id, rel(str(path)), progress_callback is not None])
            d = nxt("download", {})
            Path(path).write_bytes(b"d" * d.get("writes", 10))
            if d.get("returns"):
                other = d["returns"].replace("TMP", base)
                Path(other).write_bytes(b"o")
                return Path(other)
            return Path(path)

        async def convert(inp, out, on_progress=None):
            calls.append(["convert", rel(str(inp)), rel(str(out)), on_progress])
            c = nxt("convert", {"writes": 3000, "meta": {"width": 1080, "height": 1920, "duration": 9.5, "video_codec": "h264", "audio_codec": "aac"}})
            if c.get("writes") or c.get("empty"):
                Path(out).write_bytes(b"c" * c.get("writes", 0))
            return c.get("meta")

        async def assets(db, path, source_oshash=None, video_meta=None):
            calls.append(["prepare_delivery_assets", rel(str(path)), video_meta])
            nxt("assets", {})

        async def catalogue(db, source, message):
            calls.append(["catalogue_caption", message.id])
            return nxt("caption", {"text": "Catalogue caption"})["text"]

        async def select(client, source, message, td, explicit_thumbnail_id=None, generate_fallback=True, local_video_path=None, display_name=None,
                         force_snapshot=False):
            calls.append(["select_thumbnail", message.id, rel(td), generate_fallback, rel(None if local_video_path is None else str(local_video_path)), display_name])
            s = nxt("thumbnail", {"cover": "COVER", "kind": SHEET, "generated": "TMP/snap.jpg"})
            gen = s.get("generated")
            return (s["cover"].encode() if s.get("cover") is not None else None, s.get("kind"), None if gen is None else gen.replace("TMP", base), None)

        async def watchdog(awaitable, timeout=None, label=""):
            return await awaitable

        async def delete(client, entity, ids):
            calls.append(["delete_messages", list(ids)])
            nxt("delete", {})

        async def preupload(client, cover, name):
            calls.append(["preupload_cover", cover.decode(), name])
            return nxt("preupload", {"upload": "U1"})["upload"]

        @contextlib.asynccontextmanager
        async def lock(destination):
            calls.append(["lock_destination"])
            try:
                yield
            finally:
                calls.append(["unlock_destination"])

        async def copy_media(client, destination, source, message, mode, td, cover, caption, prepared_local_video=None, prepared_video_meta=None,
                             prepared_display_name=None, cover_upload=None):
            calls.append(["copy_to_destination", message.id, mode, rel(td), cover.decode(), caption,
                          rel(None if prepared_local_video is None else str(prepared_local_video)), prepared_video_meta, prepared_display_name, cover_upload])
            got = nxt("copy", {"id": 50})
            return SimpleNamespace(id=got["id"]) if isinstance(got, dict) else got

        async def picture(client, destination, cover, name, uploaded=None):
            calls.append(["post_picture", cover.decode(), name, uploaded])
            got = nxt("picture", {"id": 51})
            return SimpleNamespace(id=got["id"]) if isinstance(got, dict) else got

        saves = {"n": 0}

        def save(state):
            saves["n"] += 1
            calls.append(["save_state", copy.deepcopy(state)])
            if case.get("fail_save") == saves["n"]:
                raise OSError("disk full")

        names = ["download_source_file", "convert_to_streamable_mp4", "_prepare_transfer_catalogue_caption", "_select_manager_thumbnail_with_retry",
                 "_await_thumbnail_watchdog", "delete_messages", "preupload_cover_file", "_destination_delivery_lock", "copy_media_to_destination",
                 "upload_thumbnail_bytes_document", "_HeldTempDir", "_manager_download_progress_callback", "_manager_conversion_progress_callback"]
        keep = {k: getattr(t, k) for k in names}
        keep_clock, keep_assets, keep_print = t._transfer_timing.ItemClock, delivery_pipeline.prepare_local_delivery_assets, builtins.print
        (t.download_source_file, t.convert_to_streamable_mp4, t._prepare_transfer_catalogue_caption, t._select_manager_thumbnail_with_retry,
         t._await_thumbnail_watchdog, t.delete_messages, t.preupload_cover_file, t._destination_delivery_lock, t.copy_media_to_destination,
         t.upload_thumbnail_bytes_document, t._HeldTempDir) = (download, convert, catalogue, select, watchdog, delete, preupload, lock, copy_media,
                                                               picture, HeldTempDir)
        t._manager_download_progress_callback = lambda name, db=None, job_id=None: "download-progress"
        t._manager_conversion_progress_callback = lambda name, db=None, job_id=None: None
        t._transfer_timing.ItemClock = Clock
        delivery_pipeline.prepare_local_delivery_assets = assets
        builtins.print = lambda *a, end="\n", flush=False, **k: calls.append(["print", rel(" ".join(str(x) for x in a))])
        state = copy.deepcopy(case.get("state", {"items": {}}))
        try:
            p = asyncio.run(t._media_post_pair(Client(), src, dest, scan.message(case.get("message", vid())), state, case.get("source_mode", "VIDEO"),
                                               case.get("destination_mode", "VIDEO"), orientation=case.get("orientation", "VERTICAL"),
                                               cover_policy=case.get("policy", "AUTOMATIC"), save_state_fn=save))
            dvm = p.destination_video_message
            result = {"ok": {"key": p.key, "entry": p.entry, "message": p.message.id, "caption": p.caption, "dest_video_id": p.dest_video_id,
                             "dest_thumb_id": p.dest_thumb_id, "created_media": p.created_media,
                             "destination_video_message": None if dvm is None else {"id": dvm.id},
                             "prepared_local_video": rel(None if p.prepared_local_video is None else str(p.prepared_local_video)),
                             "prepared_video_meta": p.prepared_video_meta, "prepared_display_name": p.prepared_display_name,
                             "generated": rel(None if p.generated is None else str(p.generated)), "workdir": rel(p.workdir.path)}}
        except BaseException as exc:  # noqa: BLE001 - every failure is recorded
            result = {"error": [type(exc).__name__, rel(str(exc))]}
        finally:
            for k, v in keep.items():
                setattr(t, k, v)
            t._transfer_timing.ItemClock, delivery_pipeline.prepare_local_delivery_assets, builtins.print = keep_clock, keep_assets, keep_print
        files = sorted(str(f.relative_to(base)) for f in Path(base).rglob("*") if f.is_file())
        state = json.loads(rel(json.dumps(state)))
        result = json.loads(rel(json.dumps(result)))
    return {**case, "result": result, "calls": json.loads(rel(json.dumps(calls))), "final": state, "files_left": files}


def item(entry):
    return {"items": {f"{SRC_KEY}:{DEST_KEY}:7:VIDEO:VIDEO": entry}}


PREFETCH = {"metadata_prefetch": {f"{SRC_KEY}:7": {"caption": "  Prefetched caption  ", "size": 1}}}
CASES = [
    {"label": "new pair, prefetched caption", "state": {"items": {}, **PREFETCH}},
    {"label": "new pair, catalogue caption"},
    {"label": "prefetched caption empty", "state": {"items": {}, "metadata_prefetch": {f"{SRC_KEY}:7": {"caption": ""}}}},
    {"label": "no items", "state": {}},
    {"label": "items not an object", "state": {"items": []}},
    {"label": "entry status kept", "state": item({"status": "QUEUED", "x": 1})},
    {"label": "source gone", "answers": {"refresh": [{}]}},
    {"label": "no longer eligible", "fresh": vid(w=1920, h=1080)},
    {"label": "no longer eligible, both", "fresh": vid(w=1920, h=1080), "orientation": "BOTH"},
    {"label": "refresh fails", "answers": {"refresh": [{"error": {"class": "ConnectionError", "text": "down"}}]}},
    {"label": "first save fails", "fail_save": 1},
    {"label": "file to video", "message": FILE, "source_mode": "FILE", "state": {"items": {}, f"metadata_prefetch": {f"{SRC_KEY}:7": {"caption": "Source File.mkv | 2 MB"}}}},
    {"label": "small file to video", "message": SMALL_FILE, "fresh": SMALL_FILE, "source_mode": "FILE"},
    {"label": "file without a suffix", "message": vid(name="noext", native=False, mime="video/x-matroska"), "source_mode": "FILE"},
    {"label": "file, download elsewhere, output already there", "message": vid(name="same.mp4", native=False, mime="application/octet-stream"),
     "source_mode": "FILE", "answers": {"download": [{"returns": "TMP/wd1/other.bin"}]}},
    {"label": "file, conversion writes nothing", "message": FILE, "fresh": FILE, "source_mode": "FILE", "answers": {"convert": [{"writes": 0, "meta": {}}]}},
    {"label": "file, conversion writes an empty file", "message": FILE, "fresh": FILE, "source_mode": "FILE", "answers": {"convert": [{"writes": 0, "empty": True, "meta": {}}]}},
    {"label": "file of exactly 1 MiB", "message": vid(name="mib.mkv", native=False, mime="application/octet-stream", size=1024 * 1024), "source_mode": "FILE"},
    {"label": "file, conversion fails", "message": FILE, "fresh": FILE, "source_mode": "FILE", "answers": {"convert": [{"error": {"class": "TimeoutError", "text": ""}}]}},
    {"label": "file, assets fail", "message": FILE, "fresh": FILE, "source_mode": "FILE", "answers": {"assets": [{"error": {"class": "OSError", "text": "no ffmpeg"}}]}},
    {"label": "file, no meta", "message": FILE, "fresh": FILE, "source_mode": "FILE", "answers": {"convert": [{"writes": 10, "meta": None}]}},
    {"label": "file, meta with odd values", "message": FILE, "fresh": FILE, "source_mode": "FILE",
     "answers": {"convert": [{"writes": 10, "meta": {"width": 1920.0, "video_codec": None, "extra": 1}}]}},
    {"label": "file to file", "message": FILE, "fresh": FILE, "source_mode": "FILE", "destination_mode": "FILE"},
    {"label": "no cover", "answers": {"thumbnail": [{"cover": "", "kind": None}]}},
    {"label": "no cover at all", "answers": {"thumbnail": [{"cover": None, "kind": None}]}},
    {"label": "thumbnail fails", "answers": {"thumbnail": [{"error": {"class": "RuntimeError", "text": "watchdog"}}]}},
    {"label": "existing cover policy", "policy": "existing"},
    {"label": "odd cover policy", "policy": "weird", "answers": {"thumbnail": [{"cover": "C2", "kind": "telegram-thumb", "generated": None}]}},
    {"label": "no cover policy", "policy": None},
    {"label": "resumed pair, same caption", "state": item({"destination_video_id": 40, "destination_thumbnail_id": 41}), "destination": {"message": " Catalogue caption "}},
    {"label": "resumed pair, other caption", "state": item({"destination_video_id": 40, "destination_thumbnail_id": 41}), "destination": {"message": "Old"}},
    {"label": "resumed video, other caption", "state": item({"destination_video_id": "40"}), "destination": {"message": None}},
    {"label": "resumed pair, caption with spaces", "state": item({"destination_video_id": 40, "destination_thumbnail_id": 41}),
     "destination": {"message": "Catalogue caption"}, "answers": {"caption": [{"text": "  Catalogue caption "}]}},
    {"label": "resumed video, destination gone", "state": item({"destination_video_id": 40, "destination_thumbnail_id": 41})},
    {"label": "resumed video, look-up fails", "state": item({"destination_video_id": 40}), "answers": {"destination": [{"error": {"class": "ValueError", "text": "x"}}]}},
    {"label": "resumed video, delete fails", "state": item({"destination_video_id": 40}), "destination": {"message": "Old"},
     "answers": {"delete": [{"error": {"class": "RuntimeError", "text": "no rights"}}]}},
    {"label": "resumed video id not a number", "state": item({"destination_video_id": "abc"})},
    {"label": "resumed pair, legacy picture", "state": item({"destination_video_id": 40, "destination_thumbnail_id": 41}), "destination": {"message": "Catalogue caption"},
     "answers": {"thumbnail": [{"cover": "C", "kind": "telegram-thumb"}]}},
    {"label": "resumed video only", "state": item({"destination_video_id": 40}), "destination": {"message": "Catalogue caption"}},
    {"label": "file destination, resumed pair", "destination_mode": "FILE",
     "state": {"items": {f"{SRC_KEY}:{DEST_KEY}:7:VIDEO:FILE": {"destination_video_id": 40, "destination_thumbnail_id": 41}}}},
    {"label": "copy gives an id", "answers": {"copy": [60], "picture": [61]}},
    {"label": "copy gives id zero message", "answers": {"copy": [{"id": 0}]}},
    {"label": "copy fails", "answers": {"copy": [{"error": {"class": "FloodWaitError", "text": "f"}}]}},
    {"label": "picture before the video", "answers": {"copy": [{"id": 50}], "picture": [{"id": 49}]}},
    {"label": "picture gives nothing", "answers": {"picture": [0]}},
    {"label": "video id zero and picture zero", "answers": {"copy": [{"id": 0}], "picture": [0]}},
    {"label": "pre-upload fails", "answers": {"preupload": [{"error": {"class": "OSError", "text": "x"}}]}},
    {"label": "save after copy fails", "fail_save": 4},
]


def build() -> str:
    data = {"default_message": vid(), "cases": [run(c) for c in CASES]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_transfer_post_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
