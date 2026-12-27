"""Record `core/scan_range_cache.py` for `ax_telegram::range_cache`.

Each case runs a list of operations on a fresh copy of the module, with small limits and a clock the case moves, and keeps what each
operation answered and the cache's state after it: the files in memory, least recently used first, with their ranges; the byte count;
the pins (as paths under the scan folder); whether a scan folder is open. The bytes stored are those of the fake Telegram's documents
(`fake_telegram.document_bytes`, by the key's message id), so overlapping copies agree as Telegram's do.
`crates/ax-telegram/tests/range_cache.rs` runs the same operations on the Rust cache and compares.

    python tools/parity/gen_range_cache_vectors.py            # rewrite the cases
    python tools/parity/gen_range_cache_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import importlib
import json
import os
import sys
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools" / "tests"))
OUT = ROOT / "crates" / "ax-telegram" / "tests" / "range_cache_cases.json"

import fake_telegram as fake  # noqa: E402
from telegram_archive.core import scan_range_cache  # noqa: E402

A, B, C, D = [-1001000000001, 11, 50_000], [-1001000000001, 12, 50_000], [-1001000000002, 13, 50_000], [-1001000000002, 14, 50_000]
SMALL = {"max_total": 10_000, "max_file": 6_000, "ttl": 100.0}


def store(key, offset, length):
    return {"op": "store", "key": key, "offset": offset, "len": length}


def op(name, key=None, offset=0, length=0, **extra):
    return {"op": name, "key": key, "offset": offset, "len": length, **extra}


CASES = [
    {"name": "merge and read", "limits": SMALL, "ops": [
        store(A, 0, 1000), store(A, 2000, 1000), op("read", A, 0, 1000), op("read", A, 500, 1000), op("gaps", A, 0, 4000),
        store(A, 900, 1200), op("read", A, 0, 3000), op("gaps", A, 0, 4000), store(A, 0, 3000), store(A, 3000, 10),
        op("read", A, 0, 3010), op("read", A, 5, 0), op("read", None, 0, 5), op("read", None, 0, 0), op("read", A, 0, -1),
        op("gaps", None, 0, 10), op("gaps", A, 0, 0), store(None, 0, 10), store(A, 4000, 0), op("stats")]},
    {"name": "least recently used files go first", "limits": SMALL, "ops": [
        store(A, 0, 3000), store(B, 0, 3000), store(C, 0, 3000), op("read", A, 0, 10), store(D, 0, 3000),
        op("read", B, 0, 10), op("stats"), store(B, 3000, 2500), op("stats")]},
    {"name": "one file over its own limit", "limits": SMALL, "ops": [
        store(A, 0, 2000), store(A, 5000, 2000), store(A, 10_000, 3000), op("gaps", A, 0, 15_000), op("read", A, 10_000, 3000),
        store(A, 20_000, 7000), op("stats")]},
    {"name": "the only file over the total keeps the new bytes", "limits": {"max_total": 5000, "max_file": 9000, "ttl": 100.0}, "ops": [
        store(A, 0, 2000), store(A, 3000, 2000), store(A, 6000, 2000), op("gaps", A, 0, 9000), store(A, 100, 4000), op("stats")]},
    {"name": "files expire", "limits": SMALL, "ops": [
        store(A, 0, 100), op("tick", seconds=60), store(B, 0, 100), op("tick", seconds=41), op("read", A, 0, 100), op("stats"),
        op("tick", seconds=99), op("gaps", B, 0, 100), op("tick", seconds=100), op("read", B, 0, 10), op("tick", seconds=0.5),
        op("read", B, 0, 10), op("stats")]},
    {"name": "claims", "limits": SMALL, "ops": [
        store(A, 1000, 1000), op("claim", A, 0, 3000), op("claim", A, 2500, 100), op("claim", A, 1000, 500), op("claim", B, 0, 100),
        op("claim", A, 4000, 100), op("stats"), op("is_set", claim=2), op("release", A, claim=1), op("is_set", claim=2),
        op("claim", A, 2500, 100), op("release", A, claim=10), op("claim", A, 0, 0), op("claim", None, 0, 10), op("stats"),
        op("release", B, claim=4), op("release", A, claim=5), op("stats")]},
    {"name": "pins outlive memory for a scan", "limits": SMALL, "ops": [
        op("pin", A, ranges=[[0, 100]]), store(A, 0, 4000), op("pin", A, ranges=[[0, 100]]), op("begin_scan"),
        op("pin", A, ranges=[[0, 100], [3900, 100], [3950, 100], [-5, 10], [10, 0]]), op("pin", A, ranges=[[0, 100]]),
        store(B, 0, 4000), store(C, 0, 4000), op("gaps", A, 0, 4000), op("read", A, 0, 100), op("read", A, 0, 101),
        op("read", A, 3900, 100), op("begin_scan"), op("end_scan", scan=3), op("read", A, 0, 50), op("end_scan", scan=12),
        op("read", A, 0, 50), op("pin", A, ranges=[[0, 10]]), op("stats")]},
    {"name": "boundaries", "limits": SMALL, "ops": [
        store(A, 0, 100), op("tick", seconds=100), op("read", A, 0, 10), op("tick", seconds=100.5), op("read", A, 0, 10),
        store(B, 0, 100), op("tick", seconds=60), op("gaps", B, 0, 100), op("tick", seconds=60), op("claim", B, 0, 100),
        op("tick", seconds=60), op("read", B, 0, 10),
        op("claim", C, 3000, 100), op("claim", C, 2000, 1000), op("claim", C, 3100, 50), op("claim", C, 2999, 2),
        op("begin_scan"), store(D, 0, 100), op("pin", D, ranges=[[0, 100]]), op("break_pin", D, index=0), op("read", D, 0, 50),
        op("gaps", D, 0, 100), op("end_scan", scan=None)]},
    {"name": "a pin that cannot be read is forgotten", "limits": SMALL, "ops": [
        op("begin_scan"), store(A, 0, 1000), op("pin", A, ranges=[[0, 100], [200, 100]]), store(B, 0, 6000), store(C, 0, 6000),
        op("break_pin", A, index=0), op("read", A, 0, 50), op("read", A, 200, 50), op("gaps", A, 0, 300), op("end_scan", scan=None)]},
]


def fresh(limits, clock):
    mod = importlib.reload(scan_range_cache)
    mod._MAX_TOTAL_BYTES, mod._MAX_FILE_BYTES, mod._TTL_SECONDS = limits["max_total"], limits["max_file"], limits["ttl"]
    mod.time = SimpleNamespace(monotonic=lambda: clock[0])
    return mod


def state(mod) -> dict:
    root = mod._SCAN_ROOT
    return {
        "files": [[list(k), [[b, len(d)] for b, d in r["ranges"]]] for k, r in mod._FILES.items()],
        "total": mod._TOTAL_BYTES,
        "pins": [[list(k), [[b, e, Path(p).relative_to(root).as_posix() if root else p] for b, e, p in rows]]
                 for k, rows in mod._PINNED_RANGES.items() if rows],
        "scan_open": root is not None,
    }


def run_case(case: dict) -> dict:
    clock = [1000.0]
    mod = fresh(case["limits"], clock)
    claims: dict[int, tuple] = {}
    scans: dict[int, str] = {}
    results = []
    for i, o in enumerate(case["ops"]):
        key = tuple(o["key"]) if o.get("key") else None
        name = o["op"]
        if name == "store":
            data = fake.document_bytes(key[1], o["offset"], o["len"]) if key else b"x" * max(0, o["len"])
            answer = mod.store(key, o["offset"], data)
        elif name == "read":
            found = mod.read(key, o["offset"], o["len"])
            answer = None if found is None else fake.digest(found)
            if found:
                assert found == fake.document_bytes(key[1], o["offset"], o["len"])
        elif name == "gaps":
            answer = [list(g) for g in mod.gaps(key, o["offset"], o["len"])]
        elif name == "claim":
            reservations, event = mod.claim_missing(key, o["offset"], o["len"])
            claims[i] = (reservations, event)
            answer = {"wait": True} if reservations is None else {"reserved": [[a, b] for a, b, _e in reservations]}
        elif name == "release":
            mod.release_reservations(key, claims[o["claim"]][0])
            answer = None
        elif name == "is_set":
            answer = claims[o["claim"]][1].is_set()
        elif name == "tick":
            clock[0] += o["seconds"]
            answer = None
        elif name == "begin_scan":
            scans[i] = mod.begin_scan()
            answer = None
        elif name == "end_scan":
            mod.end_scan(scans.get(o["scan"]) if o["scan"] is not None else None)
            answer = None
        elif name == "pin":
            answer = mod.pin_ranges(key, [tuple(r) for r in o["ranges"]])
        elif name == "break_pin":
            os.remove(mod._PINNED_RANGES[key][o["index"]][2])
            answer = None
        elif name == "stats":
            answer = mod.stats()
        else:
            raise ValueError(name)
        results.append({"answer": answer, "state": state(mod)})
    mod.end_scan(None)
    return {**case, "results": results}


def build() -> str:
    names = [c["name"] for c in CASES]
    assert len(names) == len(set(names)), "case names must be unique"
    try:
        text = json.dumps({"defaults": {"max_total": scan_range_cache._MAX_TOTAL_BYTES, "max_file": scan_range_cache._MAX_FILE_BYTES,
                                        "ttl": scan_range_cache._TTL_SECONDS},
                           "cases": [run_case(c) for c in CASES]}, indent=1, sort_keys=True) + "\n"
    finally:
        importlib.reload(scan_range_cache)
    return text


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text() != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_range_cache_vectors.py")
        print("up to date")
        return
    OUT.write_text(text)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
