"""Record the sender's parallel upload (`engines/telegram_sender.py`: `_archive_x_upload_file`, `_read_upload_part`, `_md5_file`) through the
fake Telegram, for `ax_telegram::part_upload`.

Each case writes its files, builds a fake Telegram (`tools/tests/fake_telegram.py`) with the case's faults, and uploads one file after another
through the same upload ledger. `asyncio.sleep` records the pause and returns at once, the ledger's clock is the step's `now`, and its random
bits come from a list. For each upload it keeps the answer (or the error), the parts Telegram holds under the file id, the calls of each part,
the status messages and the pauses (sorted: the parts travel side by side, so their order is not fixed), the number of progress reports and
the last, and the ledger's size.

`crates/ax-telegram/tests/part_upload.rs` replays them on the Rust fake.

    python tools/parity/gen_part_upload_vectors.py            # rewrite the cases
    python tools/parity/gen_part_upload_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import hashlib
import json
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools" / "tests"))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "part_upload_cases.json"

from fake_telegram import FakeTelegram  # noqa: E402

from telegram_archive.engines import telegram_sender as ts  # noqa: E402

KIB = 1024
PART = 512 * KIB
RANDOM_BITS = [11, 22, (1 << 63) + 5, 44, 55, 66, 77, 88, 99]


def content(name: str, size: int) -> bytes:
    """The bytes of a test file: the same on both sides."""
    seed = sum(name.encode())
    return bytes((seed + i * 31 + (i >> 9)) & 0xFF for i in range(size))


def faults(method: str, part: int, error: str, calls, **extra) -> list[dict]:
    return [{"method": method, "part": part, "call": c, "error": error, **extra} for c in calls]


CASES = [
    {"label": "three small parts", "files": {"a.mp4": PART * 2 + 300}, "faults": [],
     "uploads": [{"file": "a.mp4", "now": 10.0}]},
    {"label": "exactly one part", "files": {"one.jpg": PART}, "faults": [],
     "uploads": [{"file": "one.jpg", "now": 10.0, "name": "cover.jpg"}]},
    {"label": "one byte", "files": {"b.bin": 1}, "faults": [], "uploads": [{"file": "b.bin", "now": 10.0}]},
    {"label": "the largest small file", "files": {"s.mp4": 10 * 1024 * KIB}, "faults": [], "uploads": [{"file": "s.mp4", "now": 10.0}]},
    {"label": "a big file", "files": {"big.mkv": 10 * 1024 * KIB + 1}, "faults": [], "uploads": [{"file": "big.mkv", "now": 10.0}]},
    {"label": "a FloodWait on one part", "files": {"a.mp4": PART * 3},
     "faults": faults("save_file_part", 1, "flood_wait", [1], seconds=30), "uploads": [{"file": "a.mp4", "now": 10.0}]},
    {"label": "a big file's FloodWait", "files": {"big.mkv": 10 * 1024 * KIB + 5},
     "faults": faults("save_big_file_part", 20, "flood_wait", [1, 2], seconds=4), "uploads": [{"file": "big.mkv", "now": 10.0}]},
    {"label": "connection faults back off", "files": {"a.mp4": 1000},
     "faults": faults("save_file_part", 0, "connection", [1, 2, 3, 4, 5, 6, 7]), "uploads": [{"file": "a.mp4", "now": 10.0}]},
    {"label": "a stalled part", "files": {"a.mp4": PART + 1}, "faults": faults("save_file_part", 1, "timeout", [1]),
     "uploads": [{"file": "a.mp4", "now": 10.0}]},
    {"label": "a refused part", "files": {"a.mp4": PART + 1}, "faults": faults("save_file_part", 0, "refused", [1, 2]),
     "uploads": [{"file": "a.mp4", "now": 10.0}]},
    {"label": "ten failures end it, the retry keeps the file id", "files": {"a.mp4": 5000},
     "faults": faults("save_file_part", 0, "connection", range(1, 11)),
     "uploads": [{"file": "a.mp4", "now": 10.0}, {"file": "a.mp4", "now": 20.0}, {"file": "a.mp4", "now": 30.0}]},
    {"label": "ten FloodWaits end it", "files": {"a.mp4": 5000},
     "faults": faults("save_file_part", 0, "flood_wait", range(1, 11), seconds=2), "uploads": [{"file": "a.mp4", "now": 10.0}]},
    {"label": "a failed upload resumes from its last good part", "files": {"r.mp4": PART * 2 + 7},
     "faults": faults("save_file_part", 1, "timeout", range(1, 11)),
     "uploads": [{"file": "r.mp4", "now": 10.0}, {"file": "r.mp4", "now": 20.0}]},
    {"label": "a resume after one good part", "files": {"two.mp4": PART + 9},
     "faults": faults("save_file_part", 1, "connection", range(1, 11)),
     "uploads": [{"file": "two.mp4", "now": 10.0}, {"file": "two.mp4", "now": 20.0}]},
    {"label": "the ledger forgets after 15 minutes", "files": {"r.mp4": PART * 2 + 7},
     "faults": faults("save_file_part", 1, "connection", range(1, 11)),
     "uploads": [{"file": "r.mp4", "now": 10.0}, {"file": "r.mp4", "now": 950.0}]},
    {"label": "an empty file", "files": {"e.mp4": 0}, "faults": [], "uploads": [{"file": "e.mp4", "now": 10.0}]},
    {"label": "a missing file", "files": {}, "faults": [], "uploads": [{"file": "gone.mp4", "now": 10.0}]},
    {"label": "a folder", "files": {}, "faults": [], "uploads": [{"file": ".", "now": 10.0}]},
]


def calls_sent(calls: dict) -> list[int]:
    return [n for parts in calls.values() for n in parts.values()]


def answer(result) -> dict:
    out = {"id": int(result.id), "parts": int(result.parts), "name": result.name}
    out["md5"] = getattr(result, "md5_checksum", None)
    return out


async def run_case(case: dict, folder: Path) -> dict:
    for name, size in case["files"].items():
        (folder / name).write_bytes(content(name, size))
    fake = FakeTelegram({"channels": [], "faults": case["faults"]})
    bits = iter(RANDOM_BITS)
    clock = [0.0]
    sleeps: list[float] = []
    real_sleep = asyncio.sleep

    async def sleep(seconds, *args, **kwargs):
        sleeps.append(float(seconds))
        await real_sleep(0)

    saved = asyncio.sleep, time.monotonic, ts.secrets.randbits
    asyncio.sleep, time.monotonic, ts.secrets.randbits = sleep, (lambda: clock[0]), (lambda n: next(bits))
    ts._UPLOAD_LEDGER.clear()
    uploads = []
    try:
        for up in case["uploads"]:
            clock[0] = up["now"]
            sleeps.clear()
            statuses: list[list] = []
            progress: list[list[int]] = []
            before = dict(fake.part_calls)
            try:
                result = await ts._archive_x_upload_file(
                    fake, folder / up["file"], file_name=up.get("name"),
                    progress_callback=lambda done, total: progress.append([done, total]),
                    status_callback=lambda message, seconds: statuses.append([message, seconds]),
                )
                got = {"ok": answer(result)}
            except Exception as exc:  # noqa: BLE001 - the error is what is recorded
                got = {"error": type(exc).__name__, "text": str(exc).replace(str(folder), "<folder>")}
            calls: dict[str, dict[str, int]] = {}
            for (method, part), n in sorted(fake.part_calls.items()):
                d = n - before.get((method, part), 0)
                if d:
                    calls.setdefault(method, {})[str(part)] = d
            held = {}
            if "ok" in got:
                u = fake.uploads[got["ok"]["id"]]
                held = {"big": u["big"], "total_parts": u["total_parts"],
                        "parts": {str(i): hashlib.sha256(b).hexdigest() for i, b in sorted(u["parts"].items())}}
            uploads.append({**up, "result": got, "held": held, "calls": calls, "statuses": sorted(statuses), "sleeps": sorted(sleeps),
                            "progress": {"reports": len(progress), "last": progress[-1] if progress else None,
                                         # in the order they came when one part was sent: then the order is fixed
                                         "sequence": progress if sum(calls_sent(calls)) == 1 else None},
                            "kept": len(ts._UPLOAD_LEDGER)})
    finally:
        asyncio.sleep, time.monotonic, ts.secrets.randbits = saved
        ts._UPLOAD_LEDGER.clear()
    return {**case, "uploads": uploads}


async def record(folder: Path) -> list:
    out = []
    for i, case in enumerate(CASES):
        sub = folder / f"case{i}"
        sub.mkdir()
        out.append(await run_case(case, sub))
    return out


def main() -> int:
    with tempfile.TemporaryDirectory(prefix="ax-part-upload-") as tmp:
        cases = {"random_bits": [str(b) for b in RANDOM_BITS], "cases": asyncio.run(record(Path(tmp)))}
    text = json.dumps(cases, sort_keys=True, indent=1, ensure_ascii=False) + "\n"
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            print(f"{OUT.relative_to(ROOT)} is out of date: run python {Path(__file__).relative_to(ROOT)}")
            return 1
        print("up to date")
        return 0
    OUT.write_text(text, encoding="utf-8")
    print(f"wrote {OUT}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
