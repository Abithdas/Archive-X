"""Record the smart router's delivery preparation (`media_manager/mm_smart_router.py`: `_caption_values_with_provider_match`,
`_select_manager_thumbnail`, `_select_manager_thumbnail_with_retry`) for `ax_telegram::router_delivery`.

The thumbnail cache, the probe and the database are stand-ins that answer, fail or hand over files as each case says; PIL is real.

`crates/ax-telegram/tests/router_delivery.rs` replays them.

    python tools/parity/gen_router_delivery_vectors.py            # rewrite the cases
    python tools/parity/gen_router_delivery_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import io
import json
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "router_delivery_cases.json"

from PIL import Image  # noqa: E402

from telegram_archive.core import internal_media  # noqa: E402
from telegram_archive.engines import thumbnail_cache as tc  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

MATCHES = [
    [{"title": "Old", "studio": "S0"}, None],
    [{"title": "Old"}, {}],
    [{"title": "Old"}, {"title": "  New  ", "studio": " Studio ", "performers": ["A", " B ", "A", ""], "tags": ["x", " y", "x", None, 0],
                        "date": " 2020-01-02 "}],
    [{"title": "Old", "mapping_locks": ["Title", " SITE ", "performer"]}, {"title": "New", "studio": "S", "performers": ["A"], "tags": ["t"]}],
    [{"mapping_locks": "title"}, {"title": "New", "site": "Site only"}],
    [{"mapping_locks": "eltit"}, {"title": "New"}],
    [{"mapping_locks": {"title": 1}}, {"title": "New"}],
    [{"mapping_locks": None}, {"title": 5, "studio": 0, "site": 7.5, "date": 20200102}],
    [{}, {"performer_details": [{"name": " Ann "}, {"name": None}, {"other": 1}, "Bob", 3], "performers": ["ignored"]}],
    [{}, {"performer_details": [], "performers": "AB"}],
    [{}, {"performers": {"Ann": 1, "Bob": 2}, "tags": "ab"}],
    [{}, {"tags": [["a", "b"], {"k": True}, False, 1.0, 1e20, 1e-07]}],
    [{}, {"title": ["a", 'b"c'], "studio": {"x": None}}],
    [{}, {"title": "   ", "studio": "", "date": "  "}],
    [{}, {"performers": 5}],
    [{}, {"tags": 3}],
    [{"mapping_locks": 1}, {"title": "x"}],
    [{}, ["not", "a", "dict"]],
    [{}, "text"],
]


def match_case(values, m):
    try:
        return {"values": values, "match": m, "out": t._caption_values_with_provider_match(values, m)}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        return {"values": values, "match": m, "error": [type(exc).__name__, str(exc)]}


def jpeg():
    buf = io.BytesIO()
    Image.new("RGB", (4, 4), (10, 20, 30)).save(buf, "JPEG")
    return buf.getvalue()


JPEG = jpeg()


def blob(name):
    return {"jpeg": JPEG, "garbage": b"not an image at all", "empty": b"", "rep": b"R" * 300}[name]


V = "DocumentAttributeVideo"


def video(mid, name="Clip.mp4"):
    return {"id": mid, "video": True, "document": [{"class": V, "w": 1, "h": 1}], "file": {"name": name, "mime": "video/mp4"}}


def message(spec):
    if spec is None:
        return None
    file = SimpleNamespace(name=spec["file"].get("name")) if spec.get("file") else None
    return SimpleNamespace(id=spec["id"], file=file)


SHEETS = [
    {"label": "local, cached", "local": "movie.mkv", "fallback": False, "display": "movie.mkv", "local_cached": "jpeg"},
    {"label": "local, nothing cached", "local": "movie.mkv", "fallback": False, "display": "movie.mkv", "local_cached": None},
    {"label": "local, cached empty", "local": "movie.mkv", "fallback": False, "display": "movie.mkv", "local_cached": "empty"},
    {"label": "local, made", "local": "dir/movie.mkv", "fallback": True, "display": "Shown Name.mp4", "probe": {"duration": 3},
     "ensure_local": "jpeg", "rep_path": "rep", "force": True},
    {"label": "local, probe fails", "local": "movie.mkv", "fallback": True, "video": video(4), "probe": "error:ValueError:bad file",
     "ensure_local": "jpeg", "rep_path": None},
    {"label": "local, made fails", "local": "movie.mkv", "fallback": True, "display": "x.mp4", "probe": {}, "ensure_local": "error:RuntimeError:ffmpeg died"},
    {"label": "local, still path fails", "local": "movie.mkv", "fallback": True, "display": "x.mp4", "probe": {}, "ensure_local": "jpeg",
     "rep_path": "error:OSError:no"},
    {"label": "local, no names", "local": "movie.mkv", "fallback": True, "probe": {}, "ensure_local": "jpeg"},
    {"label": "no video", "fallback": True, "display": "x.mp4"},
    {"label": "no database", "fallback": True, "video": video(5), "db": False},
    {"label": "saved frames", "fallback": False, "video": video(6, "a.b.mov"), "saved": ["jpeg", "image/jpeg"], "still": "rep"},
    {"label": "saved frames, none", "fallback": False, "video": video(6), "saved": None},
    {"label": "saved frames fail", "fallback": False, "video": video(6), "saved": "error:sqlite3.OperationalError:locked"},
    {"label": "made from Telegram", "fallback": True, "video": video(7, None), "ensure": ["jpeg", "IMAGE/JPEG"], "still": None, "force": True},
    {"label": "made, still fails", "fallback": True, "video": video(7), "ensure": ["jpeg", "image/jpeg"], "still": "error:KeyError:x"},
    {"label": "made, not an image type", "fallback": True, "video": video(7), "ensure": ["jpeg", "video/mp4"]},
    {"label": "made, no type", "fallback": True, "video": video(7), "ensure": ["jpeg", None]},
    {"label": "made, empty", "fallback": True, "video": video(7), "ensure": ["empty", "image/jpeg"]},
    {"label": "made, garbage", "fallback": True, "video": video(7), "ensure": ["garbage", "image/jpeg"]},
    {"label": "made, none", "fallback": True, "video": video(7), "ensure": None},
    {"label": "made fails", "fallback": True, "video": video(7), "ensure": "error:ConnectionError:reset"},
    {"label": "dotted display", "fallback": True, "display": ".hidden", "video": video(8), "ensure": ["jpeg", "image/png"]},
    {"label": "empty display", "fallback": True, "display": "", "video": video(8, "Real.mp4"), "ensure": ["jpeg", "image/png"]},
    {"label": "display a root", "fallback": True, "display": "/", "video": video(8), "ensure": ["jpeg", "image/png"]},
    {"label": "display ends in a slash", "fallback": True, "display": "dir/", "video": video(8), "ensure": ["jpeg", "image/png"]},
]

RETRIES = [
    {"label": "saved only, there", "fallback": False, "video": video(6), "saved": [["jpeg", "image/jpeg"]]},
    {"label": "saved only, none", "fallback": False, "video": video(6), "saved": [None]},
    {"label": "saved only, fails", "fallback": False, "video": video(6), "saved": ["error:ValueError:locked"]},
    {"label": "first try", "fallback": True, "video": video(7), "ensure": [["jpeg", "image/jpeg"]]},
    {"label": "second try", "fallback": True, "video": video(7), "ensure": ["error:ConnectionError:reset", ["jpeg", "image/jpeg"]]},
    {"label": "none then there", "fallback": True, "video": video(7), "ensure": [None, ["jpeg", "image/jpeg"]]},
    {"label": "fails twice", "fallback": True, "video": video(7), "ensure": [["garbage", "image/jpeg"], "error:TimeoutError:slow"]},
    {"label": "none twice", "fallback": True, "video": video(7), "ensure": [None, None]},
    {"label": "local saved only, none", "fallback": False, "local": "m.mkv", "display": "m.mkv", "local_cached": [None]},
    {"label": "local fails twice", "fallback": True, "local": "m.mkv", "display": "m.mkv", "probe": {}, "ensure_local": ["error:RuntimeError:a", "error:RuntimeError:b"]},
    {"label": "no names twice", "fallback": True},
    {"label": "local saved only, empty", "fallback": False, "local": "m.mkv", "display": "m.mkv", "local_cached": ["empty"]},
    {"label": "local made empty twice", "fallback": True, "local": "m.mkv", "display": "m.mkv", "probe": {}, "ensure_local": ["empty", "empty"]},
]


class Raised(Exception):
    pass


def answer(a, td, name):
    """The stand-in's answer: an error raised, a file written, bytes, or nothing."""
    if isinstance(a, str) and a.startswith("error:"):
        _, cls, text = a.split(":", 2)
        raise (getattr(builtins, cls, None) or type(cls.split(".")[-1], (Exception,), {}))(text)
    return a


def run_sheet(case, retry):
    calls = []
    td = Path(tempfile.mkdtemp())
    store = td / "store"
    store.mkdir()
    out_dir = td / "out"
    out_dir.mkdir()
    queues = {k: (list(case[k]) if retry and isinstance(case.get(k), list) and k in ("saved", "ensure", "local_cached", "ensure_local")
                  else None) for k in ("saved", "ensure", "local_cached", "ensure_local")}

    def take(k):
        q = queues[k]
        return q.pop(0) if q is not None else case.get(k)

    def file_of(name):
        p = store / f"{name}.bin"
        p.write_bytes(blob(name))
        return p

    def local_cached(path, **_):
        calls.append(["local_cached", Path(path).name])
        a = answer(take("local_cached"), td, "")
        return None if a is None else file_of(a)

    def probe(path):
        calls.append(["probe", Path(path).name])
        return answer(case.get("probe"), td, "")

    async def ensure_local(db, path, metadata=None, force=False, **_):
        calls.append(["ensure_local", Path(path).name, metadata, force])
        return file_of(answer(take("ensure_local"), td, ""))

    def rep_path(path):
        calls.append(["rep_path", Path(path).name])
        a = answer(case.get("rep_path"), td, "")
        return store / "missing.bin" if a is None else file_of(a)

    def saved(db, channel_id, message_id):
        calls.append(["saved", channel_id, message_id])
        a = answer(take("saved"), td, "")
        return None if a is None else (blob(a[0]), a[1])

    async def ensure(db, adapter, channel_id, message_id, message=None, force=False):
        calls.append(["ensure", channel_id, message_id, message.id, force])
        a = answer(take("ensure"), td, "")
        return None if a is None else (blob(a[0]), a[1])

    def still(db, channel_id, message_id):
        calls.append(["still", channel_id, message_id])
        a = answer(case.get("still"), td, "")
        return None if a is None else (blob(a), "image/jpeg")

    patches = {
        (tc, "local_playback_contact_sheet_cached_sync"): local_cached,
        (tc, "ensure_local_playback_contact_sheet"): ensure_local,
        (tc, "local_playback_snapshot_path"): rep_path,
        (tc, "playback_snapshot_sheet_from_saved_frames_sync"): saved,
        (tc, "ensure_playback_snapshot_sheet"): ensure,
        (tc, "playback_snapshot_cached_sync"): still,
        (internal_media, "probe"): probe,
        (t, "canonical_peer_id"): lambda s: str(s.id),
        (t, "MEDIA_MANAGER_DB"): object() if case.get("db", True) else None,
        (builtins, "print"): lambda *a, **k: calls.append(["print", " ".join(str(x) for x in a)]),
    }
    keep = {k: getattr(k[0], k[1], None) for k in patches}
    for (mod, name), value in patches.items():
        setattr(mod, name, value)
    kwargs = {"generate_fallback": case["fallback"], "local_video_path": (td / case["local"]) if case.get("local") else None,
              "display_name": case.get("display"), "force_snapshot": case.get("force", False)}
    fn = t._select_manager_thumbnail_with_retry if retry else t._select_manager_thumbnail
    try:
        got = asyncio.run(fn(None, SimpleNamespace(id=-1001), message(case.get("video")), str(out_dir), **kwargs))
        data, kind, path, thumb = got
        result = {"data": None if data is None else data.hex(), "kind": kind, "path": None if path is None else Path(path).name,
                  "thumb": thumb}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": [type(exc).__name__, str(exc)]}
    finally:
        for (mod, name), value in keep.items():
            setattr(mod, name, value)
    files = {p.name: p.read_bytes().hex() for p in sorted(out_dir.iterdir())}
    return {**case, **result, "calls": calls, "files": files}


def build() -> str:
    data = {
        "jpeg": JPEG.hex(),
        "matches": [match_case(v, m) for v, m in MATCHES],
        "sheets": [run_sheet(c, False) for c in SHEETS],
        "retries": [run_sheet(c, True) for c in RETRIES],
    }
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_router_delivery_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
