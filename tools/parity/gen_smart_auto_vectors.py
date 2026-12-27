"""Record Smart Auto and the workflow dispatch (`media_manager/telegram_media_manager.py`: `unified_smart_auto_main`,
`run_workflow`) for `ax_telegram::smart_auto`.

Smart Auto runs against stand-ins for the terminal, Telegram and its three phases; every call is recorded, with the channels each
phase is given. The dispatch runs each mode against stand-in entries and records which ran, with the orientation switch.

`crates/ax-telegram/tests/smart_auto.rs` replays them.

    python tools/parity/gen_smart_auto_vectors.py            # rewrite the cases
    python tools/parity/gen_smart_auto_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import json
import sys
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "smart_auto_cases.json"

from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

CHANS = {-100: ("Source", None), -201: ("Main", None), -202: ("", "missing_u"), -203: ("Vertical", None), -204: (None, None),
         -205: ("Repair", None), -300: ("Trash", None)}
CHOICES = [-100, -201, -202, -203, -204, -205, -300]


def chan(cid):
    title, username = CHANS[cid]
    return SimpleNamespace(id=cid, title=title, username=username)


def raise_(spec):
    raise (getattr(builtins, spec["class"], None) or type(spec["class"], (Exception,), {}))(spec["text"])


def run_auto(case):
    calls = []
    faults = case.get("faults", {})
    answers = list(case.get("answers", [True]))
    choices = list(case.get("choices", CHOICES))

    def fault(name):
        if name in faults:
            raise_(faults[name])

    class Client:
        async def get_me(self):
            calls.append(["get_me"])
            return SimpleNamespace(**case.get("me", {"first_name": "Ann", "username": "ann"}))

        async def disconnect(self):
            calls.append(["disconnect"])
            fault("disconnect")

    client = Client()

    async def login(config):
        calls.append(["login"])
        fault("login")
        return client

    async def catalog(c):
        calls.append(["load_catalog"])
        return []

    async def choose(c, catalog, label, blocked_ids=None, source_id=None, show_catalog=True):
        calls.append(["choose", label, sorted(blocked_ids or []), source_id, show_catalog])
        fault(f"choose:{label}")
        return chan(choices.pop(0))

    def ask(prompt, default=False):
        calls.append(["ask_yes_no", prompt, default])
        return answers.pop(0)

    def phase(name):
        async def entry(*, client_override=None, source_override=None, auto_confirm=False, disconnect_client=True, **kw):
            assert client_override is client and auto_confirm is True and disconnect_client is False
            rec = {"source": int(source_override.id)}
            for k, v in kw.items():
                rec[k] = {role: int(e.id) for role, e in v.items()} if isinstance(v, dict) else int(v.id)
            calls.append([name, rec])
            fault(name)
        return entry

    patches = {"load_json": lambda path, default: {}, "login_and_get_client": login, "load_channel_catalog": catalog,
               "choose_channel_from_catalog": choose, "ask_yes_no": ask, "smart_router_main": phase("smart_router"),
               "telegram_channel_organizer_main": phase("organizer"), "duplicate_finder_main": phase("duplicate_finder"),
               "print": lambda *a, **k: calls.append(["print", " ".join(str(x) for x in a)])}
    keep = {k: t.__dict__.get(k, missing) for k in patches}
    for k, v in patches.items():
        setattr(t, k, v)
    try:
        asyncio.run(t.unified_smart_auto_main())
        result = {"ok": True}
    except BaseException as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": [type(exc).__name__, str(exc)]}
    finally:
        for k, v in keep.items():
            if v is missing:
                delattr(t, k)
            else:
                setattr(t, k, v)
    return {**case, "result": result, "calls": calls}


missing = object()
ENTRIES = {"telegram_transfer_job_main": "TransferJob", "duplicate_finder_main": "DuplicateFinder", "channel_cleanup_job_main": "ChannelCleanup",
           "unified_smart_auto_main": "SmartAuto", "vertical_mobile_mover_main": "VerticalMover",
           "telegram_channel_organizer_main": "ChannelOrganizer", "smart_router_main": "SmartRouter"}


def run_mode(mode):
    ran = []
    printed = []

    def entry(name):
        async def go(**kw):
            ran.append([ENTRIES[name], t.MOVER_ANY_ORIENTATION])
        return go

    patches = {name: entry(name) for name in ENTRIES}
    patches["print"] = lambda *a, **k: printed.append(" ".join(str(x) for x in a))
    keep = {k: t.__dict__.get(k, missing) for k in patches}
    for k, v in patches.items():
        setattr(t, k, v)
    before = t.MOVER_ANY_ORIENTATION
    try:
        asyncio.run(t.run_workflow(mode))
        result = {"ok": ran[0][0], "any_orientation": ran[0][1], "printed": printed[0] if printed else None}
    except BaseException as exc:  # noqa: BLE001
        result = {"error": [type(exc).__name__, str(exc)]}
    finally:
        assert t.MOVER_ANY_ORIENTATION == before
        for k, v in keep.items():
            if v is missing:
                delattr(t, k)
            else:
                setattr(t, k, v)
    return {"mode": mode, "result": result, "ran": len(ran)}


AUTO = [
    {"label": "all three phases"},
    {"label": "an account with only a username", "me": {"first_name": None, "username": "ann"}},
    {"label": "an account with no names", "me": {"first_name": "", "username": ""}},
    {"label": "not confirmed", "answers": [False]},
    {"label": "login fails", "faults": {"login": {"class": "ConnectionError", "text": "no network"}}},
    {"label": "a destination cannot be chosen", "faults": {"choose:DESTINATION — VERTICAL": {"class": "RuntimeError", "text": "no channel"}}},
    {"label": "the router fails", "faults": {"smart_router": {"class": "RuntimeError", "text": "router broke"}}},
    {"label": "the organizer fails", "faults": {"organizer": {"class": "ValueError", "text": "bad state"}}},
    {"label": "stopped by the user in the duplicate finder", "faults": {"duplicate_finder": {"class": "KeyboardInterrupt", "text": ""}}},
    {"label": "disconnect fails", "faults": {"disconnect": {"class": "ConnectionError", "text": "gone"}}},
]
MODES = ["TRANSFER", "DUPLICATE", "CLEANUP", "AUTO", "1", "2", "3", "4", "5", "6", "", "auto"]


def build() -> str:
    data = {"chans": {str(k): list(v) for k, v in CHANS.items()}, "choices": CHOICES,
            "auto": [run_auto(c) for c in AUTO], "modes": [run_mode(m) for m in MODES]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_smart_auto_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
