"""Record the media manager's source download (`media_manager/telegram_media_manager.py`: `_download_media_governed`,
`download_source_file`) on the fake Telegram, for `ax_telegram::source_download`.

Each case downloads a message of a world of the fake Telegram (`tools/tests/fake_telegram.py`) into a temporary folder with the real
functions. What is kept: the result (the path, or the error), the files left in the folder (length and SHA-256), every `getFile`
read and the count of each call, and what was reported (progress, status, completion, the manager's lines, sleeps, Telegram's own
download when it is used).

`crates/ax-telegram/tests/source_download.rs` runs `ax_telegram::source_download` on the Rust fake over the same world.

    python tools/parity/gen_source_download_vectors.py            # rewrite the cases
    python tools/parity/gen_source_download_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import contextlib
import hashlib
import json
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools" / "tests"))
sys.path.insert(0, str(ROOT / "tools" / "parity"))
OUT = ROOT / "crates" / "ax-telegram" / "tests" / "source_download_cases.json"

import importlib  # noqa: E402

import fake_telegram as fake  # noqa: E402
from gen_fake_telegram_vectors import plain_error  # noqa: E402
from telegram_archive.core import aligned_telegram_range as atr  # noqa: E402
from telegram_archive.core import scan_range_cache  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

KIB, MIB = fake.ONE_KIB, fake.ONE_MIB
CH = -1001000000001
missing = object()


@contextlib.contextmanager
def patched(obj, **values):
    keep = {k: obj.__dict__.get(k, missing) for k in values}
    for k, v in values.items():
        setattr(obj, k, v)
    try:
        yield
    finally:
        for k, v in keep.items():
            if v is missing:
                delattr(obj, k)
            else:
                setattr(obj, k, v)


def world(size, document=True, **extra):
    msg = {"id": 10, "text": "clip"}
    if document:
        msg["document"] = {"id": 7001, "name": "clip.mp4", "mime": "video/mp4", "size": size}
    return {"channels": [{"id": CH, "title": "Source", "messages": [msg]}], **extra}


def flood(call, seconds):
    return {"method": "get_file", "call": call, "error": "flood_wait", "seconds": seconds}


def case(name, size, *, op="governed", reporter=True, target="out/clip.mp4", to_path=True, thumb=False, existing=None, fallback=None,
         document=True, **w):
    return {"name": name, "world": world(size, document, **w), "op": op, "reporter": reporter, "target": target, "to_path": to_path,
            "thumb": thumb, "existing": existing, "fallback": fallback}


CASES = [
    case("a small document", 300 * KIB),
    case("chunks across mebibytes", 2 * MIB + 700 * KIB + 3),
    case("a large document gets the manager's reporter", MIB + 5, reporter=False),
    case("a small document without a reporter", 1000, reporter=False),
    case("a read fails: the old file stays", 1300 * KIB, existing="old bytes", faults=[{"method": "get_file", "call": 2, "error": "channel_private"}]),
    case("a read fails without an old file", 1300 * KIB, faults=[{"method": "get_file", "call": 1, "error": "connection"}]),
    case("the reference expires once", 2 * MIB, reference_lifetime=2),
    case("the reference expires and cannot be read again", 2 * MIB,
         faults=[{"method": "get_file", "call": 2, "error": "file_reference_expired", "document": 7001},
                 {"method": "get_messages", "call": 2, "error": "connection"}]),
    case("a floodwait is waited out", MIB, faults=[flood(2, 6)]),
    case("two floodwaits", MIB, faults=[flood(1, 3), flood(2, 4)]),
    case("over an existing file", 4000, existing="old"),
    case("a thumbnail is Telegram's own download", 2 * MIB, thumb=True),
    case("a small thumbnail", 4000, thumb=True),
    case("bytes in memory are Telegram's own download", 2 * MIB, to_path=False),
    case("no document is Telegram's own download", 0, document=False),
    case("the source file", 500 * KIB, op="source"),
    case("the source file into a new folder", 500 * KIB, op="source", target="a/b/c/clip.mp4"),
    case("the source file, Telegram's own download, nothing saved", 0, op="source", document=False, fallback="nothing"),
    case("the source file, Telegram's own download, an empty file", 0, op="source", document=False, fallback="empty"),
    case("the source file, Telegram's own download, a file", 0, op="source", document=False, fallback="file"),
    case("the source file, Telegram's own download under another name", 0, op="source", document=False, fallback="elsewhere"),
    case("a document of no size is Telegram's own download", 0),
]


def files(root):
    out = {}
    for p in sorted(root.rglob("*")):
        if p.is_file():
            data = p.read_bytes()
            out[p.relative_to(root).as_posix()] = {"len": len(data), "sha256": hashlib.sha256(data).hexdigest()}
    return out


def run_case(spec):
    tg = fake.FakeTelegram(json.loads(json.dumps(spec["world"])))
    importlib.reload(scan_range_cache)
    events = []

    async def download_media(media, *args, **kwargs):
        events.append(["download_media", sorted(k for k in kwargs if k != "progress_callback")])
        path = kwargs.get("file")
        how = spec["fallback"] or "file"
        if how == "nothing" or not isinstance(path, str):
            return None
        if how == "elsewhere":
            path = path + ".mp4"
        Path(path).parent.mkdir(parents=True, exist_ok=True)
        Path(path).write_bytes(b"" if how == "empty" else b"own download")
        return path

    tg.download_media = download_media

    async def sleep(seconds, *_a, **_k):
        events.append(["sleep", int(seconds)])

    class Reporter:
        def __call__(self, done, total):
            events.append(["progress", done, total])

        def status(self, text, seconds=0):
            events.append(["status", text, int(seconds)])

        def complete(self, total=None):
            events.append(["complete", total])

    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        target = root / spec["target"]
        if spec["existing"] is not None:
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(spec["existing"])

        async def go():
            msg = await tg.get_messages(CH, ids=10)
            if spec["op"] == "source":
                return await t.download_source_file(tg, None, msg, target, progress_callback=Reporter() if spec["reporter"] else None)
            kwargs = {"file": str(target) if spec["to_path"] else bytes}
            if spec["reporter"]:
                kwargs["progress_callback"] = Reporter()
            if spec["thumb"]:
                kwargs["thumb"] = -1
            return await t._download_media_governed(tg, msg, **kwargs)

        printed = lambda *a, end="\n", flush=False, **k: events.append(["print", " ".join(str(x) for x in a), end])
        with patched(atr.asyncio, sleep=sleep), patched(t, print=printed, MEDIA_MANAGER_DB=None, MEDIA_MANAGER_RUNNER=None, TRANSFER_JOB_ID=None), \
                patched(time, monotonic=lambda: 500.0):
            try:
                got = asyncio.run(go())
                result = {"ok": None if got is None else str(got).replace(str(root), "<root>")}
            except TypeError:
                result = {"error": "no_document"}
            except TimeoutError:
                result = {"error": "cache_wait_timeout"}
            except RuntimeError as exc:
                result = {"error": ["RuntimeError", str(exc).replace(str(root), "<root>")]}
            except OSError as exc:
                result = {"error": ["OSError", str(exc)]} if type(exc) is OSError else plain_error(exc)
            except Exception as exc:  # what Telegram (the fake) raised, after the retries
                result = plain_error(exc)
        left = files(root)
    importlib.reload(scan_range_cache)
    return {**spec, "result": result, "files": left, "reads": [list(r) for r in tg.reads], "calls": dict(sorted(tg.calls.items())), "events": events}


def build() -> str:
    names = [c["name"] for c in CASES]
    assert len(names) == len(set(names)), "case names must be unique"
    return json.dumps({"cases": [run_case(c) for c in CASES]}, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_source_download_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
