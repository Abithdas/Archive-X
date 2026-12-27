"""Record the vertical mobile mover's entry (`media_manager/mm_vertical_mover.py`: `vertical_mobile_mover_main`) for
`ax_telegram::vertical_mover`.

The real entry runs against stand-ins for the terminal, Telegram, the state file, the scan and the move of one item; every call
they take is recorded.

`crates/ax-telegram/tests/vertical_mover.rs` replays them.

    python tools/parity/gen_vertical_mover_vectors.py            # rewrite the cases
    python tools/parity/gen_vertical_mover_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import copy
import json
import sys
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(Path(__file__).resolve().parent))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "vertical_mover_cases.json"

import gen_transfer_candidates_vectors as cand  # noqa: E402
import gen_transfer_setup_vectors as setup  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

APP = ("Archive X Media Mover", "1.0")
STATE_FILE = "vertical_mobile_state.json"
vid = cand.vid


def raise_(spec):
    raise (getattr(t, spec["class"], None) or getattr(builtins, spec["class"], None) or type(spec["class"], (Exception,), {}))(spec["text"])


def run(case):
    calls = []
    inputs = list(case.get("inputs", ["1", "1"]))
    answers = list(case.get("answers", [True, True]))
    choices = list(case.get("choices", [5001, 6001]))
    faults = case.get("faults", {})
    messages = case.get("messages", [vid(1), vid(2), vid(3)])

    def fault(name):
        if name in faults:
            raise_(faults[name])

    class Client:
        async def get_me(self):
            calls.append(["get_me"])
            me = case.get("me", {"first_name": "Ann", "username": "ann"})
            return SimpleNamespace(**me)

        async def disconnect(self):
            calls.append(["disconnect"])

    async def login(config):
        calls.append(["login"])
        fault("login")
        return Client()

    async def catalog(client):
        calls.append(["load_catalog"])
        return []

    async def choose(client, catalog, label, blocked_ids=None, show_catalog=True):
        calls.append(["choose", label, show_catalog])
        return setup.entity(choices.pop(0))

    def load_json(path, default):
        if str(path) == STATE_FILE:
            return copy.deepcopy(case.get("saved", {}))
        return {}

    async def scan(client, source, source_mode):
        calls.append(["scan", int(source.id), source_mode])
        fault("scan")
        return [cand.message(m) for m in messages]

    async def process_one(client, source, destination, message, state, sm, dm, db=None, **kw):
        mid = int(message.id)
        calls.append(["process_one", int(source.id), int(destination.id), mid])
        fault(f"process:{mid}")
        result = case.get("results", {}).get(str(mid), True)
        if result:
            state["items"][t.media_mode_key(source, destination, message.id, sm, dm)] = {"status": "COMPLETE", "source_deleted": True}
        return result

    def ask(prompt, default=False):
        calls.append(["ask_yes_no", prompt, default])
        fault(f"ask:{len([c for c in calls if c[0] == 'ask_yes_no'])}")
        return answers.pop(0) if answers else True

    def inp(prompt=""):
        calls.append(["input", prompt])
        return inputs.pop(0) if inputs else ""

    patches = {"STARTUP_IMPORT_ERRORS": case.get("startup_errors", []), "APP_NAME": APP[0], "APP_VERSION": APP[1], "VERTICAL_MOBILE_STATE_FILE": STATE_FILE,
               "load_json": load_json, "vertical_mobile_save_state": lambda s: calls.append(["save_state", copy.deepcopy(s)]),
               "login_and_get_client": login, "load_channel_catalog": catalog, "choose_channel_from_catalog": choose,
               "scan_source_mode": scan, "media_process_one": process_one, "ask_yes_no": ask}
    keep = {k: getattr(t, k) for k in patches}
    keep_print, keep_input = builtins.print, builtins.input
    for k, v in patches.items():
        setattr(t, k, v)
    builtins.print = lambda *a, end="\n", flush=False, **k: calls.append(["print", " ".join(str(x) for x in a)])
    builtins.input = inp
    try:
        asyncio.run(t.vertical_mobile_mover_main())
        result = {"ok": True}
    except BaseException as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": [type(exc).__name__, str(exc)]}
    finally:
        for k, v in keep.items():
            setattr(t, k, v)
        builtins.print, builtins.input = keep_print, keep_input
    return {**case, "messages": messages, "result": result, "calls": calls}


K = "-1005001:-1006001:{}:VIDEO:VIDEO"
CASES = [
    {"label": "prerequisites missing", "startup_errors": ["telethon is not installed", "ffmpeg missing"]},
    {"label": "an unknown source type", "inputs": ["3"]},
    {"label": "an unknown destination type", "inputs": ["1", " x "]},
    {"label": "moved, video to video"},
    {"label": "file to video", "inputs": [" 2 ", "1"]},
    {"label": "video to file", "inputs": ["1", "2"]},
    {"label": "file to file", "inputs": ["2", "2"]},
    {"label": "the same channel both ways", "choices": [5001, 5001]},
    {"label": "an account with only a username", "me": {"first_name": "", "username": "ann"}},
    {"label": "an account with no names", "me": {"first_name": None, "username": None}},
    {"label": "not confirmed", "answers": [False]},
    {"label": "nothing found", "messages": []},
    {"label": "plan refused", "answers": [True, False]},
    {"label": "saved statuses", "saved": {"items": {K.format(1): {"status": "COMPLETE", "source_deleted": True}, K.format(2): {"status": "ERROR"},
                                                    K.format(3): {"status": "COMPLETE"}}}},
    {"label": "deleted but not complete", "saved": {"items": {K.format(1): {"status": "ERROR", "source_deleted": True}}}},
    {"label": "a saved status that is not text", "saved": {"items": {K.format(2): {"status": 7}}}},
    {"label": "a saved entry that is not an object", "saved": {"items": {K.format(1): [1]}}},
    {"label": "a saved state that is not an object", "saved": [1]},
    {"label": "a move that reports nothing", "results": {"2": False}},
    {"label": "an item without saved snapshots", "faults": {"process:2": {"class": "ContactSheetUnavailable", "text": "no saved snapshots"}}},
    {"label": "an item that fails", "faults": {"process:2": {"class": "ConnectionError", "text": "dropped"}}},
    {"label": "stopped by the user mid-move", "faults": {"process:2": {"class": "KeyboardInterrupt", "text": ""}}},
    {"label": "stopped by the user at the question", "faults": {"ask:1": {"class": "KeyboardInterrupt", "text": ""}}},
    {"label": "login fails", "faults": {"login": {"class": "ConnectionError", "text": "no network"}}},
    {"label": "the scan fails", "faults": {"scan": {"class": "RuntimeError", "text": "history unavailable"}}},
    {"label": "many items", "messages": [vid(i) for i in range(1, 1003)], "answers": [True, False]},
]


def build() -> str:
    data = {"app": list(APP), "state_file": STATE_FILE, "entities": {str(k): setup.described(k) for k in setup.ENTITIES}, "cases": [run(c) for c in CASES]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_vertical_mover_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
