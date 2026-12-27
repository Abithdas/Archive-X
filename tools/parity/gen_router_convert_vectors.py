"""Record the smart router's move of a video that needs converting (`media_manager/mm_smart_router.py`:
`process_converted_or_fallback`) and the caption's name swap (`mm_vertical_mover.py`: `caption_with_converted_name`) for
`ax_telegram::router_convert`.

Every step (the download, the conversion, the contact sheet, the sends, the checks, the deletes, the saved state) is a stand-in that
answers or fails as each case says. The temporary folder's path is written as `<td>`.

`crates/ax-telegram/tests/router_convert.rs` replays them.

    python tools/parity/gen_router_convert_vectors.py            # rewrite the cases
    python tools/parity/gen_router_convert_vectors.py --check    # fail when they are out of date (CI)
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

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "router_convert_cases.json"

from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

CAPTIONS = [
    ["Watch Clip.mkv now", "Clip.mkv", "Clip.mp4"],
    ["", "Clip.mkv", "Clip.mp4"],
    ["x", "", "Clip.mp4"],
    ["x", "Clip.mkv", ""],
    ["same Clip.mp4", "Clip.mp4", "Clip.mp4"],
    ["dir/a.mkv and a.mkv", "dir/a.mkv", "a.mp4"],
    ["only a.mkv here", "dir/a.mkv", "a.mp4"],
    ["only a.mkv here", "dir/a.mkv", "b.mp4"],
    ["no name here", "dir/a.mkv", "a.mp4"],
    ["dotted .hidden", ".hidden", ".hidden.mp4"],
    ["a. b", "a.", "a.mp4"],
    ["Clip.MKV Clip.mkv", "Clip.mkv", "Clip.mp4"],
]


def raise_if(a):
    if isinstance(a, str) and a.startswith("error:"):
        _, cls, text = a.split(":", 2)
        raise (getattr(builtins, cls, None) or type(cls, (Exception,), {}))(text)
    return a


SOURCE = {"id": -100, "title": "Source", "username": None}
DESTS = {"MAIN_STREAMABLE": {"id": -200, "title": "Main", "username": None}, "VERTICAL": {"id": -300, "title": "Vertical", "username": None}}
META = {"width": 1920, "height": 1080, "video_codec": "h264", "duration": 60.0}
SHEET = {"data": "GRID", "kind": "playback-contact-sheet-36", "path": "Clip_contact-sheet.jpg"}


def run(case):
    calls = []
    entry = copy.deepcopy(case.get("entry", {}))
    saves = [0]
    src = SimpleNamespace(**SOURCE)
    dests = {k: SimpleNamespace(**v) for k, v in case.get("dests", DESTS).items()}
    tds = []

    def message(spec):
        if spec is None:
            return None
        return SimpleNamespace(id=spec["id"], file=SimpleNamespace(name=spec.get("name"), size=spec.get("size", 0)), video=True,
                               document=None, media=None)

    async def get_messages(entity, ids=None):
        calls.append(["get", entity.id, ids])
        if ids == case.get("record", {}).get("message_id", 5) or str(ids) == str(case.get("record", {}).get("message_id", 5)):
            return message(raise_if(case.get("get", {"id": 5, "name": "Clip.mkv", "size": 5 * 1024 * 1024})))
        raise_if(case.get("get_thumb"))
        return SimpleNamespace(id=ids)

    async def caption(db, source, video):
        calls.append(["caption", source.id, video.id])
        return raise_if(case.get("caption", "Watch Clip.mkv"))

    def progress(name, db=None, job_id=None):
        return f"DL:{name}"

    def conv_progress(name, db=None, job_id=None):
        return f"CONV:{name}"

    async def download(client, source, video, path, progress_callback=None):
        tds.append(str(Path(path).parent) if Path(path).parent.name.startswith("tg_router_convert_") else str(Path(path).parents[1]))
        calls.append(["download", source.id, video.id, Path(path).name, progress_callback is not None])
        raise_if(case.get("download"))

    async def wait_for(work, timeout=None):
        calls.append(["wait_for", timeout])
        return await work

    async def convert(input_path, output_path, on_progress=None):
        calls.append(["convert", Path(input_path).name, Path(output_path).name, on_progress])
        a = raise_if(case.get("meta", META))
        if not case.get("no_output"):
            Path(output_path).write_bytes(b"V" * case.get("out_bytes", 2048))
        return dict(a)

    async def sheet(client, source, video, td, explicit_thumbnail_id=None, generate_fallback=None, local_video_path=None,
                    display_name=None, force_snapshot=None):
        calls.append(["sheet", source.id, video.id, explicit_thumbnail_id, generate_fallback, force_snapshot, Path(local_video_path).name,
                      display_name, Path(td).name.startswith("tg_router_convert_")])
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

    async def send_local(client, destination, path, cover, caption=None, progress_callback=None, status_callback=None,
                         supports_streaming=None):
        calls.append(["send_local", destination.id, Path(path).name, Path(path).exists(), cover.decode(), caption, progress_callback,
                      status_callback, supports_streaming])
        return SimpleNamespace(id=raise_if(case.get("send", 50)))

    async def delete_dest(client, destination, ids):
        calls.append(["delete_dest", destination.id, ids])
        raise_if(case.get("delete_dest"))

    async def upload(client, destination, cover, video_name):
        calls.append(["upload", destination.id, cover.decode(), video_name])
        a = raise_if(case.get("upload", 51))
        return None if a is None else SimpleNamespace(id=a)

    async def verify(client, destination, video_id, thumbnail_id, expected_video_name=None, destination_mode=None,
                     expected_meta=None, require_adjacent=True):
        calls.append(["verify", destination.id, video_id, thumbnail_id, expected_video_name, destination_mode, expected_meta,
                      require_adjacent])
        return tuple(raise_if(case.get("verify", [True, "video + thumbnail pair verified"])))

    async def resolve(client, source, video, db, known_message_id=None):
        calls.append(["resolve", source.id, video.id, known_message_id])
        return raise_if(case.get("resolve"))

    def cleanup(source, video, local_video_path=None, db=None, temporary_local_video=False):
        calls.append(["cleanup", source.id, video.id, Path(local_video_path).name, temporary_local_video])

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
        "_manager_download_progress_callback": progress,
        "_manager_conversion_progress_callback": conv_progress,
        "download_source_file": download,
        "convert_to_streamable_mp4": convert,
        "_select_manager_thumbnail_with_retry": sheet,
        "_await_thumbnail_watchdog": watchdog,
        "_destination_delivery_lock": lock,
        "send_local_video_with_cover": send_local,
        "progress_printer": lambda label, with_rate=False: f"P:{label}:{with_rate}",
        "upload_status_printer": lambda label: f"S:{label}",
        "delete_messages": delete_dest,
        "upload_thumbnail_bytes_document": upload,
        "verify_destination_pair": verify,
        "_resolve_associated_source_thumbnail_for_move": resolve,
        "_cleanup_verified_delivery_artifacts": cleanup,
        "delete_source_after_verify": delete_source,
        "_mark_moved_source_thumbnail_deleted": mark,
        "save_router_state": save,
    }
    keep = {k: getattr(t, k) for k in patches}
    keep_print, keep_wait = builtins.print, asyncio.wait_for
    for k, v in patches.items():
        setattr(t, k, v)
    builtins.print = lambda *a, **k: calls.append(["print", " ".join(str(x) for x in a)])
    asyncio.wait_for = wait_for
    try:
        asyncio.run(t.process_converted_or_fallback(SimpleNamespace(get_messages=get_messages), src, dests,
                                                    case.get("record", {"message_id": 5}), entry, db=None))
        error = None
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        error = [type(exc).__name__, str(exc)]
    finally:
        for k, v in keep.items():
            setattr(t, k, v)
        builtins.print, asyncio.wait_for = keep_print, keep_wait
    out = {**case, "error": error, "calls": calls, "final": entry}
    text = json.dumps(out, sort_keys=True, ensure_ascii=False)
    for td in tds:
        text = text.replace(td, "<td>")
    return json.loads(text)


V = {"id": 5, "name": "Clip.mkv", "size": 5 * 1024 * 1024}
CASES = [
    {"label": "horizontal", "record": {"message_id": 5}, "resolve": 6},
    {"label": "vertical", "meta": {"width": 1080, "height": 1920, "video_codec": "h264"}},
    {"label": "sizes as text", "meta": {"width": "1080", "height": "1920"}},
    {"label": "no sizes", "meta": {}},
    {"label": "size not a number", "meta": {"width": 1, "height": "tall"}},
    {"label": "no vertical destination", "meta": {"width": 1, "height": 2}, "dests": {"MAIN_STREAMABLE": DESTS["MAIN_STREAMABLE"]}},
    {"label": "small file", "get": {"id": 5, "name": "Clip.mkv", "size": 1024 * 1024 - 1}, "out_bytes": 5 * 1024 * 1024},
    {"label": "exactly a mebibyte", "get": {"id": 5, "name": "Clip.mkv", "size": 1024 * 1024}},
    {"label": "nameless", "get": {"id": 5, "name": None, "size": 10}, "caption": "telegram_5.mp4 x"},
    {"label": "odd extension", "get": {"id": 5, "name": "file.xyz", "size": 10}, "caption": "file.xyz"},
    {"label": "name with a folder", "get": {"id": 5, "name": "dir/b.mkv", "size": 10}, "caption": "see b.mkv"},
    {"label": "with thumbnail", "record": {"message_id": 5, "thumbnail_id": 6}},
    {"label": "thumbnail id as text", "record": {"message_id": 5, "thumbnail_id": "6"}},
    {"label": "thumbnail id not a number", "record": {"message_id": 5, "thumbnail_id": "six"}},
    {"label": "thumbnail read fails", "record": {"message_id": 5, "thumbnail_id": 6}, "get_thumb": "error:ConnectionError:reset"},
    {"label": "source gone", "get": None},
    {"label": "no id", "record": {}},
    {"label": "caption fails", "caption": "error:ValueError:bad"},
    {"label": "download fails", "download": "error:TimeoutError:slow"},
    {"label": "conversion fails", "meta": "error:RuntimeError:ffmpeg exited 1"},
    {"label": "conversion times out", "meta": "error:TimeoutError:"},
    {"label": "no converted file", "no_output": True},
    {"label": "failure save fails", "meta": "error:RuntimeError:x", "fail_save": 1},
    {"label": "converted save fails", "fail_save": 1},
    {"label": "sheet fails", "sheet": "error:ContactSheetUnavailable:Needs snapshots"},
    {"label": "sheet empty", "sheet": {"data": "", "kind": "k", "path": None}},
    {"label": "already there", "entry": {"destination_video_id": 50, "destination_thumbnail_id": 51, "thumbnail_kind": "playback-contact-sheet-36"}},
    {"label": "legacy thumbnail", "entry": {"destination_video_id": 50, "destination_thumbnail_id": 49}, "upload": 52},
    {"label": "send fails", "send": "error:ConnectionError:reset"},
    {"label": "thumbnail before video", "upload": 40},
    {"label": "verify fails", "verify": [False, "converted width mismatch"]},
    {"label": "known source thumbnail", "entry": {"source_thumbnail_message_id_to_delete": 6}, "resolve": 6},
    {"label": "known one gone", "entry": {"source_thumbnail_message_id_to_delete": 6, "error": "old"}, "resolve": None},
    {"label": "thumbnail is the video", "resolve": 5},
    {"label": "resolved zero", "resolve": 0},
    {"label": "delete fails", "resolve": 6, "delete_source": "error:RuntimeError:still there"},
    {"label": "mark fails", "resolve": 6, "mark": "error:ValueError:no"},
    {"label": "bare destination", "dests": {"MAIN_STREAMABLE": {"id": -400, "title": None, "username": None}}},
]


def build() -> str:
    data = {
        "captions": [[c, s, n, t.caption_with_converted_name(c, s, n)] for c, s, n in CAPTIONS],
        "source": SOURCE,
        "cases": [run(c) for c in CASES],
    }
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_router_convert_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
