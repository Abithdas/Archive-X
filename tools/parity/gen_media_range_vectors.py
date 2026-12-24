"""Record the media reader `DirectTelegramRangeSource` (`core/telegram_media_range_resource.py`) on the fake Telegram, for
`ax_telegram::media_range`.

It is the reader of thumbnails, preview prefetch and the media manager. Each case builds one world of the fake Telegram
(`tools/tests/fake_telegram.py`), a fresh shared cache (`scan_range_cache`) that may already hold some ranges, and one reader of
message 10, with or without a governor. It then makes the reads of the case on that one reader, in order: `["range", start,
length]` (the precise reads of the scans, `get_range_sync`) or `["chunk", index]` (a whole MiB, `_get_chunk_sync`). What is kept:
- each read's answer, as its length and SHA-256, or the error;
- every `upload.getFile` the fake was asked for (document, offset, limit), and the count of each call;
- what happened around them, in order: each sleep of a second or more, each success and failure the governor was told of, each
  FloodWait and file-reference refresh the governor was told of, and the bytes each answer brought (`on_bytes`);
- the reader's own counts (requests, bytes received) and the shared cache afterwards (its files with their ranges, the parts claimed).

Not recorded: the waits that only time shows (another reader's claim held past 90 s, a request past 90 s), the pauses under a second
between tries, and the governor's slots. `crates/ax-telegram/tests/media_range.rs` replays the cases on the Rust fake.

    python tools/parity/gen_media_range_vectors.py            # rewrite the cases
    python tools/parity/gen_media_range_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import contextlib
import importlib
import json
import sys
import threading
import time
import types
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools" / "tests"))
sys.path.insert(0, str(ROOT / "tools" / "parity"))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "media_range_cases.json"

import fake_telegram as fake  # noqa: E402
from gen_fake_telegram_vectors import plain_error  # noqa: E402
from telegram_archive.core import aligned_telegram_range as atr  # noqa: E402
from telegram_archive.core import scan_range_cache  # noqa: E402
from telegram_archive.core import telegram_media_range_resource as tmr  # noqa: E402

KIB, MIB = fake.ONE_KIB, fake.ONE_MIB
CH = -1001000000001
SIZE = 3 * MIB + 500
DOC = 7001


def world(size=SIZE, document=True, **extra):
    msg = {"id": 10, "text": "clip"}
    if document:
        msg["document"] = {"id": DOC, "name": "clip.mp4", "mime": "video/mp4", "size": size}
    return {"channels": [{"id": CH, "title": "Source", "messages": [msg]}], **extra}


def get_file_fault(call, error, **more):
    return {"method": "get_file", "call": call, "error": error, **more}


def case(name, reads, *, governor=False, cached=(), **w):
    return {"name": name, "world": world(**w), "reads": [list(r) for r in reads], "governor": governor,
            "cached": [list(c) for c in cached]}


def r(start, length):
    return ["range", start, length]


def c(index):
    return ["chunk", index]


CASES = [
    case("a small precise read", [r(1000, 5000)]),
    case("again: the shared cache answers", [r(1000, 5000), r(2000, 100)]),
    case("across a mebibyte at an odd offset", [r(MIB - 10, 30)]),
    case("the whole file, precisely", [r(0, SIZE)]),
    case("past the end is clipped, at the end is empty, nothing asked", [r(SIZE - 100, 1000), r(SIZE, 10), r(5, 0), r(-5, 10)]),
    case("only the parts the cache lacks are asked", [r(0, 512 * KIB)], cached=[(4096, 100_000), (300_000, 50)]),
    case("the cache holds it all", [r(10, 1000)], cached=[(0, 2048)]),
    case("a governor is told of each success", [r(0, 600_000)], governor=True),
    case("a precise read: an error goes back at once", [r(0, 1000)], governor=True,
         faults=[get_file_fault(1, "channel_private")]),
    case("a precise read: two floodwaits waited", [r(0, 1000)],
         faults=[get_file_fault(1, "flood_wait", seconds=3), get_file_fault(2, "flood_wait", seconds=4)]),
    case("a precise read: the third floodwait goes back", [r(0, 1000)], governor=True,
         faults=[get_file_fault(n, "flood_wait", seconds=3) for n in (1, 2, 3)]),
    case("a precise read: an expired reference is renewed", [r(0, 3 * MIB)], governor=True, reference_lifetime=2),
    case("a precise read: an expired reference again goes back", [r(0, 1000)],
         faults=[get_file_fault(1, "file_reference_expired", document=DOC), get_file_fault(2, "file_reference_expired", document=DOC)]),
    case("a precise read of a message with no document", [r(0, 10)], document=False),
    case("chunks", [c(0), c(1), c(0), c(3), c(4)]),
    case("a chunk after a precise read of it", [r(100, 200), c(0)]),
    case("a precise read after a chunk", [c(1), r(MIB + 5, 100)]),
    case("a chunk already in the shared cache", [c(0)], cached=[(0, MIB)]),
    case("a chunk partly in the shared cache", [c(0)], cached=[(4096, 8192)]),
    case("a chunk: a connection error is tried again", [c(0)], governor=True, faults=[get_file_fault(1, "connection")]),
    case("a chunk: three errors, then it goes back", [c(0)], governor=True,
         faults=[get_file_fault(n, "connection") for n in (1, 2, 3)]),
    case("a chunk: another error is tried again too", [c(0)], faults=[get_file_fault(1, "channel_private")]),
    case("a chunk: a floodwait waited twice by the shared read", [c(0)], governor=True,
         faults=[get_file_fault(1, "flood_wait", seconds=3), get_file_fault(2, "flood_wait", seconds=4)]),
    case("a chunk: the third floodwait goes back at once", [c(0)], governor=True,
         faults=[get_file_fault(n, "flood_wait", seconds=3) for n in (1, 2, 3)]),
    case("a chunk: an expired reference is renewed", [c(0), c(1)], governor=True, reference_lifetime=1),
    case("a chunk of a message with no document", [c(0)], document=False),
    case("a file of unknown size", [r(0, 10), c(0)], size=0),
]


class Governor:
    """What the reader and the shared read tell the governor; its slots let everything through."""

    def __init__(self, events):
        self.events = events

    def note_range_success(self, size, elapsed):
        self.events.append(["range_success", int(size)])

    def note_range_failure(self):
        self.events.append(["range_failure"])

    def note_floodwait(self, seconds, *, kind, request):
        self.events.append(["governor_floodwait", int(seconds)])

    def note_download_floodwait(self, seconds, *, lane, request, channel_id, message_id):
        self.events.append(["note_floodwait", int(seconds), int(channel_id), int(message_id)])

    def note_file_reference_refresh(self, *, channel_id, message_id):
        self.events.append(["reference_refreshed", int(channel_id), int(message_id)])

    @contextlib.asynccontextmanager
    async def telegram_range_slot(self, **_slot):
        yield

    @contextlib.asynccontextmanager
    async def telegram_fingerprint_slot(self, **_slot):
        yield


def cache_state(mod) -> dict:
    return {"files": [[list(k), [[b, len(d)] for b, d in r["ranges"]]] for k, r in mod._FILES.items()],
            "inflight": sum(len(v) for v in mod._INFLIGHT.values())}


def answer_of(exc: Exception) -> dict:
    if isinstance(exc, TypeError) and "no document" in str(exc):
        return {"error": "no_document"}
    if isinstance(exc, (OSError, RuntimeError)) and "short" in str(exc).lower():
        return {"error": "short_read"}
    return plain_error(exc)


def run_case(spec: dict) -> dict:
    tg = fake.FakeTelegram(json.loads(json.dumps(spec["world"])))
    cache = importlib.reload(scan_range_cache)
    size = spec["world"]["channels"][0]["messages"][0].get("document", {}).get("size", 0)
    for begin, length in spec["cached"]:
        cache.store((CH, 10, size), begin, fake.document_bytes(DOC, begin, length))
    events: list = []
    if spec["governor"]:
        tg._telegram_archive_governor = Governor(events)

    async def recorded_sleep(seconds, *_a, **_k):
        # under a second: the pauses between a chunk's tries and the reader's own pacing without a governor; not kept
        if seconds >= 1:
            events.append(["sleep", int(seconds)])

    loop = asyncio.new_event_loop()
    thread = threading.Thread(target=loop.run_forever, daemon=True)
    thread.start()
    saved = atr.asyncio.sleep
    atr.asyncio.sleep = recorded_sleep
    answers = []
    source = None
    try:
        msg = asyncio.run_coroutine_threadsafe(tg.get_messages(CH, ids=10), loop).result(5)
        try:
            source = tmr.DirectTelegramRangeSource(tg, msg, loop)
        except Exception as exc:
            answers.append(answer_of(exc))
        if source is not None:
            source.on_bytes = lambda n: events.append(["bytes", int(n)])
            for read in spec["reads"]:
                try:
                    data = source.get_range_sync(read[1], read[2]) if read[0] == "range" else source._get_chunk_sync(read[1])
                    answers.append(fake.digest(data))
                except Exception as exc:  # what Telegram (the fake) raised, after the retries
                    answers.append(answer_of(exc))
            source.close()
    finally:
        atr.asyncio.sleep = saved
        loop.call_soon_threadsafe(loop.stop)
        thread.join(5)
        loop.close()
    return {**spec, "answers": answers, "requests": [list(q) for q in tg.reads], "calls": dict(sorted(tg.calls.items())),
            "events": events, "rpc_requests": source.rpc_requests if source else 0,
            "bytes_received": source.bytes_received if source else 0, "cache": cache_state(cache)}


def build() -> str:
    names = [c["name"] for c in CASES]
    assert len(names) == len(set(names)), "case names must be unique"
    try:
        return json.dumps({"cases": [run_case(c) for c in CASES]}, indent=1, sort_keys=True) + "\n"
    finally:
        importlib.reload(scan_range_cache)


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text() != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_media_range_vectors.py")
        print("up to date")
        return
    OUT.write_text(text)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
