"""Record the smart router's run (`media_manager/mm_smart_router.py`: `choose_router_destinations`, `smart_router_main`) for
`ax_telegram::router_main`.

The login, the channel picker, the scan, the two moves, the prompt and the state file are stand-ins that answer or fail as each case
says; the dry run is Python's own.

`crates/ax-telegram/tests/router_main.rs` replays them.

    python tools/parity/gen_router_main_vectors.py            # rewrite the cases
    python tools/parity/gen_router_main_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import copy
import json
import sys
import time
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "router_main_cases.json"

from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402


def raise_if(a):
    if a == "interrupt":
        raise KeyboardInterrupt()
    if isinstance(a, str) and a.startswith("error:"):
        _, cls, text = a.split(":", 2)
        raise (getattr(builtins, cls, None) or getattr(t, cls, None) or type(cls, (Exception,), {}))(text)
    return a


def rec(mid, streamable=True, orientation="HORIZONTAL", thumb=None, width=1920, height=1080, name=None):
    return {"message_id": mid, "filename": name or f"v{mid}.mp4", "size": 1000, "width": width, "height": height, "rotation": 0,
            "orientation": orientation, "streamable": streamable, "is_native_video": True, "is_document": False, "thumbnail_id": thumb,
            "thumbnail_filename": "", "date": None}


RECORDS = [rec(5, thumb=6), rec(7, orientation="VERTICAL", width=1080, height=1920), rec(9), rec(11, streamable=None, width=0, height=None)]
STATS = {"messages_scanned": 1234567, "videos_found": 4, "orphan_images": 2, "elapsed_seconds": 1.5}
SRC = {"id": -100, "title": "Source", "username": None}
D = {"MAIN_STREAMABLE": {"id": -200, "title": "Main", "username": None},
     "MISSING_THUMBNAIL": {"id": -201, "title": None, "username": "missing"},
     "VERTICAL": {"id": -202, "title": "Vertical", "username": None},
     "NON_STREAMABLE_FILE": {"id": -203, "title": None, "username": None}}
PICKS = [SRC, D["MAIN_STREAMABLE"], D["MISSING_THUMBNAIL"], D["VERTICAL"], D["NON_STREAMABLE_FILE"]]


def run(case):
    calls = []
    picks = list(case.get("picks", PICKS))
    inputs = list(case.get("inputs", ["y"]))
    state_holder = {}

    def ns(spec):
        return SimpleNamespace(**spec)

    def load_json(path, default):
        if path == t.ROUTER_STATE_FILE:
            saved = case.get("saved")
            return copy.deepcopy(saved) if saved is not None else default
        return {}

    def save(state):
        state_holder["s"] = state
        calls.append(["save", copy.deepcopy(state)])

    async def get_me():
        calls.append(["get_me"])
        return ns(raise_if(case.get("me", {"first_name": "Ann", "username": "ann"})))

    async def disconnect():
        calls.append(["disconnect"])
        raise_if(case.get("disconnect"))

    client = SimpleNamespace(get_me=get_me, disconnect=disconnect)

    async def login(config):
        calls.append(["login"])
        raise_if(case.get("login"))
        return client

    async def choose(client_, label, exclude_ids=None):
        calls.append(["choose", label, None if exclude_ids is None else sorted(exclude_ids)])
        return ns(raise_if(picks.pop(0)))

    async def scan(client_, source):
        calls.append(["scan", source.id])
        a = raise_if(case.get("scan", [RECORDS, STATS]))
        return copy.deepcopy(a[0]), dict(a[1])

    def outcome(mid, entry):
        a = case.get("outcomes", {}).get(str(mid), "ok")
        if a == "ok":
            entry["status"] = "COMPLETE"
            entry["source_deleted"] = True
            return
        entry["status"] = "PAIR_COPIED"
        raise_if(a)

    async def native(client_, source, destination, record, entry, role, db=None):
        calls.append(["native", source.id, destination.id, record["message_id"], role])
        outcome(record["message_id"], entry)

    async def converted(client_, source, destinations, record, entry, db=None):
        calls.append(["converted", source.id, [[k, v.id] for k, v in destinations.items()], record["message_id"]])
        outcome(record["message_id"], entry)

    def ask(prompt=""):
        calls.append(["input", prompt])
        return raise_if(inputs.pop(0))

    patches = {
        "load_json": load_json, "save_router_state": save, "login_and_get_client": login, "choose_channel": choose,
        "scan_source_router": scan, "process_native_pair": native, "process_converted_or_fallback": converted,
        "ROUTER_STATE_FILE": "STATE.json",
    }
    keep = {k: getattr(t, k) for k in patches}
    keep_print, keep_input, keep_time = builtins.print, builtins.input, time.strftime
    for k, v in patches.items():
        setattr(t, k, v)
    builtins.print = lambda *a, **k: calls.append(["print", " ".join(str(x) for x in a)])
    builtins.input = ask
    time.strftime = lambda fmt, *a: "2026-12-27T10:00:00"
    kwargs = {"auto_confirm": case.get("auto_confirm", False), "disconnect_client": case.get("disconnect_client", True)}
    if case.get("has_client"):
        kwargs["client_override"] = client
    if case.get("source"):
        kwargs["source_override"] = ns(case["source"])
    if case.get("dests") is not None:
        kwargs["destinations_override"] = {k: ns(v) for k, v in case["dests"]}
    try:
        asyncio.run(t.smart_router_main(**kwargs))
        error = None
    except BaseException as exc:  # noqa: BLE001 - every failure is recorded
        error = [type(exc).__name__, str(exc)]
    finally:
        for k, v in keep.items():
            setattr(t, k, v)
        builtins.print, builtins.input, time.strftime = keep_print, keep_input, keep_time
    return {**case, "error": error, "calls": calls}


DEST_LIST = [[k, v] for k, v in D.items()]
CASES = [
    {"label": "chosen interactively"},
    {"label": "overrides, auto", "source": SRC, "dests": DEST_LIST, "auto_confirm": True},
    {"label": "reordered overrides", "source": SRC, "dests": DEST_LIST[::-1], "auto_confirm": True},
    {"label": "cancelled", "inputs": ["no"]},
    {"label": "yes, spaced", "inputs": ["  YES  "]},
    {"label": "empty answer", "inputs": [""]},
    {"label": "prompt fails", "inputs": ["error:EOFError:"]},
    {"label": "prompt interrupted", "inputs": ["interrupt"]},
    {"label": "no records", "scan": [[], STATS]},
    {"label": "scan fails", "scan": "error:ConnectionError:reset"},
    {"label": "all complete", "saved": {"items": {str(r["message_id"]): {"status": "COMPLETE", "source_deleted": True} for r in RECORDS}}},
    {"label": "some complete", "saved": {"items": {"5": {"status": "COMPLETE", "source_deleted": True}, "7": {"status": "COMPLETE"},
                                                   "9": {"status": "ERROR", "error": "old"}, "99": {"status": "ERROR_TIMEOUT"},
                                                   "98": {"status": 3}}}},
    {"label": "same destination twice", "source": SRC, "dests": [["MAIN_STREAMABLE", D["MAIN_STREAMABLE"]], ["VERTICAL", D["MAIN_STREAMABLE"]]]},
    {"label": "source is a destination", "source": SRC, "dests": [["MAIN_STREAMABLE", SRC]]},
    {"label": "unknown role", "source": SRC, "dests": [["ELSEWHERE", D["MAIN_STREAMABLE"]]], "auto_confirm": True},
    {"label": "missing role", "source": SRC, "dests": [["MAIN_STREAMABLE", D["MAIN_STREAMABLE"]]], "auto_confirm": True},
    {"label": "outcomes", "auto_confirm": True, "outcomes": {"5": "error:ContactSheetUnavailable:Needs snapshots: none saved",
                                                            "7": "error:TimeoutError:watchdog", "9": "error:ValueError:bad"}},
    {"label": "interrupted mid-run", "auto_confirm": True, "outcomes": {"7": "interrupt"}},
    {"label": "login fails", "login": "error:ConnectionError:no network"},
    {"label": "caller's client", "has_client": True, "auto_confirm": True},
    {"label": "kept connected", "disconnect_client": False, "auto_confirm": True},
    {"label": "disconnect fails", "disconnect": "error:OSError:gone", "auto_confirm": True},
    {"label": "nameless account", "me": {"first_name": "", "username": None}, "auto_confirm": True},
    {"label": "username only", "me": {"first_name": None, "username": "bob"}, "auto_confirm": True},
    {"label": "picker fails", "picks": [SRC, "error:RuntimeError:no channels"]},
    {"label": "broken state", "saved": ["not", "a", "dict"]},
    {"label": "broken entry", "saved": {"items": {"5": ["x"]}}, "auto_confirm": True},
    {"label": "a thousand pending, cancelled", "inputs": ["n"], "scan": [[rec(i) for i in range(1, 1001)], {**STATS, "videos_found": 1000}]},
    {"label": "one pending of many", "auto_confirm": True, "scan": [[rec(i) for i in range(1, 6)], {**STATS, "videos_found": 5}],
     "saved": {"items": {str(i): {"status": "COMPLETE", "source_deleted": True} for i in range(1, 5)}}},
]


def build() -> str:
    data = {"cases": [run(c) for c in CASES]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_router_main_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
