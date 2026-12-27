"""Record a transfer job's run over its source channels (`media_manager/mm_vertical_mover.py`: `telegram_transfer_job_main`, from its timer
reset to its end) for `ax_telegram::transfer_run`.

The real job runs as `gen_transfer_candidates_vectors.py` runs it, to its end. The calls are recorded from the first source's checkpoint.
Posting, the grouped finish, the timer and the duplicate keys of a message are stand-ins; the destination's duplicate index is the case's.

`crates/ax-telegram/tests/transfer_run.rs` replays them.

    python tools/parity/gen_transfer_run_vectors.py            # rewrite the cases
    python tools/parity/gen_transfer_run_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import contextlib
import copy
import json
import sys
import time
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(Path(__file__).resolve().parent))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "transfer_run_cases.json"

import gen_transfer_candidates_vectors as cand  # noqa: E402
import gen_transfer_setup_vectors as setup  # noqa: E402
from telegram_archive.core import telegram_identity_migration  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

vid = cand.vid


def error(spec):
    cls = spec["class"]
    if cls == "CancelledError":
        raise asyncio.CancelledError(spec["text"])
    raise (getattr(t, cls, None) or getattr(builtins, cls, None) or type(cls, (Exception,), {}))(spec["text"])


def keys_of(case, message, oshash=""):
    keys = [tuple(k) for k in case.get("keys", {}).get(str(int(message.id)), [["document_id", f"d{int(message.id)}"]])]
    if oshash:
        keys.insert(0, ("oshash", oshash))
    return keys


def run(case):
    calls = []
    taken = {}
    messages = {str(s["id"]): s for s in case.get("messages", [vid(1), vid(2), vid(3)])}
    answers = list(case.get("answers", []))
    real_monotonic = time.monotonic
    timer = {"batches": 0, "fails": 0}

    def save(state):
        calls.append(["state_save", copy.deepcopy(state)])

    class Client:
        async def get_messages(self, chat, ids=None):
            calls.append(["get_messages", list(ids)])
            return [cand.message(messages[str(i)]) for i in ids if str(i) in messages]

        async def disconnect(self):
            calls.append(["disconnect"])

    async def login(config):
        return Client()

    async def resolve(client, x):
        return setup.entity(x)

    class Rows:
        def fetchone(self):
            return None

    class Conn:
        def execute(self, sql, params):
            calls.append(["is_recorded", str(params[0]), params[1]])
            return Rows()

    class Db:
        lock = contextlib.nullcontext()
        conn = Conn()

        def log(self, text, level="INFO", event=None, job_id=None, details=None, **k):
            calls.append(["db_log", text, level, event, details])
            if event == "telegram_transfer.summary":
                loc = sys._getframe(1).f_locals
                taken["final"] = copy.deepcopy(loc["state"])
                taken["index_after"] = [[list(k), v] for k, v in loc["destination_duplicate_index"].items()]

        def get_job(self, job_id):
            return None

    async def child(db, manager, manager_loop, **kw):
        return "INV"

    async def index(client, destination):
        return {tuple(k): list(v) for k, v in case.get("index", [])}

    async def checkpoint():
        loc = sys._getframe(1).f_locals
        if loc.get("source_index") == 1 and not taken and sys._getframe(1).f_code.co_name == "telegram_transfer_job_main":
            taken.update({
                "source_mode": loc["source_mode"], "destination_mode": loc["destination_mode"], "orientation": loc["orientation"],
                "resolution_filter": loc["resolution_filter"], "max_minutes": loc["max_minutes"], "source_count": loc["source_count"],
                "duplicate_policy": loc["duplicate_policy"], "cover_policy": loc["cover_policy"],
                "sources": [int(s.id) for s in loc["sources"]], "destination": int(loc["destination"].id),
                "identity": [int(e.id) for e in loc["identity_entities"]], "can_resume": loc["can_resume"], "app_managed": loc["app_managed"],
                "state_text": json.dumps(loc["state"]), "delivery_batch": loc["delivery_batch"],
                "index": [[list(k), list(v)] for k, v in loc["destination_duplicate_index"].items()],
            })
            calls[:] = [c for c in calls if c == ["reset_timers"]]   # the run starts at the timer reset, just before
        calls.append(["checkpoint"])

    async def scan_candidates(client, source, source_mode, orientation, state=None, max_minutes=None, resolution_filter="ANY"):
        calls.append(["scan"])
        ids = case.get("scan", {}).get(str(int(source.id)), [1, 2, 3])
        return [cand.message(messages[str(i)]) for i in ids]

    async def prefetch(client, source, pending, state, db=None):
        calls.append(["prefetch", [int(m.id) for m in pending]])

    def oshashes(db, channel):
        calls.append(["saved_oshashes", str(channel)])
        return {int(k): v for k, v in case.get("oshashes", {}).items()}

    def ask(prompt, default=False):
        calls.append(["ask_yes_no", prompt, default])
        return answers.pop(0) if answers else True

    def entry_of(source, destination, message, state, sm, dm):
        return state["items"].setdefault(t.media_mode_key(source, destination, message.id, sm, dm), {})

    async def post_one(client, source, destination, message, state, sm, dm, **kw):
        mid = int(message.id)
        calls.append(["post_one", mid])
        spec = case.get("post", {}).get(str(mid), {})
        if "error" in spec:
            error(spec["error"])
        entry = entry_of(source, destination, message, state, sm, dm)
        entry["status"] = "POSTED"
        if "dest" in spec:
            entry["destination_video_id"] = spec["dest"]
        workdir = SimpleNamespace(cleanup=lambda: calls.append(["discard", mid]))
        return SimpleNamespace(message=message, entry=entry, workdir=workdir, posted_at=case.get("posted_at", {}).get(str(mid), 100.0))

    async def process_one(client, source, destination, message, state, sm, dm, **kw):
        mid = int(message.id)
        calls.append(["process_one", mid])
        spec = case.get("process", {}).get(str(mid), {})
        if "error" in spec:
            error(spec["error"])
        entry = entry_of(source, destination, message, state, sm, dm)
        if "dest" in spec:
            entry["destination_video_id"] = spec["dest"]
        ok = spec.get("ok", True)
        entry["status"] = "COMPLETE" if ok else "FAILED"
        return ok

    async def finish_moves(client, source, destination, group, state, sm, dm, db=None, save_state_fn=None):
        ids = [int(m.message.id) for m in group]
        calls.append(["finish_moves", ids])
        if "finish_error" in case:
            error(case["finish_error"])
        results = []
        for m in group:
            spec = case.get("finish", {}).get(str(int(m.message.id)))
            if spec:
                results.append((getattr(builtins, spec["class"], None) or RuntimeError)(spec["text"]))
            else:
                m.entry["status"] = "COMPLETE"
                m.entry["source_deleted"] = True
                results.append(None)
        return results

    class Timer:
        items = [1] if case.get("timer_items", True) else []

        def reset(self):
            calls.append(["reset_timers"])

        def batch(self, n):
            timer["batches"] += 1
            calls.append(["timer_batch", n])

        def finish(self, clock, ok=True):
            timer["fails"] += 1
            calls.append(["timer_failed"])

        def text(self):
            return f"T{timer['batches']}/{timer['fails']}"

        def summary(self):
            return {"batches": timer["batches"], "fails": timer["fails"]}

    timing = SimpleNamespace(TIMER=Timer(), ItemClock=lambda: None)
    pause = SimpleNamespace(is_set=lambda: not case.get("paused", False))
    patches = {"STARTUP_IMPORT_ERRORS": [], "transfer_job_state_load": lambda job_id, resume=False: copy.deepcopy(case.get("saved" if resume else "fresh", {"items": {}})),
               "transfer_job_state_save": save, "load_json": lambda path, default: {}, "login_and_get_client": login, "resolve_saved_entity": resolve,
               "MEDIA_MANAGER_DB": Db() if case.get("db", True) else None, "_run_metadata_child_job": child,
               "build_transfer_destination_duplicate_index": index, "transfer_control_checkpoint": checkpoint, "transfer_scan_candidates": scan_candidates,
               "transfer_prefetch_metadata": prefetch, "_transfer_saved_oshashes": oshashes, "ask_yes_no": ask,
               "media_post_one": post_one, "media_process_one": process_one, "_media_finish_moves": finish_moves, "_transfer_timing": timing,
               "CoverReuse": SimpleNamespace(reset=lambda: None), "PAUSE_EVENT": pause,
               "_transfer_duplicate_keys": lambda message, oshash="": keys_of(case, message, oshash)}
    missing = object()
    keep = {k: getattr(t, k, missing) for k in patches}
    keep_print, keep_thread, keep_rekey = builtins.print, asyncio.to_thread, telegram_identity_migration.rekey_legacy_channel_rows
    for k, v in patches.items():
        setattr(t, k, v)
    builtins.print = lambda *a, end="\n", flush=False, **k: calls.append(["print", " ".join(str(x) for x in a)])
    telegram_identity_migration.rekey_legacy_channel_rows = lambda db, raw, marked, roots: {}

    async def to_thread(fn, *a, **k):
        return fn(*a, **k)

    asyncio.to_thread = to_thread
    time.monotonic = lambda: case.get("now", 100.0)
    loop = asyncio.new_event_loop()
    loop.time = real_monotonic
    try:
        loop.run_until_complete(t.telegram_transfer_job_main(job_id="J1", resume_job_id=case.get("resume"), job_detail=case.get("detail", setup.process(source_channels=[5001]))))
        result = {"ok": True}
    except BaseException as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": [type(exc).__name__, str(exc)]}
    finally:
        time.monotonic = real_monotonic
        for k, v in keep.items():
            if v is missing:
                delattr(t, k)
            else:
                setattr(t, k, v)
        builtins.print, asyncio.to_thread = keep_print, keep_thread
        telegram_identity_migration.rekey_legacy_channel_rows = keep_rekey
        loop.close()
    final, after = taken.pop("final", None), taken.pop("index_after", None)
    return {**case, "messages": list(messages.values()), "setup": taken, "result": result, "calls": calls, "final": final, "index_after": after}


P = setup.process


def resumed(policy, items=True):
    return ({"items": {}} if items else {}) | {"config": {"source_channels": [{"id": 5001}], "destination_channel": {"id": 6001}, "source_mode": "VIDEO", "destination_mode": "VIDEO",
                       "duplicate_check": {}, "duplicate_policy": policy}}


ONE = [5001]
CASES = [
    {"label": "grouped, finished at the channel's end"},
    {"label": "grouped in twos", "detail": P(source_channels=ONE, delivery_batch_size=2), "messages": [vid(i) for i in range(1, 6)], "scan": {"5001": [1, 2, 3, 4, 5]}},
    {"label": "one at a time", "detail": P(source_channels=ONE, delivery_batch_size=1)},
    {"label": "files to videos are never grouped", "detail": P(source_channels=ONE, source_mode="FILE", destination_mode="VIDEO", delivery_batch_size=5)},
    {"label": "one at a time, a move fails", "detail": P(source_channels=ONE, delivery_batch_size=1), "process": {"2": {"ok": False}}},
    {"label": "one at a time, a move raises", "detail": P(source_channels=ONE, delivery_batch_size=1), "process": {"2": {"error": {"class": "OSError", "text": "disk"}}}},
    {"label": "no saved snapshots", "post": {"2": {"error": {"class": "ContactSheetUnavailable", "text": "no sheet"}}}},
    {"label": "no saved snapshots, one at a time", "detail": P(source_channels=ONE, delivery_batch_size=1),
     "process": {"1": {"error": {"class": "ContactSheetUnavailable", "text": "a"}}, "3": {"error": {"class": "ContactSheetUnavailable", "text": "b"}}}},
    {"label": "cancelled while posting", "post": {"3": {"error": {"class": "CancelledError", "text": ""}}}},
    {"label": "a video of the group is not finished", "finish": {"2": {"class": "ConnectionError", "text": "verify failed"}}},
    {"label": "finishing the group raises", "finish_error": {"class": "RuntimeError", "text": "ledger"}},
    {"label": "paused", "paused": True},
    {"label": "a posted video waited too long", "posted_at": {"1": 0.0}},
    {"label": "the clock is read for a waiting group", "now": 170.0, "posted_at": {"1": 100.0, "2": 105.0}},
    {"label": "duplicate skipped", "detail": P(source_channels=ONE), "index": [[["document_id", "d2"], [77, "77", "x", 78]]]},
    {"label": "duplicate asked, kept out", "resume": "J0", "saved": resumed("ASK"), "index": [[["document_id", "d2"], [77]]], "answers": [False]},
    {"label": "duplicate asked, moved", "resume": "J0", "saved": resumed("ASK"), "index": [[["document_id", "d2"], [77]]], "answers": [True]},
    {"label": "duplicates not checked", "resume": "J0", "saved": resumed("NONE"), "index": [[["document_id", "d2"], [77]]]},
    {"label": "many duplicates", "detail": P(source_channels=ONE), "index": [[["document_id", "d1"], list(range(100, 125))]]},
    {"label": "a moved video is a duplicate of the next", "detail": P(source_channels=ONE),
     "keys": {"1": [["signature", "s"]], "2": [["signature", "s"]], "3": [["signature", "t"]]}, "post": {"1": {"dest": 900}}},
    {"label": "registered under its source id", "detail": P(source_channels=ONE), "keys": {"1": [["signature", "s"]], "2": [["signature", "s"]]}},
    {"label": "an oshash key", "detail": P(source_channels=ONE), "oshashes": {"2": "abcdef0123456789"},
     "index": [[["oshash", "abcdef0123456789"], [55]]]},
    {"label": "a saved destination id that is not a number", "detail": P(source_channels=ONE, delivery_batch_size=1), "process": {"1": {"dest": "abc"}}},
    {"label": "already moved and deleted", "fresh": {"items": {"-1005001:-1006001:2:VIDEO:VIDEO": {"status": "COMPLETE", "source_deleted": True},
                                                               "-1005001:-1006001:3:VIDEO:VIDEO": {"status": "COMPLETE", "source_deleted": False}}}},
    {"label": "timing every ten moves", "detail": P(source_channels=ONE, delivery_batch_size=1), "messages": [vid(i) for i in range(1, 13)],
     "scan": {"5001": list(range(1, 13))}},
    {"label": "two sources, the second empty", "detail": P(source_channels=[5001, 5002]), "scan": {"5002": []}},
    {"label": "two sources", "detail": P(source_channels=[5001, 5002], delivery_batch_size=2), "messages": [vid(i) for i in range(1, 6)],
     "scan": {"5001": [1, 2, 3], "5002": [4, 5]}},
    {"label": "resumed state without items", "resume": "J0", "saved": resumed("SKIP", items=False)},
    {"label": "destination check off", "detail": P(source_channels=ONE, duplicate_check={"destination": False}), "index": [[["document_id", "d2"], [77]]]},
    {"label": "no database", "db": False},
    {"label": "no timing", "timer_items": False},
    {"label": "failures logged as a warning", "finish": {"1": {"class": "ValueError", "text": "x"}}, "post": {"3": {"error": {"class": "ContactSheetUnavailable", "text": "c"}}}},
]


def build() -> str:
    data = {"entities": {str(k): setup.described(k) for k in setup.ENTITIES}, "cases": [run(c) for c in CASES]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_transfer_run_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
