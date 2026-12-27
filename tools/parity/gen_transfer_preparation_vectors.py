"""Record a transfer job's preparation (`media_manager/mm_vertical_mover.py`: `telegram_transfer_job_main`, from its first preparation
child to its channels) for `ax_telegram::transfer_preparation`.

The real job runs as `gen_transfer_setup_vectors.py` runs it. When it asks for its first child, the setup it reached and the state
(as text, in its own key order) are taken, and the calls are recorded from there. It is stopped when it resets its timer, before the
first channel. The children, the cleanup job, the duplicate scans and the destination index are stand-ins.

`crates/ax-telegram/tests/transfer_preparation.rs` replays them.

    python tools/parity/gen_transfer_preparation_vectors.py            # rewrite the cases
    python tools/parity/gen_transfer_preparation_vectors.py --check    # fail when they are out of date (CI)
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
sys.path.insert(0, str(Path(__file__).resolve().parent))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "transfer_preparation_cases.json"

import gen_transfer_setup_vectors as setup  # noqa: E402
from telegram_archive.core import telegram_identity_migration  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402


class Stop(BaseException):
    pass


def error(spec):
    raise (getattr(builtins, spec["class"], None) or type(spec["class"], (Exception,), {}))(spec["text"])


def run(case):
    calls = []
    children = list(case.get("children", ["INV1", "META1"]))
    taken = {}

    def save(state):
        calls.append(["state_save", copy.deepcopy(state)])

    async def login(config):
        return object()

    async def resolve(client, x):
        calls.append(["resolve", x])
        if x not in setup.ENTITIES:
            raise ValueError(f"no channel {x}")
        return setup.entity(x)

    class Db:
        def log(self, text, level="INFO", event=None, **_kw):
            calls.append(["log", text, level, event])

        def get_job(self, job_id):
            return None

    async def child(db, manager, manager_loop, *, parent_job_id, channel_ids, stages, label, existing_job_id=None):
        if not taken:
            loc = sys._getframe(1).f_locals
            taken.update({
                "source_mode": loc["source_mode"], "destination_mode": loc["destination_mode"], "orientation": loc["orientation"],
                "resolution_filter": loc["resolution_filter"], "max_minutes": loc["max_minutes"], "source_count": loc["source_count"],
                "duplicate_policy": loc["duplicate_policy"], "cover_policy": loc["cover_policy"],
                "sources": [int(s.id) for s in loc["sources"]], "destination": int(loc["destination"].id),
                "identity": [int(e.id) for e in loc["identity_entities"]], "can_resume": loc["can_resume"], "app_managed": loc["app_managed"],
                "state_text": json.dumps(loc["state"]),
            })
            calls.clear()
        calls.append(["run_child", list(channel_ids), list(stages), label, existing_job_id])
        got = children.pop(0)
        if isinstance(got, dict):
            error(got)
        return got

    async def cleanup(client_override=None, source_overrides=None, trash_override=None, auto_confirm=False, disconnect_client=True):
        calls.append(["run_cleanup", [int(s.id) for s in source_overrides], int(trash_override.id), auto_confirm, disconnect_client])
        if case.get("cleanup_error"):
            error(case["cleanup_error"])

    async def dup_scan(client, source):
        calls.append(["duplicate_scan", int(source.id)])
        got = case.get("audits", {}).get(str(source.id), {"stats": {"groups": 1}, "actions": [1, 2]})
        if isinstance(got, dict) and "error" in got:
            error(got["error"])
        return copy.deepcopy(got)

    async def index(client, destination):
        calls.append(["destination_duplicate_index"])
        if case.get("index_error"):
            error(case["index_error"])
        return {"doc:1": [5]}

    class Timer:
        def reset(self):
            taken["index"] = copy.deepcopy(sys._getframe(1).f_locals["destination_duplicate_index"])
            taken["final"] = copy.deepcopy(sys._getframe(1).f_locals["state"])
            raise Stop()

    patches = {"STARTUP_IMPORT_ERRORS": [], "transfer_job_state_load": lambda job_id, resume=False: copy.deepcopy(case.get("saved" if resume else "fresh", {"items": {}})),
               "transfer_job_state_save": save, "load_json": lambda path, default: {}, "login_and_get_client": login, "resolve_saved_entity": resolve,
               "MEDIA_MANAGER_DB": Db(), "_run_metadata_child_job": child, "channel_cleanup_job_main": cleanup, "duplicate_scan": dup_scan,
               "build_transfer_destination_duplicate_index": index}
    missing = object()
    keep = {k: getattr(t, k, missing) for k in patches}
    keep_print, keep_thread, keep_timer, keep_rekey = builtins.print, asyncio.to_thread, t._transfer_timing.TIMER, telegram_identity_migration.rekey_legacy_channel_rows
    for k, v in patches.items():
        setattr(t, k, v)
    builtins.print = lambda *a, end="\n", flush=False, **k: calls.append(["print", " ".join(str(x) for x in a)])
    t._transfer_timing.TIMER = Timer()
    telegram_identity_migration.rekey_legacy_channel_rows = lambda db, raw, marked, roots: {}

    async def to_thread(fn, *a, **k):
        return fn(*a, **k)

    asyncio.to_thread = to_thread
    loop = asyncio.new_event_loop()
    try:
        loop.run_until_complete(t.telegram_transfer_job_main(job_id="J1", resume_job_id=case.get("resume"), job_detail=case.get("detail")))
        result = {"finished": True}
    except Stop:
        result = {"ok": taken.pop("index")}
    except BaseException as exc:  # noqa: BLE001 - every failure is recorded
        result = {"error": [type(exc).__name__, str(exc)]}
    finally:
        for k, v in keep.items():
            if v is missing:
                delattr(t, k)
            else:
                setattr(t, k, v)
        builtins.print, asyncio.to_thread, t._transfer_timing.TIMER = keep_print, keep_thread, keep_timer
        telegram_identity_migration.rekey_legacy_channel_rows = keep_rekey
        loop.close()
    final = taken.pop("final", None)
    return {**case, "setup": taken, "result": result, "calls": calls, "final": final}


P = setup.process
CASES = [
    {"label": "plain transfer", "detail": P()},
    {"label": "destination check off", "detail": P(duplicate_check={"destination": False, "source": False})},
    {"label": "source duplicates counted", "detail": P(duplicate_check={"source": True}),
     "audits": {"5002": {"stats": {}, "actions": [1, 2, 3]}}},
    {"label": "source duplicates, scan fails", "detail": P(duplicate_check={"source": 1, "destination": 0}),
     "audits": {"5001": {"error": {"class": "ConnectionError", "text": "lost"}}, "5002": {"actions": None}}},
    {"label": "source duplicates, odd audits", "detail": P(duplicate_check={"source": True}), "audits": {"5001": None, "5002": {"stats": {"a": 1}, "actions": 7}}},
    {"label": "many duplicate actions", "detail": P(duplicate_check={"source": True}), "audits": {"5001": {"actions": list(range(1234))}}},
    {"label": "duplicate analysis not an object", "detail": P(duplicate_check={"source": True}), "fresh": {"items": {}, "duplicate_analysis": []}},
    {"label": "destination index fails", "detail": P(), "index_error": {"class": "TimeoutError", "text": "slow"}},
    {"label": "cleanup", "detail": P(cleanup={"enabled": True, "trash_channel": "77"})},
    {"label": "cleanup without trash", "detail": P(cleanup={"enabled": True})},
    {"label": "cleanup trash not a number", "detail": P(cleanup={"enabled": True, "trash_channel": "bin"})},
    {"label": "cleanup trash unknown", "detail": P(cleanup={"enabled": 1, "trash_channel": 9})},
    {"label": "cleanup fails", "detail": P(cleanup={"enabled": True, "trash_channel": 77}), "cleanup_error": {"class": "RuntimeError", "text": "trash full"}},
    {"label": "cleanup off", "detail": P(cleanup={"enabled": False, "trash_channel": 77})},
    {"label": "cleanup not an object", "detail": P(cleanup=["x"])},
    {"label": "prepared first", "detail": P(prepare_metadata=True)},
    {"label": "prepared first, generating snapshots", "detail": P(prepare_metadata=True, snapshot_policy="automatic")},
    {"label": "prepared first, child stops", "detail": P(prepare_metadata=True), "children": ["INV1", {"class": "RuntimeError", "text": "child C2 ended FAILED"}]},
    {"label": "prepared first, child breaks", "detail": P(prepare_metadata=True), "children": ["INV1", {"class": "OSError", "text": "db gone"}]},
    {"label": "inventory child fails", "detail": P(), "children": [{"class": "RuntimeError", "text": "inventory ended FAILED"}]},
    {"label": "inventory nothing to do", "detail": P(), "children": [None]},
    {"label": "resumed terminal job without duplicate_check", "resume": "J0", "saved": {"config": {
        "source_channels": [{"id": 5001}], "destination_channel": {"id": 6001}, "source_mode": "VIDEO", "destination_mode": "VIDEO"}}},
    {"label": "resumed job with duplicate_check not an object", "resume": "J0", "saved": {"config": {
        "source_channels": [{"id": 5001}], "destination_channel": {"id": 6001}, "source_mode": "VIDEO", "destination_mode": "VIDEO", "duplicate_check": "yes"}}},
    {"label": "earlier children kept", "detail": P(prepare_metadata=True), "fresh": {"items": {}, "preparation_jobs": {"inventory": "OLD1", "metadata_assets": "OLD2"}}},
]


def build() -> str:
    data = {"entities": {str(k): setup.described(k) for k in setup.ENTITIES}, "cases": [run(c) for c in CASES]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_transfer_preparation_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
