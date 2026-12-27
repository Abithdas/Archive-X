"""Record `DirectTelegramRangeSource` (`core/telegram_range_transport.py`) on the fake Telegram, for `ax_telegram::transport`.

It is the blocking reader of metadata matching, page enrichment and the entity and settings probes. Each case builds one world of the
fake Telegram (`tools/tests/fake_telegram.py`), a fresh shared cache (`scan_range_cache`) that may already hold some ranges, and one
reader of message 10, ordinary or the fingerprint lane, with or without a governor. It then makes the reads of the case on that one
reader, in order. What is kept:
- each read's answer, as its length and SHA-256, or the error;
- every `upload.getFile` the fake was asked for (document, offset, limit), and the count of each call;
- what happened around them, in order: each sleep of a second or more (the reader's and the shared read's), each success and failure
  the governor was told of, each FloodWait and file-reference refresh the governor was told of;
- the reader's own counts (requests, bytes received) and the shared cache afterwards (its files with their ranges, the parts claimed).

Not recorded: the waits that only time shows (another reader's claim held past 90 s, the fingerprint's 30 s budget), and the
governor's slots. `crates/ax-telegram/tests/transport.rs` replays the cases on the Rust fake and checks the rest itself.

    python tools/parity/gen_range_transport_vectors.py            # rewrite the cases
    python tools/parity/gen_range_transport_vectors.py --check    # fail when they are out of date (CI)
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

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "transport_cases.json"

import fake_telegram as fake  # noqa: E402
from gen_fake_telegram_vectors import plain_error  # noqa: E402
from telegram_archive.core import aligned_telegram_range as atr  # noqa: E402
from telegram_archive.core import scan_range_cache  # noqa: E402
from telegram_archive.core import telegram_range_transport as trt  # noqa: E402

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


def case(name, reads, *, governor=False, fingerprint=False, cached=(), block=None, **w):
    return {"name": name, "world": world(**w), "reads": [list(r) for r in reads], "governor": governor, "fingerprint": fingerprint,
            "cached": [list(c) for c in cached], "block": block}


CASES = [
    case("one block, then the same block from the reader", [(1000, 5000), (7000, 100)]),
    case("across a block boundary at an odd offset", [(500_000, 100_000)]),
    case("across a mebibyte", [(MIB - 10, 30)]),
    case("the whole file", [(0, SIZE)]),
    case("past the end is clipped, at the end is empty", [(SIZE - 100, 1000), (SIZE, 10), (5, 0)]),
    case("the shared cache answers", [(1000, 5000)], cached=[(0, 512 * KIB)]),
    case("only the parts the cache lacks are asked", [(0, 512 * KIB)], cached=[(4096, 100_000), (300_000, 50)]),
    case("the last block, partly cached", [(SIZE - 1000, 1000)], cached=[(3 * MIB, 200)]),
    case("a governor is told of each success", [(0, 600_000)], governor=True),
    case("a smaller block", [(1000, 100_000)], block=64 * KIB),
    case("a block that is not whole kibibytes", [(0, 10)], block=1000),
    case("a block over a mebibyte", [(0, 10)], block=2 * MIB),
    case("a connection error is tried again after 10 s", [(0, 1000)], governor=True,
         faults=[get_file_fault(1, "connection")]),
    case("connection errors: 8 tries again, then the error",
         [(0, 1000)], faults=[get_file_fault(n, "connection") for n in range(1, 10)]),
    case("connection errors: the 9th try reads", [(0, 1000)],
         faults=[get_file_fault(n, "connection") for n in range(1, 9)]),
    case("another error goes back at once, the governor told", [(0, 1000)], governor=True,
         faults=[get_file_fault(1, "channel_private")]),
    case("a floodwait is waited by the shared read, the second goes back", [(0, 1000)],
         faults=[get_file_fault(1, "flood_wait", seconds=7), get_file_fault(2, "flood_wait", seconds=9)]),
    case("a floodwait with a governor", [(0, 1000)], governor=True, faults=[get_file_fault(1, "flood_wait", seconds=7)]),
    case("an expired reference is renewed", [(0, 2 * MIB)], governor=True, reference_lifetime=2),
    case("a reference that expires after every request is renewed for each block", [(0, 2 * MIB)], governor=True,
         reference_lifetime=1),
    case("an expired reference again goes back, the governor not told of a failure", [(0, 1000)], governor=True,
         faults=[get_file_fault(1, "file_reference_expired", document=DOC), get_file_fault(2, "file_reference_expired", document=DOC)]),
    case("a second floodwait goes back, the governor not told of a failure", [(0, 1000)], governor=True,
         faults=[get_file_fault(1, "flood_wait", seconds=7), get_file_fault(2, "flood_wait", seconds=9)]),
    case("a message with no document", [(0, 10)], document=False),
    case("a file of unknown size", [(0, 2000), (MIB - 5, 10)], size=0),
    case("fingerprint: head and tail, published to the cache", [(0, 64 * KIB), (SIZE - 64 * KIB, 64 * KIB)], fingerprint=True),
    case("fingerprint: the cache is not read", [(0, 64 * KIB)], fingerprint=True, cached=[(0, 512 * KIB)]),
    case("fingerprint: at an odd offset across a mebibyte", [(MIB - 100, 200)], fingerprint=True),
    case("fingerprint: a floodwait is waited twice", [(0, 1000)], fingerprint=True, governor=True,
         faults=[get_file_fault(1, "flood_wait", seconds=3), get_file_fault(2, "flood_wait", seconds=4)]),
    case("fingerprint: an error goes back at once", [(0, 1000)], fingerprint=True,
         faults=[get_file_fault(1, "connection")]),
    case("fingerprint: nothing asked", [(0, 0)], fingerprint=True),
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
    async def telegram_range_slot(self, file_size=None, request_bytes=None):
        yield

    @contextlib.asynccontextmanager
    async def telegram_fingerprint_slot(self):
        yield


def cache_state(mod) -> dict:
    return {"files": [[list(k), [[b, len(d)] for b, d in r["ranges"]]] for k, r in mod._FILES.items()],
            "inflight": sum(len(v) for v in mod._INFLIGHT.values())}


def answer_of(exc: Exception) -> dict:
    if isinstance(exc, ValueError):
        return {"error": "bad_block_size"}
    if isinstance(exc, TypeError):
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

    async def shared_sleep(seconds, *_a, **_k):
        # under a second: the reader's own pacing without a governor (80 ms between requests, so only when they come faster),
        # which is not ported and depends on time; not kept
        if seconds >= 1:
            events.append(["sleep", int(seconds)])

    clock = types.SimpleNamespace(monotonic=time.monotonic, sleep=lambda s: events.append(["sleep", int(s)]))
    loop = asyncio.new_event_loop()
    thread = threading.Thread(target=loop.run_forever, daemon=True)
    thread.start()
    saved = atr.asyncio.sleep, trt.time
    atr.asyncio.sleep, trt.time = shared_sleep, clock
    answers = []
    try:
        msg = asyncio.run_coroutine_threadsafe(tg.get_messages(CH, ids=10), loop).result(5)
        source = trt.DirectTelegramRangeSource(tg, msg, loop, fingerprint_lane=spec["fingerprint"])
        if spec["block"]:
            try:
                source.use_block_size(spec["block"])
            except ValueError as exc:
                answers.append(answer_of(exc))
        for offset, length in spec["reads"]:
            try:
                answers.append(fake.digest(source.get_range_sync(offset, length)))
            except Exception as exc:  # what Telegram (the fake) raised, after the retries
                answers.append(answer_of(exc))
    finally:
        atr.asyncio.sleep, trt.time = saved
        loop.call_soon_threadsafe(loop.stop)
        thread.join(5)
        loop.close()
    return {**spec, "answers": answers, "requests": [list(r) for r in tg.reads], "calls": dict(sorted(tg.calls.items())),
            "events": events, "rpc_requests": source.rpc_requests, "bytes_received": source.bytes_received,
            "cache": cache_state(cache)}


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
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_range_transport_vectors.py")
        print("up to date")
        return
    OUT.write_text(text)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
