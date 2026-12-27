"""Record one source channel's candidates in a transfer job (`media_manager/mm_vertical_mover.py`: `telegram_transfer_job_main`, from a
channel's banner to its first item) for `ax_telegram::transfer_candidates`.

The real job runs as `gen_transfer_setup_vectors.py` runs it, over the case's source and a second one. The calls are recorded from the
first source's checkpoint; the job is stopped at its first item, or when the second source begins. The scan, the Telegram reads, the
record book, the prefetch and the saved OSHASHes are stand-ins.

`crates/ax-telegram/tests/transfer_candidates.rs` replays them.

    python tools/parity/gen_transfer_candidates_vectors.py            # rewrite the cases
    python tools/parity/gen_transfer_candidates_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import contextlib
import copy
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(Path(__file__).resolve().parent))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "transfer_candidates_cases.json"

import gen_mover_scan_vectors as scan  # noqa: E402
import gen_transfer_setup_vectors as setup  # noqa: E402
from telegram_archive.core import telegram_identity_migration  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402


class Stop(BaseException):
    pass


def vid(mid, w=1080, h=1920, duration=None, media_duration=None):
    v = scan.vid(mid, w=w, h=h)
    if duration is not None:
        v["file"]["duration"] = duration
    if media_duration is not None:
        v["media"] = [{"class": "DocumentAttributeVideo", "w": w, "h": h, "duration": media_duration}]
    return v


def message(spec):
    m = scan.message(spec)
    if spec.get("file", {}).get("duration") is not None:
        m.file.duration = spec["file"]["duration"]
    return m


def error(spec):
    raise (getattr(builtins, spec["class"], None) or type(spec["class"], (Exception,), {}))(spec["text"])


def run(case):
    calls = []
    taken = {}
    messages = {str(s["id"]): s for s in case.get("messages", [vid(1), vid(2)])}
    gone = set(case.get("gone", []))
    answers = list(case.get("answers", []))
    marked = setup.described(case.get("source", 5001))["marked"]

    def save(state):
        calls.append(["state_save", copy.deepcopy(state)])

    class Client:
        async def get_messages(self, chat, ids=None):
            calls.append(["get_messages", list(ids)])
            got = [message(messages[str(i)]) for i in ids if str(i) in messages and i not in gone]
            if case.get("single_answer"):
                return got[0] if got else None
            return got

        async def disconnect(self):
            pass

    async def login(config):
        return Client()

    async def resolve(client, x):
        return setup.entity(x)

    class Rows:
        def __init__(self, row):
            self.row = row

        def fetchone(self):
            return self.row

    class Conn:
        def execute(self, sql, params):
            calls.append(["is_recorded", str(params[0]), params[1]])
            return Rows((1,) if params[1] in case.get("recorded", []) else None)

    class Db:
        lock = contextlib.nullcontext()
        conn = Conn()

        def log(self, *a, **k):
            pass

        def get_job(self, job_id):
            return None

    async def child(db, manager, manager_loop, **kw):
        return "INV"

    async def index(client, destination):
        return {}

    async def checkpoint():
        loc = sys._getframe(1).f_locals
        i = loc.get("source_index")
        if i == 2 and "restore_manifest" not in sys._getframe(1).f_code.co_name:
            raise Stop()
        if i == 1 and not taken and sys._getframe(1).f_code.co_name == "telegram_transfer_job_main":
            taken.update({
                "source_mode": loc["source_mode"], "destination_mode": loc["destination_mode"], "orientation": loc["orientation"],
                "resolution_filter": loc["resolution_filter"], "max_minutes": loc["max_minutes"], "source_count": loc["source_count"],
                "duplicate_policy": loc["duplicate_policy"], "cover_policy": loc["cover_policy"],
                "sources": [int(s.id) for s in loc["sources"]], "destination": int(loc["destination"].id),
                "identity": [int(e.id) for e in loc["identity_entities"]], "can_resume": loc["can_resume"], "app_managed": loc["app_managed"],
                "state_text": json.dumps(loc["state"]),
            })
            calls.clear()
        calls.append(["checkpoint"])

    async def scan_candidates(client, source, source_mode, orientation, state=None, max_minutes=None, resolution_filter="ANY"):
        calls.append(["scan"])
        spec = case.get("scan", {"messages": [1, 2]})
        if "error" in spec:
            error(spec["error"])
        for field, value in spec.get("writes", {}).items():
            state.setdefault(field, {})[marked] = copy.deepcopy(value)
        if "records" in spec:
            return copy.deepcopy(spec["records"])
        return [message(messages[str(i)]) for i in spec["messages"]]

    async def prefetch(client, source, pending, state, db=None):
        calls.append(["prefetch", [int(m.id) for m in pending]])
        for m in pending:
            state.setdefault("metadata_prefetch", {})[f"{marked}:{int(m.id)}"] = {"status": "READY"}

    def oshashes(db, channel):
        calls.append(["saved_oshashes", str(channel)])
        return {int(k): v for k, v in case.get("oshashes", {"1": "aa"}).items()}

    def ask(prompt, default=False):
        calls.append(["ask_yes_no", prompt, default])
        return answers.pop(0) if answers else True

    def first_item(pending, size, paused=False, now=None):
        loc = sys._getframe(1).f_locals
        taken["candidates"] = [int(m.id) for m in loc["candidates"]]
        taken["oshashes"] = {str(k): v for k, v in loc["source_oshashes"].items()}
        taken["final"] = copy.deepcopy(loc["state"])
        raise Stop()

    patches = {"STARTUP_IMPORT_ERRORS": [], "transfer_job_state_load": lambda job_id, resume=False: copy.deepcopy(case.get("saved" if resume else "fresh", {"items": {}})),
               "transfer_job_state_save": save, "load_json": lambda path, default: {}, "login_and_get_client": login, "resolve_saved_entity": resolve,
               "MEDIA_MANAGER_DB": Db() if case.get("db", True) else None, "_run_metadata_child_job": child,
               "build_transfer_destination_duplicate_index": index, "transfer_control_checkpoint": checkpoint, "transfer_scan_candidates": scan_candidates,
               "transfer_prefetch_metadata": prefetch, "_transfer_saved_oshashes": oshashes, "ask_yes_no": ask, "group_should_finish": first_item}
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
    loop = asyncio.new_event_loop()
    try:
        loop.run_until_complete(t.telegram_transfer_job_main(job_id="J1", resume_job_id=case.get("resume"), job_detail=case.get("detail", setup.process(
            source_channels=[case.get("source", 5001), 5002]))))
        result = {"finished": True}
    except Stop:
        result = {"ok": {"candidates": taken.pop("candidates"), "oshashes": taken.pop("oshashes")}} if "candidates" in taken else {"skipped": True}
    except BaseException as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": [type(exc).__name__, str(exc)]}
    finally:
        for k, v in keep.items():
            if v is missing:
                delattr(t, k)
            else:
                setattr(t, k, v)
        builtins.print, asyncio.to_thread = keep_print, keep_thread
        telegram_identity_migration.rekey_legacy_channel_rows = keep_rekey
        loop.close()
    final = taken.pop("final", None)
    return {**case, "messages": list(messages.values()), "setup": taken, "result": result, "calls": calls, "final": final}


P = setup.process
SAVED = {"config": {"source_channels": [{"id": 5001}, {"id": 5002}], "destination_channel": {"id": 6001}, "source_mode": "VIDEO", "destination_mode": "VIDEO",
                    "duplicate_check": {}},
         "scan_manifest": {"-1005001": [{"message_id": 2}, {"message_id": 1}, {"message_id": None}, {"message_id": "3"}]},
         "scan_progress": {"-1005001": {"complete": True}}}
MANY = [vid(i) for i in range(1, 251)]
CASES = [
    {"label": "scanned"},
    {"label": "scanned, nothing found", "scan": {"messages": []}},
    {"label": "scanned, records returned", "scan": {"records": [{"message_id": 2}, {"message_id": 1}]}},
    {"label": "scanned, records returned but gone", "scan": {"records": [{"message_id": 2}]}, "gone": [2]},
    {"label": "scanned, no records", "scan": {"records": []}},
    {"label": "not resumed, a saved manifest is scanned again", "fresh": {"items": {}, "scan_manifest": {"-1005001": [{"message_id": 2}]},
                                                                   "scan_progress": {"-1005001": {"complete": True}}}},
    {"label": "not resumed, an interrupted manifest is scanned again", "fresh": {"items": {}, "scan_manifest": {"-1005001": [{"message_id": 2}]}}},
    {"label": "scan fails", "scan": {"error": {"class": "ConnectionError", "text": "down"}}},
    {"label": "resumed, manifest complete", "resume": "J0", "saved": SAVED, "messages": [vid(1), vid(2), vid(3)]},
    {"label": "resumed, manifest of 250", "resume": "J0", "saved": {**SAVED, "scan_manifest": {"-1005001": [{"message_id": i} for i in range(1, 251)]}}, "messages": MANY,
     "gone": [7, 150]},
    {"label": "resumed, single answer", "resume": "J0", "saved": {**SAVED, "scan_manifest": {"-1005001": [{"message_id": 2}]}}, "single_answer": True},
    {"label": "resumed, scan interrupted", "resume": "J0", "saved": {**SAVED, "scan_progress": {"-1005001": {"complete": False, "last_id": 12345}}},
     "scan": {"messages": [], "writes": {"scan_manifest": [{"message_id": 1}, {"message_id": 2}], "scan_progress": {"complete": True}}}, "messages": [vid(1), vid(2), vid(3)]},
    {"label": "resumed, scan interrupted, no last id", "resume": "J0", "saved": {**SAVED, "scan_progress": {}}, "scan": {"messages": [2]}, "messages": [vid(1), vid(2), vid(3)]},
    {"label": "resumed, last id text", "resume": "J0", "saved": {**SAVED, "scan_progress": {"-1005001": {"last_id": "9"}}}},
    {"label": "resumed, no manifest", "resume": "J0", "saved": {**SAVED, "scan_manifest": {}}},
    {"label": "resumed, record not an object", "resume": "J0", "saved": {**SAVED, "scan_manifest": {"-1005001": [7]}}},
    {"label": "resumed, progress not an object", "resume": "J0", "saved": {**SAVED, "scan_progress": {"-1005001": 1}}},
    {"label": "resumed, manifest table a list", "resume": "J0", "saved": {**SAVED, "scan_manifest": [1]}},
    {"label": "resolution filter", "detail": P(source_channels=[5001, 5002], resolution_filter="1080"),
     "messages": [vid(1), vid(2, w=720, h=1280), vid(3, w=0, h=0), vid(4, w=2160, h=3840)], "scan": {"messages": [1, 2, 3, 4]}},
    {"label": "resolution filter keeps none", "detail": P(source_channels=[5001, 5002], resolution_filter="480p"), "scan": {"messages": [1, 2]}},
    {"label": "duration filter", "detail": P(source_channels=[5001, 5002], max_duration_minutes=2),
     "messages": [vid(1, duration=30), vid(2, duration=150), vid(3), vid(4, media_duration=60), vid(5, duration="40"), vid(6, duration=0, media_duration=200),
                  vid(7, duration=-5, media_duration=10)], "scan": {"messages": [1, 2, 3, 4, 5, 6, 7]}},
    {"label": "duration filter keeps none", "detail": P(source_channels=[5001, 5002], max_duration_minutes=0.1), "scan": {"messages": [1]}},
    {"label": "both filters", "detail": P(source_channels=[5001, 5002], max_duration_minutes=5, resolution_filter="1080p"),
     "messages": [vid(1, duration=30), vid(2, w=720, h=1280, duration=30), vid(3, duration=900)], "scan": {"messages": [1, 2, 3]}},
    {"label": "record book knows some", "recorded": [2], "messages": [vid(1), vid(2), vid(3)], "scan": {"messages": [1, 2, 3]}},
    {"label": "record book check off", "detail": P(source_channels=[5001, 5002], duplicate_check={"database": False})},
    {"label": "no database", "db": False},
    {"label": "metadata partly ready", "fresh": {"items": {}, "metadata_prefetch": {"-1005001:1": {"status": "READY"}, "-1005001:2": {"status": "ready"}}}},
    {"label": "metadata all ready", "fresh": {"items": {}, "metadata_prefetch": {"-1005001:1": {"status": "READY"}, "-1005001:2": {"status": "READY"}}}},
    {"label": "metadata entry not an object", "fresh": {"items": {}, "metadata_prefetch": {"-1005001:1": "READY"}}},
    {"label": "no saved oshashes", "oshashes": {}},
    {"label": "terminal confirms", "detail": P(source_channels=[5001, 5002], auto_confirm=False), "answers": [True, True]},
    {"label": "terminal passes the channel over", "detail": P(source_channels=[5001, 5002], auto_confirm=False), "answers": [True, False]},
    {"label": "a channel already under its marked id", "source": 77},
]


def build() -> str:
    data = {"entities": {str(k): setup.described(k) for k in setup.ENTITIES}, "cases": [run(c) for c in CASES]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_transfer_candidates_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
