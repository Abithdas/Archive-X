"""Record the vertical mover's and transfer job's state loaders and small rules (`media_manager/mm_vertical_mover.py`) for
`ax_telegram::transfer_rules`.

`crates/ax-telegram/tests/transfer_rules.rs` replays them.

    python tools/parity/gen_transfer_rules_vectors.py            # rewrite the cases
    python tools/parity/gen_transfer_rules_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import json
import sys
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "transfer_rules_cases.json"

from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

MISSING = "<missing>"


def attempt(fn):
    try:
        return {"ok": fn()}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        return {"error": [type(exc).__name__, str(exc)]}


def with_saved(saved, fn):
    keep = t.load_json
    t.load_json = lambda path, default: default if saved == MISSING else json.loads(json.dumps(saved))
    try:
        return attempt(fn)
    finally:
        t.load_json = keep


SAVED = [MISSING, {}, {"version": 9, "items": {"1": {}}, "source_title": "S"}, [], [1], "text", 5, None,
         {"config": {"job_id": "a"}}, {"config": {"job_id": 5}}, {"config": {"job_id": 5.0}}, {"config": "x"},
         {"config": {"job_id": ""}}, {"config": {"job_id": None}, "items": {"2": {}}}, {"source_channel_id": -100}]
JOB_IDS = [None, "", "a", "b", 5, "5", 5.0, 0]


def build() -> str:
    states = []
    for saved in SAVED:
        row = {"saved": saved}
        row["vertical"] = with_saved(saved, t.vertical_mobile_load_state)
        row["cleanup"] = with_saved(saved, t.channel_cleanup_state_load)
        row["transfer"] = [[job, resume, with_saved(saved, lambda: t.transfer_job_state_load(job, resume=resume))]
                           for job in JOB_IDS for resume in (False, True)]
        states.append(row)

    peer = lambda raw: SimpleNamespace(id=raw)  # noqa: E731
    mode_keys = []
    for mid in [5, "7", " 8 ", 9.9, True, "x", None, [1]]:
        mode_keys.append([mid, attempt(lambda: t.media_mode_key(-1001, -1002, mid, "FILE", "VIDEO"))])
    del peer

    keeps = [[s, t._keeps_source(s)] for s in [None, {}, [], "x", {"config": None}, {"config": {}}, {"config": {"delete_source": False}},
                                               {"config": {"delete_source": 0}}, {"config": {"delete_source": None}},
                                               {"config": {"delete_source": True}}, {"config": [False]}]]

    doc_ids = []
    for doc, media in [(None, None), ({"id": 5}, None), ({"id": 0}, None), ({"id": "0"}, None), ({"id": ""}, None), ({"id": None}, None),
                       ({"id": False}, None), ({"id": True}, None), ({"id": 0.0}, None), ({"id": 1.5}, None), ({"id": "abc"}, None),
                       (None, {"id": 9}), ({"id": 0}, {"id": 9}), ({}, {"id": 9}), (None, {}), ({"id": -3}, None)]:
        message = SimpleNamespace(document=None if doc is None else SimpleNamespace(**doc),
                                  media=SimpleNamespace(document=None if media is None else SimpleNamespace(**media)))
        doc_ids.append([doc, media, t._transfer_document_id(message)])

    dup_keys = []
    for docid, oshash in [("", ""), ("77", ""), ("", "0123456789abcdef"), ("77", " 0123456789ABCDEF "), ("77", "0123456789abcde"),
                          ("", "0123456789abcdeg"), ("", None), ("", 12345678901234567), ("", "İ123456789abcde"), ("1", "0" * 16)]:
        keep_sig, keep_doc = t._transfer_duplicate_signature, t._transfer_document_id
        t._transfer_duplicate_signature = lambda m: "SIG"
        t._transfer_document_id = lambda m, d=docid: d
        try:
            keys = t._transfer_duplicate_keys(object(), oshash)
        finally:
            t._transfer_duplicate_signature, t._transfer_document_id = keep_sig, keep_doc
        dup_keys.append([docid, oshash, [list(k) for k in keys]])

    q = lambda *entries: {"detail": json.dumps({"channel_queue": list(entries), "overall_not_in_library": 3})}  # noqa: E731
    rows = [None, {}, [], "text", {"detail": None}, {"detail": ""}, {"detail": "not json"}, {"detail": "[1]"}, {"detail": "5"},
            {"detail": {"channel_queue": []}}, {"detail": "{}"}, q(), q({"state": "COMPLETED"}), q({"state": "incomplete", "phases": {}}),
            q({"state": "COMPLETED"}, {"state": "RUNNING"}), q("x"), q({"state": "COMPLETED", "phases": {"a": "failed"}}),
            q({"state": "COMPLETED", "phases": {"a": "DONE", "b": None}}), q({"state": None}), q({"state": 5}),
            q({"state": "COMPLETED", "phases": ["FAILED"]}), {"detail": json.dumps({"channel_queue": "x"})},
            {"detail": json.dumps({"overall_not_in_library": "7"})}, {"detail": json.dumps({"overall_not_in_library": "x"})},
            {"detail": json.dumps({"overall_not_in_library": 2.9})}, {"detail": json.dumps({"overall_not_in_library": None})},
            {"detail": json.dumps({"channel_queue": [{"state": "COMPLETED", "phases": {"a": 0}}]})}, [1]]
    preparation = [[r, attempt(lambda: t._preparation_only_incomplete(r)), t._preparation_gap_note(r)] for r in rows]

    confirm = [[p, r, a, t.transfer_requires_cli_confirmation(preconfigured=p, can_resume=r, auto_confirm=a)]
               for p in (False, True) for r in (False, True) for a in (False, True)]

    groups = []
    for posted, size, paused, now in [([], 5, True, 0.0), ([1.0], 1, False, 1.0), ([1.0], 2, False, 1.0), ([1.0], 2, True, 1.0),
                                      ([1.0, 2.0], 2, False, 1.0), ([1.0], 0, False, 1.0), ([1.0], -5, False, 1.0), ([1.0], 3, False, 61.0),
                                      ([1.0], 3, False, 61.5), ([10.0, 0.0], 3, False, 70.5)]:
        pending = [SimpleNamespace(posted_at=p) for p in posted]
        groups.append([posted, size, paused, now, t.group_should_finish(pending, size, paused=paused, now=now)])

    sizes = [[d, t._delivery_batch_size(d)] for d in [None, {}, [], "x", {"delivery_batch_size": None}, {"delivery_batch_size": 1},
                                                      {"delivery_batch_size": 0}, {"delivery_batch_size": -4}, {"delivery_batch_size": 41},
                                                      {"delivery_batch_size": 40}, {"delivery_batch_size": " 7 "}, {"delivery_batch_size": "7.5"},
                                                      {"delivery_batch_size": 7.9}, {"delivery_batch_size": True}, {"delivery_batch_size": [3]},
                                                      {"delivery_batch_size": "1_0"}, {"delivery_batch_size": "x"},
                                                      {"delivery_batch_size": "99999999999999999999"}, {"delivery_batch_size": "-99999999999999999999"}, {"delivery_batch_size": False}]]

    data = {"states": states, "mode_keys": mode_keys, "keeps_source": keeps, "document_ids": doc_ids, "duplicate_keys": dup_keys,
            "preparation": preparation, "confirm": confirm, "groups": groups, "batch_sizes": sizes}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_transfer_rules_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
