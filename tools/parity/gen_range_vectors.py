"""Record `fetch_aligned_range` (`core/aligned_telegram_range.py`) on the fake Telegram, for `ax_telegram::range`.

Each case reads a message from a world of the fake Telegram (`tools/tests/fake_telegram.py`), then runs the real function on it with
a cache policy (`none`, `caller` or `coalesce`, over a fresh shared cache that may already hold some ranges), with or without a
governor, and with the FloodWait scoped to the message or not. What is kept:
- the answer, as its length and SHA-256, or the error;
- every `upload.getFile` the fake was asked for (document, offset, limit), and the count of each call;
- what the function did around them, in order: the status shown, each sleep, each FloodWait the governor was told of, each file
  reference refresh the governor was told of;
- the shared cache afterwards: its files with their ranges, and the parts still claimed.
`crates/ax-telegram/tests/range.rs` runs `ax_telegram::range::fetch_aligned_range` on the Rust fake over the same world and compares.

    python tools/parity/gen_range_vectors.py            # rewrite the cases
    python tools/parity/gen_range_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools" / "tests"))
sys.path.insert(0, str(ROOT / "tools" / "parity"))
OUT = ROOT / "crates" / "ax-telegram" / "tests" / "range_cases.json"

import importlib  # noqa: E402

import fake_telegram as fake  # noqa: E402
from gen_fake_telegram_vectors import plain_error  # noqa: E402
from telegram_archive.core import aligned_telegram_range as atr  # noqa: E402
from telegram_archive.core import scan_range_cache  # noqa: E402

KIB, MIB = fake.ONE_KIB, fake.ONE_MIB
CH = -1001000000001
SIZE = 3 * MIB + 500


def world(size=SIZE, document=True, **extra):
    msg = {"id": 10, "text": "clip"}
    if document:
        msg["document"] = {"id": 7001, "name": "clip.mp4", "mime": "video/mp4", "size": size}
    return {"channels": [{"id": CH, "title": "Source", "messages": [msg]}], **extra}


def flood(call, seconds):
    return {"method": "get_file", "call": call, "error": "flood_wait", "seconds": seconds}


def case(name, offset, amount, *, governor=False, scoped=False, policy="none", cached=(), **w):
    return {"name": name, "world": world(**w), "offset": offset, "amount": amount, "governor": governor, "scoped": scoped,
            "policy": policy, "cached": [list(c) for c in cached]}


CASES = [
    case("across mebibytes at an odd offset", 1_000_001, 2_100_000),
    case("whole file", 0, SIZE),
    case("past the end is clipped", SIZE - 100, 1000),
    case("at the end is empty", SIZE, 10),
    case("nothing asked", 5, 0),
    case("one byte inside a kibibyte", 1500, 1),
    case("a message with no document", 0, 10, document=False),
    case("reference expires, governor told", 0, 3 * MIB, governor=True, reference_lifetime=2),
    case("reference expires, no governor", 0, 3 * MIB, reference_lifetime=2),
    case("reference expires twice", 0, 3 * MIB, reference_lifetime=1),
    case("refresh fails", 0, 2 * MIB, faults=[{"method": "get_file", "call": 1, "error": "file_reference_expired", "document": 7001},
                                              {"method": "get_messages", "call": 2, "error": "connection"}]),
    case("floodwait slept once", 0, 2 * MIB, faults=[flood(2, 7)]),
    case("floodwait noted by the governor", 0, 2 * MIB, governor=True, faults=[flood(1, 7)]),
    case("two floodwaits: the second is raised", 0, 2 * MIB, faults=[flood(1, 7), flood(2, 9)]),
    case("scoped: two waited, the third raised", 0, 2 * MIB, governor=True, scoped=True, faults=[flood(1, 3), flood(2, 4), flood(3, 5)]),
    case("scoped: two waited, then read", 0, MIB, scoped=True, faults=[flood(1, 3), flood(2, 4)]),
    case("a floodwait of 0 s is not waited", 0, MIB, faults=[flood(1, 0)]),
    case("another error goes back", 0, 2 * MIB, faults=[{"method": "get_file", "call": 2, "error": "channel_private"}]),
    case("caller: a whole hit makes no request", 1000, 5000, policy="caller", cached=[(0, 8192)]),
    case("caller: a partial hit reads all and stores nothing", 1000, 5000, policy="caller", cached=[(0, 2048)]),
    case("none: the cache is not looked at", 1000, 5000, cached=[(0, 8192)]),
    case("coalesce: a whole hit makes no request", 1000, 5000, policy="coalesce", cached=[(512, 6000)]),
    case("coalesce: only the missing parts are fetched and stored", 0, 3 * MIB, policy="coalesce",
         cached=[(4096, 1_000_000), (2 * MIB + 10, 300)]),
    case("coalesce: nothing cached", 1_000_001, 2_100_000, policy="coalesce"),
    case("coalesce: a gap past the cached end of the file", SIZE - 3000, 3000, policy="coalesce", cached=[(SIZE - 3000, 1000)]),
    case("coalesce: an error releases the claim", 0, 2 * MIB, policy="coalesce", cached=[(MIB, 4096)],
         faults=[{"method": "get_file", "call": 2, "error": "channel_private"}]),
    case("coalesce: an expired reference inside a gap", 0, 3 * MIB, policy="coalesce", governor=True, reference_lifetime=2,
         cached=[(MIB, 4096)]),
    case("coalesce: no key without a size", 0, 100, policy="coalesce", size=0, cached=[]),
]


class Governor:
    def __init__(self, events):
        self.events = events

    def note_download_floodwait(self, seconds, *, lane, request, channel_id, message_id):
        self.events.append(["note_floodwait", int(seconds), int(channel_id), int(message_id)])

    def note_file_reference_refresh(self, *, channel_id, message_id):
        self.events.append(["reference_refreshed", int(channel_id), int(message_id)])


def cache_state(mod) -> dict:
    return {"files": [[list(k), [[b, len(d)] for b, d in r["ranges"]]] for k, r in mod._FILES.items()],
            "inflight": sum(len(v) for v in mod._INFLIGHT.values())}


def run_case(spec: dict) -> dict:
    tg = fake.FakeTelegram(json.loads(json.dumps(spec["world"])))
    cache = importlib.reload(scan_range_cache)
    size = spec["world"]["channels"][0]["messages"][0].get("document", {}).get("size", 0)
    for begin, length in spec["cached"]:
        cache.store((CH, 10, size), begin, fake.document_bytes(7001, begin, length))
    events: list = []
    if spec["governor"]:
        tg._telegram_archive_governor = Governor(events)

    async def sleep(seconds, *_a, **_k):
        events.append(["sleep", int(seconds)])

    def status(text, seconds):
        events.append(["status", text, int(seconds)])

    async def go():
        msg = await tg.get_messages(CH, ids=10)
        return await atr.fetch_aligned_range(tg, msg, spec["offset"], spec["amount"], cache_policy=spec["policy"],
                                             message_scoped_floodwait=spec["scoped"], status_callback=status)

    saved = atr.asyncio.sleep
    atr.asyncio.sleep = sleep
    try:
        answer = fake.digest(asyncio.run(go()))
    except TypeError:
        answer = {"error": "no_document"}
    except TimeoutError:
        answer = {"error": "cache_wait_timeout"}
    except OSError:
        answer = {"error": "short_read"}
    except Exception as exc:  # what Telegram (the fake) raised, after the retries
        answer = plain_error(exc)
    finally:
        atr.asyncio.sleep = saved
    return {**spec, "answer": answer, "reads": [list(r) for r in tg.reads], "calls": dict(sorted(tg.calls.items())), "events": events,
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
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_range_vectors.py")
        print("up to date")
        return
    OUT.write_text(text)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
