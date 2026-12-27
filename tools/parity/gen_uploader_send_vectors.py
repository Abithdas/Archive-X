"""Record how the local uploader sends its planned videos (`engines/uploader.py`, `run` after the plan) for
`ax_telegram::uploader::send_planned_uploads`.

Each case plans a job as `gen_uploader_plan_vectors.py` does (a temporary folder, a small database, the fake Telegram), then lets
Python's `run` go on through its sends with stand-ins for the media steps (the stream-ready copy, size optimization, snapshots and
contact sheets), Telegram's send, publish and checks, the delivery's record, the video lock and the source's removal. What the job
does from the report that closes the plan is recorded in order: its reports, logs, saved states, activities and telemetry, each
stand-in's call, and Telegram's calls.

The cases marked `real` are the recorded scenarios of the migration plan (Phase 4 step 7): the send, the contact sheet's publish, the
delivery's check and the source's removal are Archive X's own, on the fake Telegram (only FFmpeg, the snapshots and the record stay
stood in), and the messages left in the channel and the files left in the folder are recorded too.

`crates/ax-telegram/tests/uploader_send.rs` replays them.

    python tools/parity/gen_uploader_send_vectors.py            # rewrite the cases
    python tools/parity/gen_uploader_send_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import contextlib
import copy
import dataclasses
import itertools
import json
import mimetypes
import sys
import tempfile
import time
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools" / "tests"))
sys.path.insert(0, str(ROOT / "tools" / "parity"))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "uploader_send_cases.json"

from fake_telegram import FakeTelegram  # noqa: E402
from gen_uploader_plan_vectors import DST, HD, MTIME_NS, TWO, WALL, WORLD, AsyncioInline, Channel, files_of, placed, signed, world  # noqa: E402
from gen_uploader_prepare_vectors import norm  # noqa: E402

from telegram_archive.core import resource_registry, size_optimizer, split_files, upload_limits, video_locks  # noqa: E402
from telegram_archive.engines import delivery_pipeline, preview_prefetch, telegram_sender, thumbnail_cache, transfer_progress, transfer_timing  # noqa: E402
from telegram_archive.engines import uploader as u  # noqa: E402
from telegram_archive.engines.telegram_sender import LocalVideoCoverError  # noqa: E402
from telegram_archive.jobs.context import JobCancelled, JobSkipped  # noqa: E402
from telegram_archive.metadata import fingerprint  # noqa: E402
from telegram_archive.operations import automation  # noqa: E402

SPLIT = {"group_id": "group-1", "logical_filename": "a.mp4", "total_size": 50, "mime_type": "video/mp4",
         "parts": [{"part_index": 1, "message_id": 701, "logical_filename": "a.mp4", "telegram_filename": "a.mp4.001", "size_bytes": 30},
                   {"part_index": 2, "message_id": 702, "logical_filename": "a.mp4", "telegram_filename": "a.mp4.002", "size_bytes": 20}]}

CASES = [
    {"label": "two videos sent and verified"},
    {"label": "sources kept by the setting", "cfg": {"delete_local_after_delivery": False}},
    {"label": "a source that cannot be deleted", "delete_fails": ["b.mp4"]},
    {"label": "progress shown, logged and completed", "files": [TWO[1]],
     "send": {"b.mp4": [{"progress": [[0, 20], [5, 20], [6, 20], [12, 20], [20, 20]], "status": [["Waiting 3 s", 3], ["Resuming", 0]]}]}},
    {"label": "progress of an empty file", "files": [TWO[1]], "send": {"b.mp4": [{"progress": [[0, 0], [0, 0]]}]}},
    {"label": "progress while a pause is asked", "files": [TWO[1]], "requested": "pause", "send": {"b.mp4": [{"progress": [[10, 20], [20, 20]]}]}},
    {"label": "progress while a cancel is asked", "files": [TWO[1]], "requested": "cancel", "send": {"b.mp4": [{"progress": [[10, 20]]}]}},
    {"label": "progress while a skip is asked", "files": [TWO[1]], "requested": "skip", "send": {"b.mp4": [{"progress": [[10, 20]]}]}},
    {"label": "a flood wait, then sent", "files": [TWO[1]], "send": {"b.mp4": [{"then": "flood"}, {}]}},
    {"label": "a cover that could not be made", "files": [TWO[1]], "send": {"b.mp4": [{"then": "cover:77"}]}},
    {"label": "a cover error before any video", "files": [TWO[1]], "send": {"b.mp4": [{"then": "cover:0"}]}},
    {"label": "a send that fails", "send": {"b.mp4": [{"then": "fail"}]}},
    {"label": "a send over the account's limit", "send": {"b.mp4": [{"then": "limit"}]}},
    {"label": "a send without a message id", "files": [TWO[1]], "send": {"b.mp4": [{"then": "zero"}]}},
    {"label": "a split delivery", "files": [TWO[0]], "send": {"a.mp4": [{"then": "split"}]}},
    {"label": "a split delivery without its contact sheet", "files": [TWO[0]], "send": {"a.mp4": [{"then": "split"}]}, "thumb_missing": True},
    {"label": "a split delivery that does not verify", "files": [TWO[0]], "send": {"a.mp4": [{"then": "split"}]}, "verify": {"a.mp4": [False, "part 2 is gone"]}},
    {"label": "a contact sheet that does not publish", "files": [TWO[1]], "publish": {"b.mp4": "fail"}},
    {"label": "a contact sheet without a message id", "files": [TWO[1]], "publish": {"b.mp4": "zero"}},
    {"label": "a delivery that does not verify", "verify": {"a.mp4": [False, "the cover is missing"]}},
    {"label": "a verification that fails", "files": [TWO[1]], "verify": {"b.mp4": "raise"}},
    {"label": "a delivery that cannot be recorded", "files": [TWO[1]], "commit_fail": True},
    {"label": "a cleanup that fails", "files": [TWO[1]], "cleanup_fail": True},
    {"label": "a stream-ready copy made", "files": [TWO[1]], "prepare": {"b.mp4": "remux"}},
    {"label": "no stream-ready copy", "files": [TWO[1]], "prepare": {"b.mp4": "none"}},
    {"label": "a stream-ready copy that fails", "files": [TWO[1]], "prepare": {"b.mp4": "fail"}},
    {"label": "snapshots reused", "files": [TWO[1]], "snapshot_ready": ["b.mp4"]},
    {"label": "snapshots that cannot be made", "files": [TWO[1]], "assets_fail": True},
    {"label": "a contact sheet missing on disk", "files": [TWO[1]], "no_sheet": True},
    {"label": "a caption built at send time", "files": [TWO[1]], "blank_caption": True},
    {"label": "a send checkpoint kept from an earlier try", "files": [TWO[1]],
     "state": {"pending_delivery": {"{folder}/b.mp4": {"stage": "send_started", "message_random_id": 77, "baseline_message_id": 33}}}},
    {"label": "a send checkpoint that does not read", "files": [TWO[1]],
     "state": {"pending_delivery": {"{folder}/b.mp4": {"stage": "send_started", "message_random_id": "x"}}}},
    {"label": "already delivered content", "files": [TWO[1]], "state": {"uploaded_hashes": ["B-OSHASH"]}},
    {"label": "already delivered content, kept", "files": [TWO[1]], "state": {"uploaded_hashes": ["b-oshash"]}, "cfg": {"delete_local_after_delivery": False}},
    {"label": "already delivered content not deleted", "files": [TWO[1]], "state": {"uploaded_hashes": ["b-oshash"]}, "delete_fails": ["b.mp4"]},
    {"label": "an oversized file skipped", "limit": 30, "cfg": {"oversized_file_policy": "skip"}},
    {"label": "an oversized file optimized", "limit": 30},
    {"label": "an oversized file whose optimization fails", "limit": 30, "optimize_fail": True},
    {"label": "an oversized file without FFmpeg", "limit": 30, "no_ffmpeg": True},
    {"label": "an oversized file split", "limit": 30, "cfg": {"oversized_file_policy": "split"}},
    {"label": "a file exactly at the limit", "limit": 20, "cfg": {"oversized_file_policy": "skip"}},
    {"label": "delivered content in another case", "files": [{"name": "C.mp4", "size": 20, "row": 13}], "state": {"uploaded_hashes": ["c-oshash"]}},
    {"label": "an optimization skipped by the user", "limit": 30, "optimize_fail": "skip"},
    {"label": "an optimization failing at length", "limit": 30, "optimize_fail": "x" * 700},
    {"label": "snapshots made beside an earlier one", "files": [TWO[1]], "snapshot_ready": ["b.mp4"], "other_snapshot": True},
    {"label": "a probe naming its container and rate", "files": [{**TWO[1], "probe": {**TWO[1]["probe"], "format_name": "mov,mp4", "fps": 25}}]},
    {"label": "a contact sheet checkpoint kept from an earlier try", "files": [TWO[1]],
     "state": {"pending_delivery": {"{folder}/b.mp4": {"stage": "send_started", "thumbnail_random_id": 99, "thumbnail_baseline_message_id": 12}}}},
    {"label": "a contact sheet publish cancelled", "files": [TWO[1]], "publish": {"b.mp4": "cancel"}},
    {"label": "a video the lock refuses", "files": [TWO[1]], "lock_fail": True},
    {"label": "a file skipped at its first checkpoint", "skip_at": 1},
    {"label": "a file skipped before its stream check", "skip_at": 2},
    {"label": "a file skipped after its snapshots", "files": [TWO[1]], "skip_at": 4},
    {"label": "a job cancelled at its first checkpoint", "cancel_at": 1},
    {"label": "a job cancelled within a send", "files": [TWO[1]], "cancel_at": 3},
    {"label": "a video losing readiness before sending", "lose": ["a.mp4"]},
    {"label": "a source gone before sending", "files": [TWO[1]], "vanish": ["b.mp4"]},
    {"label": "a saved pair verified and recorded", "files": [TWO[1]],
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5, "thumb_id": 6, "oshash": " B-Oshash ", "caption": "<i>b</i>", "media_id": 3}}}},
    {"label": "a saved pair kept by the setting", "files": [TWO[1]], "cfg": {"delete_local_after_delivery": False},
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5, "thumb_id": 6}}}},
    {"label": "a saved pair whose source stays", "files": [TWO[1]], "delete_fails": ["b.mp4"],
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5, "thumb_id": 6}}}},
    {"label": "a saved pair that does not verify", "files": [TWO[1]], "pair": {"b.mp4": [False, "the cover is missing"]},
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5, "thumb_id": 6}}}},
    {"label": "a saved pair that cannot be recorded", "files": [TWO[1]], "commit_fail": True,
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5, "thumb_id": 6}}}},
    {"label": "a saved pair whose cover repair fails", "files": [TWO[1]], "cover_fail": True,
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5, "thumb_id": 6}}}},
    {"label": "a saved pair without its contact sheet on disk", "files": [TWO[1]], "recover_sheet": "missing",
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5, "thumb_id": 6}}}},
    {"label": "a saved video given its contact sheet", "files": [TWO[1]], "messages": {"5": "video"},
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5, "oshash": "b-oshash", "thumbnail_source": "", "source_message_id": 9}}}},
    {"label": "a saved video, its sheet's request kept", "files": [TWO[1]], "messages": {"5": "video"},
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5, "thumbnail_random_id": 42, "thumbnail_baseline_message_id": 4, "thumbnail_source": "sheet"}}}},
    {"label": "a saved video kept by the setting", "files": [TWO[1]], "messages": {"5": "video"}, "cfg": {"delete_local_after_delivery": False},
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5}}}},
    {"label": "a saved video whose source stays", "files": [TWO[1]], "messages": {"5": "video"}, "delete_fails": ["b.mp4"],
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5}}}},
    {"label": "a saved video gone from Telegram", "files": [TWO[1]], "messages": {"5": "missing"},
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5, "stage": "video_sent", "message_random_id": 31}}}},
    {"label": "a saved message that is not a video, its send kept", "files": [TWO[1]], "messages": {"5": "other"},
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5, "stage": "send_started", "message_random_id": 31, "baseline_message_id": 2}}}},
    {"label": "a saved video whose pair does not verify", "files": [TWO[1]], "messages": {"5": "video"}, "pair": {"b.mp4": [False, "no cover"]},
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5}}}},
    {"label": "a saved video whose pair cannot be recorded", "files": [TWO[1]], "messages": {"5": "video"}, "commit_fail": True,
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5}}}},
    {"label": "a saved video whose sheet gets no id", "files": [TWO[1]], "messages": {"5": "video"}, "publish": {"b.mp4": "zero"},
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5}}}},
    {"label": "a saved video with an empty sheet", "files": [TWO[1]], "messages": {"5": "video"}, "recover_sheet": "empty",
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5}}}},
    {"label": "a saved video Telegram cannot be asked about", "files": [TWO[1]], "messages": {"5": "raise"},
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5}}}},
    {"label": "a saved video id that does not read", "files": [TWO[1]], "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": "five"}}}},
    {"label": "a saved video id of 0", "files": [TWO[1]], "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": "0"}}}},
    {"label": "a saved delivery that is not a dict", "files": [TWO[1]], "state": {"pending_delivery": {"{folder}/b.mp4": [1]}}},
    {"label": "a saved split delivery recovered", "files": [TWO[0]],
     "state": {"pending_delivery": {"{folder}/a.mp4": {"video_id": 701, "thumb_id": 803, "split_delivery": SPLIT, "oshash": "a-oshash", "caption": ""}}}},
    {"label": "a saved split delivery kept by the setting", "files": [TWO[0]], "cfg": {"delete_local_after_delivery": False},
     "state": {"pending_delivery": {"{folder}/a.mp4": {"video_id": 701, "thumb_id": 803, "split_delivery": SPLIT}}}},
    {"label": "a saved split delivery whose source stays", "files": [TWO[0]], "delete_fails": ["a.mp4"],
     "state": {"pending_delivery": {"{folder}/a.mp4": {"video_id": 701, "thumb_id": 803, "split_delivery": SPLIT}}}},
    {"label": "a saved split delivery given its contact sheet", "files": [TWO[0]], "messages": {"803": "missing"},
     "state": {"pending_delivery": {"{folder}/a.mp4": {"video_id": 701, "thumb_id": 803, "split_delivery": SPLIT}}}},
    {"label": "a saved split delivery whose sheet comes first", "files": [TWO[0]],
     "state": {"pending_delivery": {"{folder}/a.mp4": {"video_id": 701, "thumb_id": 600, "split_delivery": SPLIT}}}},
    {"label": "a saved split delivery whose sheet stays missing", "files": [TWO[0]], "messages": {"803": "missing", "801": "missing"},
     "state": {"pending_delivery": {"{folder}/a.mp4": {"video_id": 701, "thumb_id": 803, "split_delivery": SPLIT}}}},
    {"label": "a saved split delivery that is broken", "files": [TWO[0]], "verify": {"a.mp4": [False, "Part 2 has the wrong size"]},
     "state": {"pending_delivery": {"{folder}/a.mp4": {"video_id": 701, "thumb_id": 803, "split_delivery": SPLIT}}}},
    {"label": "a saved split delivery not checked yet", "files": [TWO[0]], "verify": {"a.mp4": [False, "Could not verify split volumes: timeout"]},
     "state": {"pending_delivery": {"{folder}/a.mp4": {"video_id": 701, "thumb_id": 803, "split_delivery": SPLIT}}}},
    {"label": "a saved split delivery whose first volume is gone", "files": [TWO[0]], "messages": {"701": "missing"},
     "state": {"pending_delivery": {"{folder}/a.mp4": {"video_id": 701, "thumb_id": 803, "split_delivery": SPLIT}}}},
    {"label": "a saved split delivery that cannot be recorded", "files": [TWO[0]], "commit_fail": True,
     "state": {"pending_delivery": {"{folder}/a.mp4": {"video_id": 701, "thumb_id": 803, "split_delivery": SPLIT}}}},
    {"label": "a saved split record that is not a dict", "files": [TWO[1]],
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5, "thumb_id": 6, "split_delivery": "parts"}}}},
    {"label": "a saved split delivery whose sheet ties its last volume", "files": [TWO[0]],
     "state": {"pending_delivery": {"{folder}/a.mp4": {"video_id": 701, "thumb_id": 702, "split_delivery": SPLIT}}}},
    {"label": "a saved split delivery with a padded hash", "files": [TWO[0]],
     "state": {"pending_delivery": {"{folder}/a.mp4": {"video_id": 701, "thumb_id": 803, "split_delivery": SPLIT, "oshash": " A-Oshash "}}}},
    {"label": "a saved pair whose sheet is message 1", "files": [TWO[1]],
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5, "thumb_id": 1}}}},
    {"label": "a saved video without its contact sheet on disk", "files": [TWO[1]], "messages": {"5": "video"}, "recover_sheet": "missing",
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5}}}},
    {"label": "a saved pair of a video without details", "files": [{**TWO[1], "probe": {}}],
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5, "thumb_id": 6}}}},
    {"label": "a saved pair's own caption", "files": [TWO[1]], "blank_caption": True,
     "state": {"pending_delivery": {"{folder}/b.mp4": {"video_id": 5, "thumb_id": 6, "caption": "<i>b</i>"}}}},
    {"label": "scenario: uploads checked and their sources deleted", "real": True},
    {"label": "scenario: uploads checked, their sources kept by the setting", "real": True, "cfg": {"delete_local_after_delivery": False}},
    {"label": "scenario: an upload whose cover Telegram drops, repaired", "real": True, "files": [TWO[1]],
     "faults": [{"method": "send_media", "call": 1, "error": "uncovered"}]},
    {"label": "scenario: an upload whose cover stays lost, its source kept", "real": True, "files": [TWO[1]],
     "faults": [{"method": "send_media", "call": 1, "error": "uncovered"}, {"method": "edit_media", "call": 1, "error": "unpersisted"}]},
    {"label": "scenario: a flood wait in the middle of a batch", "real": True,
     "faults": [{"method": "send_media", "call": 3, "error": "flood_wait", "seconds": 5}]},
    {"label": "scenario: a send whose answer is lost, found again", "real": True, "files": [TWO[1]],
     "faults": [{"method": "send_media", "call": 1, "error": "lost"}]},
    {"label": "six failures summed up", "files": [{"name": f"f{i}.mp4", "size": 10 + i, "row": 20 + i} for i in range(6)],
     "send": {f"f{i}.mp4": [{"then": "fail"}] for i in range(6)}},
]


class Flood(Exception):
    """A flood wait as Telethon raises it."""

    seconds = 5


class Limit(upload_limits.UploadLimitExceeded):
    """The account's limit refusing a file (its text as given)."""

    def __init__(self, text):
        RuntimeError.__init__(self, text)


async def run_case(case: dict) -> dict:
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        events, checks = [], []
        db = world(folder, case, events, checks)
        by_name = {Path(f["name"]).name: f for f in files_of(case)}
        for name in case.get("snapshot_ready", []):
            snap = folder / "snaps" / f"{Path(name).stem}.jpg"
            snap.parent.mkdir(exist_ok=True)
            snap.write_bytes(b"snap")
        state = placed(case.get("state", {}), folder)
        cfg = placed({"folder": str(folder), **case.get("cfg", {})}, folder)
        job = {"detail": json.dumps(cfg), "destination_channel": str(DST)}
        fake = FakeTelegram({**WORLD, "faults": case.get("faults", [])})
        real_entity, real_messages = fake.get_entity, fake.get_messages
        phase = {"sending": False, "checkpoints": 0, "random": 5000, "uuid": 0, "sent": 0, "published": 0}
        sends = {k: list(v) for k, v in case.get("send", {}).items()}

        def note(entry):
            (events if phase["sending"] else checks).append(entry)

        async def get_entity(entity):
            found = await real_entity(entity)
            return Channel(id=found.id, title=found.title, _archive_x_peer=found._archive_x_peer)

        async def get_messages(entity, limit=None, *, ids=None, offset_id=0):
            if ids is None:
                return await real_messages(entity, limit, offset_id=offset_id)
            events.append(["get_message", ids])
            kind = case.get("messages", {}).get(str(ids), "missing" if case.get("thumb_missing") else "other")
            if kind == "raise":
                raise ConnectionError("Telegram is unreachable")
            if kind == "missing":
                return None
            return SimpleNamespace(id=ids, video=True) if kind == "video" else SimpleNamespace(id=ids, document=None)

        fake.get_entity = get_entity
        if not case.get("real"):
            fake.get_messages = get_messages

        def report(**kw):
            progress = kw.get("progress")
            if isinstance(progress, (int, float)) and not isinstance(progress, bool):
                progress = float(progress)
            events.append(["report", {"completed": kw["completed"], "total": kw["total"], "current_item": kw.get("current_item", ""),
                                      "operation": kw["operation"], "progress": progress, "force": kw.get("force", False)}])
            if db.planned and not phase["sending"]:
                phase["sending"] = True
                events.clear()
                for name in case.get("vanish", []):
                    (folder / name).unlink()

        async def blocking(fn, *args, **kw):
            return fn(*args, **kw)

        async def cancellable(fn, timeout=None, activity=False):
            return await fn()

        async def checkpoint():
            phase["checkpoints"] += 1
            events.append(["checkpoint", phase["checkpoints"]])
            if case.get("skip_at") == phase["checkpoints"]:
                raise JobSkipped("skipped by the user")
            if case.get("cancel_at") == phase["checkpoints"]:
                raise JobCancelled("cancelled by the user")

        def activity(message, **kw):
            entry = {"message": message, **{k: kw[k] for k in ("operation", "current_item", "event", "details")}}
            if "level" in kw:
                entry["level"] = kw["level"]
            events.append(["activity", entry])

        asked = case.get("requested")
        db.set_job_transfer_telemetry = lambda job_id, values, min_interval=1.0: events.append(["telemetry", [values, min_interval]])
        ctx = SimpleNamespace(
            db=db, job_id="job-1", job=job, telegram=SimpleNamespace(client=fake), report=report, blocking=blocking, cancellable=cancellable,
            checkpoint=checkpoint, activity=activity,
            cancel_requested=lambda: asked == "cancel", pause_requested=lambda: asked == "pause", skip_requested=lambda: asked == "skip",
            load_state=lambda default=None: state if state else copy.deepcopy(default),
            save_state=lambda s: events.append(["save_state", sorted_sets(copy.deepcopy(s))]),
        )
        clock = {"t": 0.0}

        def monotonic():
            clock["t"] += 1.0
            return clock["t"]

        def probe(ffprobe, path):
            note(["probe", [ffprobe, str(path)]])
            spec = by_name.get(Path(path).name) or by_name[Path(path).name.replace("-small", "")]   # an optimized copy probes as its source
            return dict(spec.get("probe", HD))

        def oshash_file(path):
            note(["oshash_file", str(path)])
            return f"{Path(path).stem}-oshash"

        def quality(frames):
            checks.append(["frame_quality", str(frames)])
            lost = Path(frames).name in case.get("lose", []) and any(e[0] == "save_state" and e[1].get("metadata_assets_media_ids") is not None
                                                                     for e in checks + events)
            return {"ready": False} if lost else {"ready": True, "frame_count": 36, "corrupt_frames": []}

        async def caption(db_, video, meta, *, oshash_value=None, media_id=None):
            note(["build_caption", [str(video), meta, oshash_value, media_id]])
            return "" if case.get("blank_caption") else f"<b>{Path(video).stem}</b>"

        async def wait(ctx_, child_id, **kw):
            return {"status": "COMPLETED", "detail": "{}"}

        async def policy(client):
            got = await real_policy(client)
            phase["policy"] = dataclasses.replace(got, safe_limit_bytes=case["limit"]) if "limit" in case else got
            return phase["policy"]

        async def planned_policy(client):
            return phase["policy"]   # the real send reads the plan's policy, as the Rust test seeds it

        bits = itertools.count(1001)
        sender_sleeps, sender_floods = [], []

        async def sender_sleep(seconds, *args, **kwargs):
            sender_sleeps.append(float(seconds))   # the sender's own waits (the job's go through `u.asyncio`, an event each)

        class Timer:
            def flood(self, seconds):
                sender_floods.append(int(seconds))

            def reuse(self, ok):
                pass

        def save_state(s):
            note(["save_state", sorted_sets(copy.deepcopy(s))])

        async def prepare_video(ctx_, src, ffmpeg, ffprobe, index, total, work_dir=None):
            events.append(["prepare_video", [str(src), ffmpeg, ffprobe, index, total, str(work_dir)]])
            how = case.get("prepare", {}).get(Path(src).name)
            if how == "none":
                return None
            if how == "fail":
                raise RuntimeError("ffmpeg could not remux")
            if how == "remux":
                Path(work_dir).mkdir(parents=True, exist_ok=True)
                out = Path(work_dir) / Path(src).name
                out.write_bytes(b"r" * 40)
                return out
            return Path(src)

        def snapshot_path(video):
            return folder / "snaps" / f"{Path(video).stem}.jpg"

        async def assets(db_, video, *, source_oshash=None, video_meta=None, ctx=None, display_filename=None):
            events.append(["assets", [str(video), source_oshash, video_meta, display_filename]])
            if case.get("assets_fail"):
                raise RuntimeError("frames could not be read")
            stem = Path(video).stem
            where = folder / ("snaps" if display_filename is None else "delivery")
            where.mkdir(exist_ok=True)
            rep = (where / f"{stem}-other.jpg" if case.get("other_snapshot") else snapshot_path(video)) if display_filename is None else where / f"{stem}-rep.jpg"
            sheet = where / f"{stem}-sheet.jpg"
            rep.write_bytes(b"rep")
            recovering = display_filename is None and str(video) in state.get("pending_delivery", {})
            if case.get("recover_sheet") == "empty" and recovering:
                sheet.write_bytes(b"")
            elif not ((case.get("no_sheet") and display_filename is not None) or (case.get("recover_sheet") == "missing" and recovering)):
                sheet.write_bytes(b"sheet")
            return rep, sheet

        async def send_video(client, destination, path, sheet, *, caption, video_meta, file_name, progress_callback, status_callback,
                             split_upload, message_random_id, baseline_message_id):
            name = Path(path).name
            events.append(["send_video", {"path": str(path), "sheet": str(sheet), "caption": caption, "meta": video_meta, "file_name": file_name,
                                          "split_upload": split_upload, "message_random_id": message_random_id,
                                          "baseline_message_id": baseline_message_id}])
            steps = sends.get(name) or [{}]
            step = steps.pop(0) if len(steps) > 1 else steps[0]
            size = Path(path).stat().st_size
            for sent, total in step.get("progress", [[0, size], [size, size]]):
                progress_callback(sent, total)
            for message, wait_s in step.get("status", []):
                status_callback(message, wait_s)
            then = step.get("then", "ok")
            phase["sent"] += 1
            if then == "flood":
                raise Flood("A wait of 5 seconds is required")
            if then.startswith("cover:"):
                raise LocalVideoCoverError("the cover could not be attached", message_id=int(then[6:]))
            if then == "fail":
                raise RuntimeError("Telegram refused the upload")
            if then == "limit":
                raise Limit(f"{name} is larger than this account may upload")
            if then == "zero":
                return SimpleNamespace(id=0)
            primary = SimpleNamespace(id=700 + phase["sent"])
            if then == "split":
                parts = tuple(split_files.UploadedSplitPart(**p) for p in SPLIT["parts"])
                return split_files.SplitDeliveryResult(primary_message=primary, parts=parts, group_id=SPLIT["group_id"],
                                                       logical_filename=SPLIT["logical_filename"], total_size=SPLIT["total_size"],
                                                       mime_type=SPLIT["mime_type"])
            return primary

        async def sleep(seconds):
            events.append(["sleep", seconds])

        async def publish(client, destination, path, *, file_name=None, message_random_id=None, baseline_message_id=None, progress_callback=None):
            events.append(["publish", [str(path), file_name, message_random_id, baseline_message_id]])
            how = case.get("publish", {}).get(Path(str(file_name)).stem + ".mp4")
            if how == "fail":
                raise ConnectionError("the connection dropped")
            if how == "cancel":
                raise JobCancelled("cancelled by the user")
            phase["published"] += 1
            return SimpleNamespace(id=0 if how == "zero" else 800 + phase["published"])

        def verified(name):
            got = case.get("verify", {}).get(name, [True, "verified"])
            if got == "raise":
                raise TimeoutError("Telegram did not answer")
            return tuple(got)

        async def verify(client, destination, video_id, thumb_id, *, expected_name):
            events.append(["verify_delivery", [video_id, thumb_id, expected_name]])
            return verified(expected_name)

        async def verify_pair(client, destination, video_id, thumb_id, *, expected_video_name, require_native_video=False):
            events.append(["verify_pair", [video_id, thumb_id, expected_video_name, require_native_video]])
            return tuple(case.get("pair", {}).get(expected_video_name, [True, "verified"]))

        async def ensure_cover(client, destination, message_id, cover_bytes):
            events.append(["ensure_cover", [message_id, len(cover_bytes)]])
            if case.get("cover_fail"):
                raise RuntimeError("the cover could not be repaired")

        def finalize(db_, group_id, *, status):
            events.append(["finalize_split_group", [group_id, status]])

        async def verify_split(client, destination, split):
            events.append(["verify_split", split])
            return verified(split["logical_filename"])

        async def commit(ctx_, *, destination, destination_channel, source_path, upload_path, prepared_media_id, source_message_id, source_oshash,
                         video_id, thumb_id, video_meta, caption, manifest_entry, representative_path=None, destination_message=None,
                         split_delivery=None):
            events.append(["commit", {"destination": destination.id, "destination_channel": destination_channel, "source_path": str(source_path),
                                      "upload_path": str(upload_path) if upload_path is not None else None, "prepared_media_id": prepared_media_id, "source_message_id": source_message_id,
                                      "source_oshash": source_oshash, "video_id": video_id, "thumb_id": thumb_id, "video_meta": video_meta,
                                      "caption": caption, "manifest_entry": manifest_entry, "representative_path": str(representative_path) if representative_path is not None else None,
                                      "destination_message": destination_message.id if destination_message is not None else None, "split_delivery": split_delivery}])
            if case.get("commit_fail"):
                raise KeyError("media_id")
            return {"delivery": {"id": 1}}

        async def delete(video, log=None):
            events.append(["delete", str(video)])
            return Path(video).name not in case.get("delete_fails", [])

        @contextlib.asynccontextmanager
        async def lock(*, identity_key="", file_path=None):
            events.append(["lock", [identity_key, str(file_path)]])
            if case.get("lock_fail"):
                raise RuntimeError("another lane holds this video")
            try:
                yield
            finally:
                events.append(["unlock", str(file_path)])

        async def optimize(ffmpeg, src, out_dir, limit, probe_fn, ffprobe=None, report=None):
            events.append(["optimize", [ffmpeg, str(src), str(out_dir), limit, ffprobe]])
            await report(f"Compressing {Path(src).name}")
            if case.get("optimize_fail") == "skip":
                raise JobSkipped("skipped by the user")
            if case.get("optimize_fail"):
                raise RuntimeError("" if case["optimize_fail"] is True else case["optimize_fail"])
            Path(out_dir).mkdir(parents=True, exist_ok=True)
            out = Path(out_dir) / f"{Path(src).stem}-small.mp4"
            out.write_bytes(b"s" * 9)
            return out, {"encoder": "libx264", "attempts": 2}

        def cleanup(video):
            events.append(["cleanup_artifacts", str(video)])
            if case.get("cleanup_fail"):
                raise PermissionError("the sheet is in use")
            return True

        def cleanup_generated(db_, video):
            events.append(["cleanup_snapshots", str(video)])
            return True

        def randbits(n):
            phase["random"] += 1
            return phase["random"]

        def uuid4():
            phase["uuid"] += 1
            return SimpleNamespace(hex=f"{phase['uuid']:012x}" + "0" * 20)

        real_policy = u.get_upload_policy
        tools = (None, None) if case.get("no_ffmpeg") else ("/usr/bin/ffmpeg", "/usr/bin/ffprobe")
        inline = AsyncioInline()
        inline.sleep = sleep
        fake_time = SimpleNamespace(monotonic=monotonic, time=lambda: WALL)
        patches = [(u, "probe", probe), (fingerprint, "oshash_file", oshash_file), (u, "display_rotation", lambda path: 0),
                   (u, "time", fake_time), (transfer_progress, "time", fake_time), (u, "asyncio", inline),
                   (u, "ffmpeg_tools", lambda: tools), (u, "validate_local_upload_folder", lambda db_, path: None),
                   (preview_prefetch, "frame_quality_sync", quality),
                   (thumbnail_cache, "local_playback_snapshot_frames_path", lambda p: Path(p).parent / "frames" / Path(p).name),
                   (resource_registry, "ensure_resource_tables", lambda _db: None),
                   (u, "build_local_upload_caption", caption), (automation, "_wait_for_orchestrated_child", wait),
                   (u, "get_upload_policy", policy), (u, "prepare_video_async", prepare_video),
                   (thumbnail_cache, "local_playback_snapshot_path", snapshot_path),
                   (thumbnail_cache, "cleanup_local_delivery_artifacts", cleanup),
                   (thumbnail_cache, "cleanup_local_generated_snapshot_set", cleanup_generated),
                   (delivery_pipeline, "prepare_local_delivery_assets", assets), (delivery_pipeline, "send_local_video", send_video),
                   (delivery_pipeline, "publish_snapshot", publish), (delivery_pipeline, "verify_delivery", verify),
                   (delivery_pipeline, "verify_split_delivery", verify_split), (u, "_commit_verified_local_delivery", commit),
                   (u, "_delete_verified_source_file", delete), (video_locks, "video_operation_lock", lock),
                   (size_optimizer, "optimize_for_limit", optimize),
                   (u, "verify_destination_pair", verify_pair), (telegram_sender, "ensure_local_video_cover", ensure_cover),
                   (split_files, "finalize_split_group", finalize),
                   (u, "secrets", SimpleNamespace(randbits=randbits)), (u, "uuid", SimpleNamespace(uuid4=uuid4))]
        ctx.save_state = save_state
        if case.get("real"):
            kept = {(delivery_pipeline, "send_local_video"), (delivery_pipeline, "publish_snapshot"), (delivery_pipeline, "verify_delivery"),
                    (u, "_delete_verified_source_file")}
            patches = [x for x in patches if (x[0], x[1]) not in kept] + [
                (delivery_pipeline, "get_upload_policy", planned_policy),
                (upload_limits, "get_upload_policy", planned_policy), (telegram_sender.secrets, "randbits", lambda n: next(bits)),
                (transfer_timing, "TIMER", Timer()), (time, "monotonic", lambda: 100.0), (asyncio, "sleep", sender_sleep), (mimetypes, "guess_type", mimetypes.MimeTypes().guess_type)]
            telegram_sender._UPLOAD_LEDGER.clear()
            telegram_sender.CoverReuse.reset()
        saved = [(m, n, getattr(m, n)) for m, n, _ in patches]
        for m, n, f in patches:
            setattr(m, n, f)
        try:
            await u.run(ctx)
            result = {"ok": True}
        except Exception as exc:  # noqa: BLE001 - the error is what is recorded
            result = {"error": type(exc).__name__, "text": str(exc)}
        finally:
            for m, n, f in saved:
                setattr(m, n, f)
        out = {**case, "given_state": case.get("state", {}), "result": result, "events": events, "calls": dict(sorted(fake.calls.items()))}
        if case.get("real"):
            out["left"] = [[k, v.get("document"), v.get("cover"), v.get("text", "")] for k, v in sorted(fake.channels[DST]["messages"].items())]
            out["files_left"] = sorted(name for name in by_name if (folder / name).exists())
            out["sender_sleeps"] = sender_sleeps
            out["sender_floods"] = [len(sender_floods), float(sum(sender_floods))]   # the transfer timer's count and seconds
        out.pop("state", None)
        return signed(norm(out, folder))


def sorted_sets(state: dict) -> dict:
    """`list(a_set)` in a saved state is in the set's own order: written sorted (Rust writes it so)."""
    for k in ("uploaded", "skipped_upload_limit"):
        if isinstance(state.get(k), list):
            state[k] = sorted(state[k], key=str)
    return state


async def record() -> dict:
    return {"world": WORLD, "hd": HD, "wall": WALL, "mtime": MTIME_NS, "two": TWO, "split": SPLIT, "sends": [await run_case(case) for case in CASES]}


def main() -> int:
    text = json.dumps(asyncio.run(record()), sort_keys=True, indent=1, ensure_ascii=False) + "\n"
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
    with contextlib.suppress(KeyboardInterrupt):
        sys.exit(main())
