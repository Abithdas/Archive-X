"""Record a transfer job's setup (`media_manager/mm_vertical_mover.py`: `telegram_transfer_job_main`, up to its first preparation
child) for `ax_telegram::transfer_setup`.

The real job runs with every collaborator a stand-in: the job state, the Telegram login, the channel look-ups and the catalogue
chooser, the terminal's prompts, the database's log, job rows and identity repair. It is stopped when it asks for its first
preparation child, and the setup it reached is read from its frame.

`crates/ax-telegram/tests/transfer_setup.rs` replays them.

    python tools/parity/gen_transfer_setup_vectors.py            # rewrite the cases
    python tools/parity/gen_transfer_setup_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import copy
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "transfer_setup_cases.json"

from telegram_archive.core import telegram_identity_migration  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402


class Channel:
    def __init__(self, id, title=None, username=None):
        self.id, self.title, self.username = id, title, username


class Chat(Channel):
    pass


class User(Channel):
    pass


KINDS = {"Channel": Channel, "Chat": Chat, "User": User}
ENTITIES = {5001: ("Channel", "Source A", None), 5002: ("Channel", None, "src_b"), 5003: ("Chat", None, None), 6001: ("Channel", "Destination", None),
            77: ("User", "Saved", None), 5004: ("Channel", "Ünïcode", None)}


def entity(raw):
    kind, title, username = ENTITIES[raw]
    return KINDS[kind](raw, title, username)


def described(raw):
    e = entity(raw)
    return {"raw_id": raw, "marked": t.canonical_peer_id(e), "title": t.channel_display_name(e)}


class Stop(BaseException):
    pass


def error(spec):
    raise (getattr(builtins, spec["class"], None) or type(spec["class"], (Exception,), {}))(spec["text"])


def run(case):
    calls = []
    inputs = list(case.get("inputs", []))
    answers = list(case.get("answers", []))
    choices = list(case.get("choices", []))
    fail = case.get("fail", {})
    reached = {}

    def load(job_id, resume=False):
        calls.append(["state_load", resume])
        return copy.deepcopy(case.get("saved", {"items": {}}) if resume else case.get("fresh", {"items": {}}))

    def save(state):
        calls.append(["state_save", copy.deepcopy(state)])

    async def login(config):
        calls.append(["login", copy.deepcopy(config)])
        if fail.get("login"):
            error(fail["login"])
        return object()

    async def resolve(client, x):
        calls.append(["resolve", x])
        if x not in ENTITIES:
            raise ValueError(f"no channel {x}")
        return entity(x)

    async def catalog(client):
        calls.append(["load_channel_catalog"])
        return []

    async def choose(client, catalog, label, blocked_ids=None, show_catalog=True):
        calls.append(["choose", label, sorted(blocked_ids or []), show_catalog])
        return entity(choices.pop(0))

    def ask(prompt, default=False):
        calls.append(["ask_yes_no", prompt, default])
        return answers.pop(0) if answers else True

    def fake_input(prompt=""):
        calls.append(["input", prompt])
        return inputs.pop(0)

    class Db:
        def log(self, text, level="INFO", **_kw):
            calls.append(["log", text, level])

        def get_job(self, job_id):
            calls.append(["get_job", job_id])
            if fail.get(f"get_job:{job_id}"):
                error(fail[f"get_job:{job_id}"])
            return copy.deepcopy(case.get("jobs", {}).get(job_id))

    def rekey(db, raw, marked, roots):
        calls.append(["rekey", raw, marked])
        got = case.get("rekey", {}).get(raw, {})
        if "error" in got:
            error(got["error"])
        return got

    async def to_thread(fn, *a, **k):
        return fn(*a, **k)

    async def child(db, manager, manager_loop, **kw):
        f = sys._getframe(1)
        loc = f.f_locals
        reached.update({
            "source_mode": loc["source_mode"], "destination_mode": loc["destination_mode"], "orientation": loc["orientation"],
            "resolution_filter": loc["resolution_filter"], "max_minutes": loc["max_minutes"], "source_count": loc["source_count"],
            "duplicate_policy": loc["duplicate_policy"], "cover_policy": loc["cover_policy"],
            "sources": [int(s.id) for s in loc["sources"]], "destination": int(loc["destination"].id),
            "identity": [t.canonical_peer_id(e) for e in loc["identity_entities"]], "can_resume": loc["can_resume"], "app_managed": loc["app_managed"],
            "inventory_channels": kw["channel_ids"], "state": copy.deepcopy(loc["state"]),
            "orders": {k: list(v) for k, v in loc["state"].items() if isinstance(v, dict)},
        })
        raise Stop()

    patches = {"STARTUP_IMPORT_ERRORS": case.get("startup_errors", []), "transfer_job_state_load": load, "transfer_job_state_save": save,
               "load_json": lambda path, default: copy.deepcopy(case.get("config_file", {"api_id": 1})), "login_and_get_client": login,
               "resolve_saved_entity": resolve, "load_channel_catalog": catalog, "choose_channel_from_catalog": choose, "ask_yes_no": ask,
               "MEDIA_MANAGER_DB": Db() if case.get("db", True) else None, "_run_metadata_child_job": child}
    missing = object()
    keep = {k: getattr(t, k, missing) for k in patches}
    keep_input, keep_print, keep_thread, keep_rekey = builtins.input, builtins.print, asyncio.to_thread, telegram_identity_migration.rekey_legacy_channel_rows
    for k, v in patches.items():
        setattr(t, k, v)
    builtins.input = fake_input
    builtins.print = lambda *a, end="\n", flush=False, **k: calls.append(["print", " ".join(str(x) for x in a)])
    asyncio.to_thread = to_thread
    telegram_identity_migration.rekey_legacy_channel_rows = rekey
    loop = asyncio.new_event_loop()
    try:
        loop.run_until_complete(t.telegram_transfer_job_main(job_id=case.get("job_id", "J1"), resume_job_id=case.get("resume"), job_detail=case.get("detail")))
        result = {"stopped": True}
    except Stop:
        result = {"ready": reached}
    except BaseException as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": [type(exc).__name__, str(exc)]}
    finally:
        for k, v in keep.items():
            if v is missing:
                delattr(t, k)
            else:
                setattr(t, k, v)
        builtins.input, builtins.print, asyncio.to_thread = keep_input, keep_print, keep_thread
        telegram_identity_migration.rekey_legacy_channel_rows = keep_rekey
        loop.close()
    # The states as text too: the case file sorts its keys, and the order of a state's keys is part of what is checked.
    texts = {f"{k}_text": json.dumps(case[k]) for k in ("saved", "fresh") if k in case}
    return {**case, **texts, "result": result, "calls": calls}


def process(**kw):
    d = {"workflow": "process", "source_channels": [5001, "5002"], "destination_channel": 6001}
    d.update(kw)
    return d


SAVED = {
    "config": {"source_channels": [{"id": 5001, "title": "old"}], "destination_channel": {"id": 6001}, "source_mode": "VIDEO", "destination_mode": "file",
               "orientation": "vertical", "duplicate_policy": "ASK", "max_duration_minutes": 12, "resolution_filter": "1080p"},
    "items": {"5001:6001:7:VIDEO:FILE": {"status": "PAIR_COPIED"}, "5001:999:8:VIDEO:FILE": {"x": 1}, "-1005001:-1006001:9:VIDEO:FILE": {"y": 2},
              "5001:6001:9:VIDEO:FILE": {"old": 1}},
    "scan_manifest": {"5001": [{"message_id": 7}], "x": 1, "y": 2},
    "scan_progress": {"5001": {"complete": True}, "-1005001": {"keep": 1}},
    "database_inventory": [],
    "metadata_prefetch": {"5001:7": {"status": "READY"}, "50011:3": {"z": 1}, "-1005001:8": {"q": 1}, "5001:8": {"old": 1}},
    "preparation_jobs": {"inventory": "C1", "metadata_assets": "C2"},
}
JOBS = {"C1": {"detail": json.dumps({"channel_ids": ["5001", "6001"]})}, "C2": {"detail": json.dumps({"channel_ids": ["-1005001"]})}}
DIALOG = ["1", "1", "2", "2", "3", "2"]
CASES = [
    {"label": "startup prerequisites missing", "startup_errors": ["telethon is not installed", "ffmpeg missing"]},
    {"label": "configured by the manager", "detail": process()},
    {"label": "configured, every rule", "detail": process(source_mode="file", destination_mode="video", orientation="vertical", resolution_filter=" 720 ",
                                                           max_duration_minutes="10,5", snapshot_policy="Generate", duplicate_check={"destination": False, "source": True},
                                                           cleanup={"enabled": False}, prepare_metadata=1, delete_source=False)},
    {"label": "configured, existing snapshots in capitals", "detail": process(snapshot_policy="Existing")},
    {"label": "configured, a user saved under its own id", "detail": process(source_channels=[77]), "fresh": {"items": {"77:6001:1:VIDEO:VIDEO": {}}, "scan_manifest": {"77": [1], "z": 0}}},
    {"label": "configured, asks first", "detail": process(auto_confirm=False), "answers": [True]},
    {"label": "configured, refused", "detail": process(auto_confirm=0), "answers": [False]},
    {"label": "configured, no destination", "detail": process(destination_channel="")},
    {"label": "configured, destination text", "detail": process(destination_channel="6001")},
    {"label": "configured, destination not a number", "detail": process(destination_channel="dest")},
    {"label": "configured, destination a float", "detail": process(destination_channel=6001.0)},
    {"label": "configured, bad resolution", "detail": process(resolution_filter="8K")},
    {"label": "configured, bad duration", "detail": process(max_duration_minutes="soon")},
    {"label": "configured, duration zero", "detail": process(max_duration_minutes=0, resolution_filter=None)},
    {"label": "configured, duration flag", "detail": process(max_duration_minutes=True)},
    {"label": "configured, channel text digits", "detail": process(source_channels="77")},
    {"label": "configured, unknown channel", "detail": process(source_channels=[5001, 9999])},
    {"label": "configured, login fails", "detail": process(), "fail": {"login": {"class": "ConnectionError", "text": "offline"}}},
    {"label": "configured, a chat and a user", "detail": process(source_channels=[5003, 77, 5001, 5001]), "rekey": {"5003": {"media": 2, "files": 0}}},
    {"label": "configured, no database", "detail": process(), "db": False},
    {"label": "configured, rekey fails", "detail": process(), "rekey": {"5001": {"error": {"class": "OSError", "text": "locked"}}}},
    {"label": "configured, rekey changes nothing", "detail": process(), "rekey": {"5001": {"media": 0, "x": None}}},
    {"label": "configured, workflow other", "detail": process(workflow="scan"), "inputs": ["9"]},
    {"label": "resume", "resume": "J0", "saved": SAVED, "jobs": JOBS, "rekey": {"5001": {"media": 3, "thumbs": 1}}},
    {"label": "resume, kept sources", "resume": "J0", "job_id": None, "saved": {**SAVED, "config": {**SAVED["config"], "delete_source": False, "source_count": "3"}}},
    {"label": "resume, inventory child matches", "resume": "J0", "saved": SAVED,
     "jobs": {"C1": {"detail": json.dumps({"channel_ids": ["-1006001", "-1005001"]})}, "C2": {"detail": json.dumps({"channel_ids": ["-1005001", "-1006001"]})}}},
    {"label": "resume without source mode", "resume": "J0", "saved": {**SAVED, "config": {k: v for k, v in SAVED["config"].items() if k != "source_mode"}}, "detail": process()},
    {"label": "resume without destination mode", "resume": "J0", "saved": {**SAVED, "config": {k: v for k, v in SAVED["config"].items() if k != "destination_mode"}},
     "detail": process()},
    {"label": "resume, children unreadable", "resume": "J0", "saved": SAVED,
     "jobs": {"C2": {"detail": "{bad"}}, "fail": {"get_job:C1": {"class": "OSError", "text": "x"}}},
    {"label": "resume, children empty or odd", "resume": "J0", "saved": SAVED, "jobs": {"C1": {"detail": json.dumps({"channel_ids": []})}, "C2": {"detail": "[1]"}}},
    {"label": "resume, children list", "resume": "J0", "saved": {**SAVED, "preparation_jobs": ["C1"]}},
    {"label": "resume, children list without database", "resume": "J0", "saved": {**SAVED, "preparation_jobs": ["C1"]}, "db": False},
    {"label": "resume, channel not an object", "resume": "J0", "saved": {**SAVED, "config": {**SAVED["config"], "source_channels": ["5001"]}}},
    {"label": "resume, destination without id", "resume": "J0", "saved": {**SAVED, "config": {**SAVED["config"], "destination_channel": {"title": "d"}}}},
    {"label": "resume, incomplete config falls back to the manager's", "resume": "J0", "saved": {"config": {"source_mode": "VIDEO"}}, "detail": process()},
    {"label": "terminal, video to video", "inputs": DIALOG, "choices": [5001, 5002, 6001], "answers": [True]},
    {"label": "terminal, file to file", "inputs": ["2", "2", "1", " 1 "], "choices": [77, 6001], "answers": [False]},
    {"label": "terminal, file to video", "inputs": ["2", "1", "2", "2", "3", "1"], "choices": [5004, 6001]},
    {"label": "terminal, video to file", "inputs": ["1", "2", "1", "1", "1"], "choices": [5002, 6001]},
    {"label": "terminal, bad source media", "inputs": ["3"]},
    {"label": "terminal, bad destination media", "inputs": ["1", ""]},
    {"label": "terminal, bad orientation", "inputs": ["1", "1", "4"]},
    {"label": "terminal, bad duplicate check", "inputs": ["1", "1", "1", "x"]},
    {"label": "terminal, bad cover", "inputs": ["1", "1", "1", "1", "0"]},
    {"label": "terminal, count not a number", "inputs": ["1", "1", "1", "1", "1", "two"]},
    {"label": "terminal, count zero", "inputs": ["1", "1", "1", "1", "1", "0"]},
    {"label": "terminal, count with sign", "inputs": ["1", "1", "1", "1", "1", " +1 "], "choices": [5003, 5003]},
]


def build() -> str:
    data = {"entities": {str(k): described(k) for k in ENTITIES}, "cases": [run(c) for c in CASES]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_transfer_setup_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
