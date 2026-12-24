"""Record `fetch_aligned_range` (`core/aligned_telegram_range.py`) on the fake Telegram, for `ax_telegram::range`.

Each case reads a message from a world of the fake Telegram (`tools/tests/fake_telegram.py`), then runs the real function on it with
`cache_policy="none"`, with or without a governor, and with the FloodWait scoped to the message or not. What is kept:
- the answer, as its length and SHA-256, or the error;
- every `upload.getFile` the fake was asked for (document, offset, limit), and the count of each call;
- what the function did around them, in order: the status shown, each sleep, each FloodWait the governor was told of, each file
  reference refresh the governor was told of.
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

import fake_telegram as fake  # noqa: E402
from gen_fake_telegram_vectors import plain_error  # noqa: E402
from telegram_archive.core import aligned_telegram_range as atr  # noqa: E402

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


def case(name, offset, amount, *, governor=False, scoped=False, **w):
    return {"name": name, "world": world(**w), "offset": offset, "amount": amount, "governor": governor, "scoped": scoped}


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
]


class Governor:
    def __init__(self, events):
        self.events = events

    def note_download_floodwait(self, seconds, *, lane, request, channel_id, message_id):
        self.events.append(["note_floodwait", int(seconds), int(channel_id), int(message_id)])

    def note_file_reference_refresh(self, *, channel_id, message_id):
        self.events.append(["reference_refreshed", int(channel_id), int(message_id)])


def run_case(spec: dict) -> dict:
    tg = fake.FakeTelegram(json.loads(json.dumps(spec["world"])))
    events: list = []
    if spec["governor"]:
        tg._telegram_archive_governor = Governor(events)

    async def sleep(seconds, *_a, **_k):
        events.append(["sleep", int(seconds)])

    def status(text, seconds):
        events.append(["status", text, int(seconds)])

    async def go():
        msg = await tg.get_messages(CH, ids=10)
        return await atr.fetch_aligned_range(tg, msg, spec["offset"], spec["amount"], cache_policy="none",
                                             message_scoped_floodwait=spec["scoped"], status_callback=status)

    saved = atr.asyncio.sleep
    atr.asyncio.sleep = sleep
    try:
        answer = fake.digest(asyncio.run(go()))
    except TypeError:
        answer = {"error": "no_document"}
    except OSError:
        answer = {"error": "short_read"}
    except Exception as exc:  # what Telegram (the fake) raised, after the retries
        answer = plain_error(exc)
    finally:
        atr.asyncio.sleep = saved
    return {**spec, "answer": answer, "reads": [list(r) for r in tg.reads], "calls": dict(sorted(tg.calls.items())), "events": events}


def build() -> str:
    names = [c["name"] for c in CASES]
    assert len(names) == len(set(names)), "case names must be unique"
    return json.dumps({"cases": [run_case(c) for c in CASES]}, indent=1, sort_keys=True) + "\n"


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
