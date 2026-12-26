"""Record the smart router's steps around a send (`media_manager/mm_smart_router.py`: `_store_delivery_representative_snapshot`,
`_prepare_transfer_catalogue_caption`, `_prepare_manager_video_delivery`, `_cleanup_verified_delivery_artifacts`) for
`ax_telegram::router_prepare`.

The database, the thumbnail cache, the fingerprints, the metadata pipeline and the caption template are stand-ins that answer or fail
as each case says.

`crates/ax-telegram/tests/router_prepare.rs` replays them.

    python tools/parity/gen_router_prepare_vectors.py            # rewrite the cases
    python tools/parity/gen_router_prepare_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import json
import sys
import tempfile
import threading
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "router_prepare_cases.json"

from telegram_archive.core import telegram_identity, telegram_range_transport  # noqa: E402
from telegram_archive.engines import delivery_ledger  # noqa: E402
from telegram_archive.engines import thumbnail_cache as tc  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402
from telegram_archive.metadata import fingerprint  # noqa: E402


def raise_if(a):
    if isinstance(a, str) and a.startswith("error:"):
        _, cls, text = a.split(":", 2)
        raise (getattr(builtins, cls, None) or type(cls, (Exception,), {}))(text)
    return a


BLOBS = {"big": b"B" * 300, "small": b"S" * 10, "local": b"L" * 300, "cached": b"C" * 20, "empty": b""}


def video(mid, name="Clip.mp4"):
    return {"id": mid, "file": {"name": name}}


def message(spec):
    if spec is None:
        return None
    return SimpleNamespace(id=spec["id"], file=SimpleNamespace(name=spec["file"]["name"]) if spec.get("file") else None)


def chan(cid):
    return None if cid is None else SimpleNamespace(id=cid)


class Res:
    def __init__(self, row):
        self.row = row

    def fetchone(self):
        return self.row


def run(case, fn):
    calls = []
    td = Path(tempfile.mkdtemp())
    peers = case.get("peers", {})

    def peer(entity):
        a = peers.get(str(entity.id), str(entity.id))
        calls.append(["peer", entity.id])
        return raise_if(a)

    class DB:
        lock = threading.Lock()

        def __init__(self):
            self.conn = self

        def execute(self, sql, params):
            if sql.startswith("SELECT oshash"):
                calls.append(["stored", params[0], params[1]])
                a = raise_if(case.get("stored"))
                return Res(None if a is None else {"oshash": a["oshash"]})
            if sql.startswith("UPDATE media SET oshash"):
                calls.append(["save", params[0], params[2], params[3]])
                raise_if(case.get("save"))
                return Res(None)
            if sql.startswith("SELECT * FROM media"):
                calls.append(["row", params[0], params[1]])
                return Res(raise_if(case.get("row")))
            raise AssertionError(sql)

        def commit(self):
            pass

        def log(self, text, level):
            calls.append(["log", text, level])
            raise_if(case.get("log"))

    db = DB() if case.get("db", True) else None

    def file_of(name):
        p = td / f"{name}.bin"
        p.write_bytes(BLOBS[name])
        return p

    def rep_path(path):
        calls.append(["rep_path", Path(path).name])
        a = raise_if(case.get("rep_path"))
        return td / "missing.bin" if a is None else file_of(a)

    def cached(db_, channel_id, message_id):
        calls.append(["still", channel_id, message_id])
        a = raise_if(case.get("still"))
        return None if a is None else (BLOBS[a], "image/jpeg")

    def store_thumb(db_, dest, vid, thumb, mime, w, h, data, kind, flag):
        calls.append(["store", dest, vid, thumb, data.decode(), [mime, w, h, kind, flag]])
        raise_if(case.get("store"))

    def copy_frames(db_, destination_channel=None, destination_video_message_id=None, source_row=None, file_path=None):
        if file_path is not None:
            calls.append(["frames_local", destination_channel, destination_video_message_id, Path(file_path).name])
            raise_if(case.get("frames_local"))
        else:
            calls.append(["frames_source", destination_channel, destination_video_message_id, dict(source_row)])
            raise_if(case.get("frames_source"))

    def oshash_file(path):
        calls.append(["oshash_file", Path(path).name])
        return raise_if(case.get("oshash_file"))

    def oshash_tg(source_range):
        calls.append(["oshash_tg", source_range.id])
        return raise_if(case.get("oshash_tg"))

    async def identify(db_, channel_id=None, message_id=None, filename=None, oshash=None, force=None, suggest_only=None):
        calls.append(["identify", channel_id, message_id, filename, oshash])
        return raise_if(case.get("identify"))

    def fields(db_, channel_id, message_id, msg):
        calls.append(["fields", channel_id, message_id])
        return dict(raise_if(case.get("fields", {"title": "T"})))

    def render(template, values, limit):
        calls.append(["render", limit])
        raise_if(case.get("render"))
        return "CAP:" + json.dumps(values, sort_keys=True, separators=(",", ":"), ensure_ascii=False)

    def cleanup(name):
        def f(*args):
            calls.append([name, *[Path(a).name if isinstance(a, Path) else a for a in args if a is not db]])
            raise_if(case.get(name))
        return f

    patches = {
        (t, "canonical_peer_id"): peer,
        (telegram_identity, "canonical_peer_id"): peer,
        (tc, "local_playback_snapshot_path"): rep_path,
        (tc, "playback_snapshot_cached_sync"): cached,
        (tc, "_store_thumb_sync"): store_thumb,
        (tc, "cleanup_telegram_delivery_contact_sheet"): cleanup("cleanup_sheet"),
        (tc, "cleanup_local_generated_snapshot_set"): cleanup("cleanup_set"),
        (tc, "cleanup_local_delivery_artifacts"): cleanup("cleanup_local"),
        (delivery_ledger, "copy_delivery_preview_frames"): copy_frames,
        (fingerprint, "oshash_file"): oshash_file,
        (t, "oshash_from_source"): oshash_tg,
        (telegram_range_transport, "DirectTelegramRangeSource"): lambda c, m, loop, fingerprint_lane=False: m,
        (t, "identify_video"): identify,
        (t, "_video_fields"): fields,
        (t, "render_caption"): render,
        (t, "sender_settings"): lambda db_: {"template": "T"},
        (t.config, "now_iso"): lambda: "NOW",
        (builtins, "print"): lambda *a, **k: calls.append(["print", " ".join(str(x) for x in a)]),
    }
    keep = {k: getattr(k[0], k[1]) for k in patches}
    for (mod, name), value in patches.items():
        setattr(mod, name, value)
    try:
        got = fn(case, db, td)
        result = {"result": got}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": [type(exc).__name__, str(exc)]}
    finally:
        for (mod, name), value in keep.items():
            setattr(mod, name, value)
    return {**case, **result, "calls": calls}


def store(case, db, td):
    sheet = None
    if case.get("sheet"):
        sheet = td / "Clip_contact-sheet.jpg"
        sheet.write_bytes(b"GRID")
        if case["sheet"] != "none":
            (td / "Clip_representative.jpg").write_bytes(BLOBS[case["sheet"]])
    local = td / case["local"] if case.get("local") else None
    return asyncio.run(t._store_delivery_representative_snapshot(
        db, chan(case["dest"]), case["video_id"], case.get("thumb_id", 0), source=chan(case.get("source")),
        source_video=message(case.get("video")), generated_sheet=sheet, local_video_path=local))


STILLS = [
    {"label": "no database", "db": False, "dest": -9, "video_id": 50, "sheet": "big"},
    {"label": "beside the sheet", "dest": -9, "video_id": 50, "thumb_id": 51, "sheet": "big", "source": -1, "video": video(5)},
    {"label": "beside, too small, then cached", "dest": -9, "video_id": 50, "sheet": "small", "source": -1, "video": video(5), "still": "cached"},
    {"label": "no still beside, local", "dest": -9, "video_id": 50, "sheet": "none", "local": "m.mkv", "rep_path": "local"},
    {"label": "beside the sheet, with a local file", "dest": -9, "video_id": 50, "sheet": "big", "local": "m.mkv", "rep_path": "local"},
    {"label": "local still too small", "dest": -9, "video_id": 50, "local": "m.mkv", "rep_path": "small"},
    {"label": "local still path fails", "dest": -9, "video_id": 50, "local": "m.mkv", "rep_path": "error:OSError:no", "source": -1,
     "video": video(5), "still": "cached"},
    {"label": "cached", "dest": -9, "video_id": 50, "source": -1, "video": video(5), "still": "cached", "row": {"source_channel": "-1", "x": 1}},
    {"label": "cached empty", "dest": -9, "video_id": 50, "source": -1, "video": video(5), "still": "empty"},
    {"label": "cached none", "dest": -9, "video_id": 50, "source": -1, "video": video(5), "still": None},
    {"label": "cached fails", "dest": -9, "video_id": 50, "source": -1, "video": video(5), "still": "error:KeyError:x"},
    {"label": "source peer fails", "dest": -9, "video_id": 50, "source": -1, "video": video(5), "peers": {"-1": "error:ValueError:bad"},
     "still": "cached"},
    {"label": "source peer fails, id zero", "dest": -9, "video_id": 50, "source": 0, "video": video(5), "peers": {"0": "error:ValueError:bad"},
     "sheet": "big"},
    {"label": "source peer not a number", "dest": -9, "video_id": 50, "source": -1, "video": video(5), "peers": {"-1": "abc"}, "still": "cached"},
    {"label": "no source video", "dest": -9, "video_id": 50, "source": -1, "sheet": "big"},
    {"label": "no row", "dest": -9, "video_id": 50, "source": -1, "video": video(5), "sheet": "big", "row": None},
    {"label": "row fails", "dest": -9, "video_id": 50, "source": -1, "video": video(5), "sheet": "big", "row": "error:RuntimeError:locked"},
    {"label": "source frames fail, log fails", "dest": -9, "video_id": 50, "source": -1, "video": video(5), "sheet": "big", "row": None,
     "frames_source": "error:ValueError:nope", "log": "error:OSError:disk"},
    {"label": "local frames", "dest": -9, "video_id": 50, "local": "m.mkv", "rep_path": "local", "source": -1, "video": video(5)},
    {"label": "local frames fail", "dest": -9, "video_id": 50, "local": "m.mkv", "rep_path": "local", "frames_local": "error:RuntimeError:x"},
    {"label": "destination peer fails", "dest": -9, "video_id": 50, "sheet": "big", "peers": {"-9": "error:ValueError:no peer"}},
    {"label": "store fails", "dest": -9, "video_id": 50, "sheet": "big", "store": "error:RuntimeError:full"},
    {"label": "nothing at all", "dest": -9, "video_id": 50},
]


def transfer(case, db, td):
    return asyncio.run(t._prepare_transfer_catalogue_caption(db, chan(case.get("source", -1)), message(case.get("video", video(5)))))


TRANSFERS = [
    {"label": "no database", "db": False},
    {"label": "caption"},
    {"label": "fields fail", "fields": "error:KeyError:'media'"},
    {"label": "render fails", "render": "error:ValueError:bad template"},
    {"label": "source not a number", "peers": {"-1": "x"}},
    {"label": "source peer fails", "peers": {"-1": "error:TypeError:no"}},
]


def prepare(case, db, td):
    local = td / case["local"] if case.get("local") else None
    return asyncio.run(t._prepare_manager_video_delivery(None, db, chan(case.get("source", -1)), message(case.get("video", video(5))), local))


MATCH = {"best": {"title": "Better", "performers": ["P"]}}
PREPS = [
    {"label": "no database", "db": False},
    {"label": "stored", "stored": {"oshash": " abc "}, "identify": MATCH},
    {"label": "stored a number", "stored": {"oshash": 12}, "identify": {"best": None}},
    {"label": "stored empty, telegram", "stored": {"oshash": "  "}, "oshash_tg": "h1", "identify": {}},
    {"label": "no row, telegram", "stored": None, "oshash_tg": "h1", "identify": MATCH},
    {"label": "no row, local", "stored": None, "local": "m.mkv", "oshash_file": "h2", "identify": ["not", "a", "dict"]},
    {"label": "read fails", "stored": "error:RuntimeError:locked", "oshash_tg": "h3", "identify": None},
    {"label": "hash fails", "stored": None, "oshash_tg": "error:ConnectionError:reset", "identify": MATCH},
    {"label": "save fails", "stored": {"oshash": None}, "oshash_tg": "h4", "save": "error:RuntimeError:readonly", "identify": MATCH},
    {"label": "identify fails", "stored": {"oshash": "abc"}, "identify": "error:TimeoutError:slow"},
    {"label": "match locked", "stored": {"oshash": "abc"}, "identify": MATCH, "fields": {"title": "T", "mapping_locks": ["title"]}},
    {"label": "match not usable", "stored": {"oshash": "abc"}, "identify": {"best": {"performers": 5}}},
    {"label": "fields fail", "stored": {"oshash": "abc"}, "identify": MATCH, "fields": "error:KeyError:x"},
    {"label": "render fails", "stored": {"oshash": "abc"}, "identify": None, "render": "error:ValueError:bad"},
    {"label": "nameless video", "video": {"id": 6, "file": None}, "stored": {"oshash": "abc"}, "identify": None},
    {"label": "source not a number", "peers": {"-1": "x"}},
]


def clean(case, db, td):
    local = td / case["local"] if case.get("local") else None
    t._cleanup_verified_delivery_artifacts(chan(case.get("source")), message(case.get("video")), local_video_path=local, db=db,
                                           temporary_local_video=case.get("temporary", False))
    return None


CLEANS = [
    {"label": "telegram", "source": -1, "video": video(5)},
    {"label": "no source", "video": video(5)},
    {"label": "no video", "source": -1},
    {"label": "id zero", "source": -1, "video": video(0)},
    {"label": "peer zero", "source": -1, "video": video(5), "peers": {"-1": "0"}},
    {"label": "local", "source": -1, "video": video(5), "local": "m.mkv"},
    {"label": "temporary local", "local": "m.mkv", "temporary": True},
    {"label": "temporary, no database", "local": "m.mkv", "temporary": True, "db": False},
    {"label": "sheet clean fails", "source": -1, "video": video(5), "local": "m.mkv", "cleanup_sheet": "error:PermissionError:denied"},
    {"label": "set clean fails", "local": "m.mkv", "temporary": True, "cleanup_set": "error:OSError:busy"},
    {"label": "peer fails", "source": -1, "video": video(5), "peers": {"-1": "error:ValueError:x"}},
    {"label": "peer not a number", "source": -1, "video": video(5), "peers": {"-1": "x"}},
]


def build() -> str:
    data = {
        "stills": [run(c, store) for c in STILLS],
        "transfers": [run(c, transfer) for c in TRANSFERS],
        "preps": [run(c, prepare) for c in PREPS],
        "cleans": [run(c, clean) for c in CLEANS],
    }
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_router_prepare_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
