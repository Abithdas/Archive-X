"""Record how the local uploader plans its job (`engines/uploader.py`, `run` up to the first send) for
`ax_telegram::uploader::plan_local_upload`.

Each case runs Python's `run` against a temporary folder, a small database (staged videos an earlier run prepared, Content
Automation's paths), the fake Telegram and stand-ins for the probes, and stops it at the report that opens the sends. The job's
reports, logs, saved states and activities, the preparation job's calls and Telegram's calls are recorded in order; the probes and
readiness checks (Python runs them several at once) apart and sorted; the plan itself is read from `run`'s variables.

`crates/ax-telegram/tests/uploader_plan.rs` replays them.

    python tools/parity/gen_uploader_plan_vectors.py            # rewrite the cases
    python tools/parity/gen_uploader_plan_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import contextlib
import copy
import json
import os
import re
import sqlite3
import sys
import tempfile
import threading
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools" / "tests"))
sys.path.insert(0, str(ROOT / "tools" / "parity"))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "uploader_plan_cases.json"

from fake_telegram import FakeTelegram  # noqa: E402
from gen_uploader_prepare_vectors import SCHEMA, norm  # noqa: E402

from telegram_archive.core import resource_registry  # noqa: E402
from telegram_archive.engines import preview_prefetch, thumbnail_cache  # noqa: E402
from telegram_archive.engines import uploader as u  # noqa: E402
from telegram_archive.metadata import fingerprint  # noqa: E402
from telegram_archive.operations import automation  # noqa: E402

DST = -1001000000010
MTIME_NS = 1_700_000_000_000_000_000
WALL = 1_700_000_500.0   # "now": the files were last changed 500 s before
HD = {"width": 1920, "height": 1080, "duration": 600.0, "video_codec": "h264"}
SD = {"width": 640, "height": 480, "duration": 90.0, "video_codec": "h264"}
TALL = {"width": 1080, "height": 1920, "duration": 30.0, "video_codec": "h264"}
WORLD = {"me": {"id": 1, "premium": False}, "channels": [{"id": DST, "title": "Library", "messages": []}]}
TWO = [{"name": "a.mp4", "size": 50, "row": 11}, {"name": "b.mp4", "size": 20, "row": 12, "probe": SD}]

CASES = [
    {"label": "two prepared videos, smallest first"},
    {"label": "no destination", "job": {"destination_channel": ""}},
    {"label": "a destination that is not a number", "job": {"destination_channel": "lib"}},
    {"label": "an unknown destination", "job": {"destination_channel": "-1001000000099"}},
    {"label": "no folder", "cfg": {"folder": "{folder}/missing"}},
    {"label": "a folder that is a file", "cfg": {"folder": "{folder}/a.mp4"}},
    {"label": "several skipped by size left", "state": {"skipped_upload_limit": ["{folder}/zz.mp4", "{folder}/a.mp4", "{folder}/mm.mp4", "{folder}/yy.mp4"]}},
    {"label": "a folder Content Automation uses", "blocked": "Local Upload folder overlaps Content Automation storage"},
    {"label": "a detail that does not read", "detail": "not json"},
    {"label": "a detail that is a list", "detail": "[1]"},
    {"label": "an unknown resolution", "cfg": {"resolution_filter": "900"}},
    {"label": "a duration that is not a number", "cfg": {"max_duration_minutes": "long"}},
    {"label": "an unknown oversized policy", "cfg": {"oversized_file_policy": "shrink"}},
    {"label": "an empty folder", "files": []},
    {"label": "subfolders included", "files": [*TWO, {"name": "sub/c.mp4", "size": 30, "row": 13}], "cfg": {"include_subfolders": True}},
    {"label": "subfolders left out", "files": [*TWO, {"name": "sub/c.mp4", "size": 30, "row": 13}]},
    {"label": "Content Automation's video left out", "owned": ["a.mp4"]},
    {"label": "already verified", "state": {"uploaded": ["{folder}/a.mp4", 5]}},
    {"label": "skipped by size and kept skipped", "cfg": {"oversized_file_policy": "skip"}, "state": {"skipped_upload_limit": ["{folder}/a.mp4", "{folder}/zz.mp4"]}},
    {"label": "skipped by size, now optimized", "state": {"skipped_upload_limit": ["{folder}/a.mp4", "{folder}/zz.mp4"]}},
    {"label": "split from an older setting", "cfg": {"split_upload": True}},
    {"label": "an explicit split", "cfg": {"oversized_file_policy": " Split "}},
    {"label": "kept after delivery off", "cfg": {"delete_local_after_delivery": False}},
    {"label": "earlier progress kept", "state": {"uploaded_hashes": [" ABC ", "", None, "def"], "failed": {"{folder}/old.mp4": None, "x": 5},
                                                   "pending_delivery": {"k": {"v": 1}}, "manifest_summary": {"resolution_filter": 1, "keep": 2},
                                                   "resolution_filter_summary": {"x": 1}}},
    {"label": "a file still being copied", "files": [TWO[0], {**TWO[1], "busy": True}]},
    {"label": "six files still being copied", "files": [{"name": f"c{i}.mp4", "size": 10 + i, "busy": True} for i in range(6)]},
    {"label": "a resolution filter", "cfg": {"resolution_filter": "1080"}},
    {"label": "a resolution filter keeping none", "cfg": {"resolution_filter": "2160P"}},
    {"label": "a resolution filter on unknown sizes", "cfg": {"resolution_filter": "480p"}, "files": [TWO[1], {"name": "c.mp4", "size": 7, "row": 13, "probe": {"duration": 5.0}}]},
    {"label": "vertical videos only", "cfg": {"orientation": "vertical"}, "files": [TWO[0], {"name": "t.mp4", "size": 9, "row": 13, "probe": TALL}]},
    {"label": "turned videos", "cfg": {"orientation": "VERTICAL"}, "files": [{**TWO[0], "rotation": 90}, {"name": "t.mp4", "size": 9, "row": 13, "probe": TALL, "rotation": 270}]},
    {"label": "horizontal videos, one unknown", "cfg": {"orientation": "horizontal"}, "files": [TWO[0], {"name": "c.mp4", "size": 7, "row": 13, "probe": {}}]},
    {"label": "vertical keeping none", "cfg": {"orientation": "VERTICAL"}},
    {"label": "an orientation not known", "cfg": {"orientation": "diagonal"}},
    {"label": "under ten minutes", "cfg": {"max_duration_minutes": 10}},
    {"label": "under a minute keeping none", "cfg": {"max_duration_minutes": "1"}},
    {"label": "under 2.5 minutes, one without a duration", "cfg": {"max_duration_minutes": 2.5}, "files": [TWO[1], {"name": "c.mp4", "size": 7, "row": 13, "probe": {"width": 640, "height": 480}}]},
    {"label": "a duration limit of 0", "cfg": {"max_duration_minutes": 0}},
    {"label": "a duration limit given as true", "cfg": {"max_duration_minutes": True}},
    {"label": "every filter", "cfg": {"resolution_filter": "480P", "orientation": "HORIZONTAL", "max_duration_minutes": 5}},
    {"label": "handed to a preparation job", "files": [{**TWO[0], "row_match": False}, {**TWO[1], "row_match": False}],
     "child_videos": [{"name": "a.mp4", "media_id": 11, "message_id": 501}, {"name": "b.mp4", "media_id": 12, "message_id": 502}]},
    {"label": "a video the preparation job missed", "files": [{**TWO[0], "row_match": False}, TWO[1]], "child_detail": "{}"},
    {"label": "a video losing readiness before sending", "files": TWO, "lose": ["a.mp4"]},
    {"label": "a staging id that does not read", "files": [{**TWO[0], "row_match": False}], "child_videos": [{"name": "a.mp4", "media_id": 11}],
     "manifest_media": {"a.mp4": "eleven"}},
    {"label": "a file the probe cannot read", "files": [{**TWO[0], "probe": "fail"}, TWO[1]]},
    {"label": "a premium account", "me": {"id": 1, "premium": True}},
    {"label": "an earlier manifest that is not a dict", "state": {"file_manifest": 7}},
    {"label": "a thousand-scale count", "files": [{"name": f"w{i:04d}.mp4", "size": 3, "row": 100 + i} for i in range(1001)], "brief": True},
]


class Stop(Exception):
    """Raised at the report that opens the sends: the plan is complete."""


class Channel(SimpleNamespace):
    """What Telethon's `get_entity` answers for a channel (`canonical_peer_id` reads the class name)."""


class Db:
    def __init__(self, conn, case, events, checks):
        self.conn, self.case, self.events, self.checks = conn, case, events, checks
        self.lock = threading.RLock()
        self.planned = False

    @contextlib.contextmanager
    def reading_unfiltered(self):
        with self.lock:
            yield self.conn

    def log(self, message, level="INFO", event=None, job_id=None, details=None):
        if message.startswith("Local Upload preparation is incomplete"):   # the readiness check's own log
            self.checks.append(["log", [message, level]])
            return
        self.events.append(["log", [message, level, event or "", details]])
        if re.match(r"Upload Local Files: \d+ local videos to upload from ", message):
            self.planned = True

    def get_job(self, job_id):
        self.events.append(["get_job", job_id])
        return None

    def create_job(self, job_type, source, channel, flag, detail="", priority=0, max_retries=0):
        self.events.append(["create_job", [job_type, source, channel, json.loads(detail), priority, max_retries]])
        return "child-new"


def files_of(case):
    return case.get("files", TWO)


def world(folder: Path, case: dict, events: list, checks: list) -> Db:
    conn = sqlite3.connect(":memory:", check_same_thread=False)
    conn.row_factory = sqlite3.Row
    conn.executescript(SCHEMA)
    conn.execute("CREATE TABLE automation_items(id INTEGER PRIMARY KEY, local_path TEXT)")
    for name in case.get("owned", []):
        conn.execute("INSERT INTO automation_items(local_path) VALUES(?)", (str(folder / name),))
    (folder / "sub").mkdir()
    for spec in files_of(case):
        video = folder / spec["name"]
        video.write_bytes(b"v" * spec["size"])
        at = int(WALL * 1e9) - 1_000_000_000 if spec.get("busy") else MTIME_NS
        os.utime(video, ns=(at, at))
        if spec.get("row"):
            oshash = f"{video.stem}-oshash"
            message_id = u._local_message_id(oshash) if spec.get("row_match", True) else 999
            conn.execute("INSERT INTO media VALUES(?,'local_upload',?,?,?)", (spec["row"], message_id, video.name, spec["size"]))
            conn.execute("INSERT INTO resource_state VALUES(?,'COMPLETE','READY')", (spec["row"],))
            rep = folder / f"rep-{spec['row']}.jpg"
            rep.write_bytes(b"rrr")
            conn.execute("INSERT INTO asset_registry(media_id,asset_type,state,path,updated_at) VALUES(?,'PLAYBACK_REPRESENTATIVE','READY',?,'2026-01-02')",
                         (spec["row"], str(rep)))
    return Db(conn, case, events, checks)


def child_row(case: dict, folder: Path) -> dict:
    if "child_detail" in case:
        return {"status": "COMPLETED", "detail": case["child_detail"]}
    videos = []
    for c in case.get("child_videos", []):
        v = {k: x for k, x in c.items() if k != "name"}
        v["path"] = str(folder / c["name"])
        if c["name"] in case.get("manifest_media", {}):
            v["media_id"] = case["manifest_media"][c["name"]]
        videos.append(v)
    return {"status": "COMPLETED", "detail": json.dumps({"channel_queue": [{"videos": videos}]})}


def placed(value, folder: Path):
    return json.loads(json.dumps(value).replace("{folder}", str(folder).replace("\\", "\\\\")))


class AsyncioInline:
    """`asyncio` as the uploader sees it, with `to_thread` run in place (so the order of the job's calls is fixed)."""

    def __getattr__(self, name):
        return getattr(asyncio, name)

    @staticmethod
    async def to_thread(fn, *args, **kwargs):
        return fn(*args, **kwargs)


async def run_case(case: dict) -> dict:
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        events, checks = [], []
        db = world(folder, case, events, checks)
        by_name = {Path(f["name"]).name: f for f in files_of(case)}
        state = placed(case.get("state", {}), folder)
        cfg = placed({"folder": str(folder), **case.get("cfg", {})}, folder)
        job = {"detail": case.get("detail", json.dumps(cfg)), "destination_channel": str(DST), **case.get("job", {})}
        fake = FakeTelegram({**WORLD, "me": case.get("me", WORLD["me"])})
        real_entity = fake.get_entity

        async def get_entity(entity):
            found = await real_entity(entity)
            return Channel(id=found.id, title=found.title, _archive_x_peer=found._archive_x_peer)

        fake.get_entity = get_entity
        plan = {}

        def report(**kw):
            events.append(["report", {"completed": kw["completed"], "total": kw["total"], "current_item": kw.get("current_item", ""),
                                      "operation": kw["operation"], "progress": kw.get("progress"), "force": kw.get("force", False)}])
            if db.planned:
                local = sys._getframe(1).f_locals
                for k in ("dest_id", "resolution_filter", "max_minutes", "orientation", "include_subfolders", "delete_local_after_delivery",
                          "oversized_file_policy", "split_upload", "ffmpeg", "ffprobe", "failed", "pending_delivery", "manifest", "total", "state"):
                    plan[k] = copy.deepcopy(local[k])
                for k in ("uploaded", "uploaded_hashes", "skipped_limit"):
                    plan[k] = sorted(str(x) for x in local[k])
                plan["videos"] = [str(v) for v in local["videos"]]
                plan["pending"] = [str(v) for v in local["pending"]]
                plan["automation_owned"] = len(local["automation_owned"])
                plan["work_root"] = str(local["work_root"])
                raise Stop

        async def blocking(fn, *args, **kw):
            return fn(*args, **kw)

        async def cancellable(fn, activity=False):
            return await fn()

        ctx = SimpleNamespace(
            db=db, job_id="job-1", job=job, telegram=SimpleNamespace(client=fake), report=report, blocking=blocking, cancellable=cancellable,
            load_state=lambda default=None: state if state else copy.deepcopy(default),
            save_state=lambda s: events.append(["save_state", copy.deepcopy(s)]),
            activity=lambda message, **kw: events.append(["activity", {"message": message, **{k: kw[k] for k in ("operation", "current_item", "event", "details")}}]),
        )
        clock = {"t": 0.0}

        def monotonic():
            clock["t"] += 1.0
            return clock["t"]

        def probe(ffprobe, path):
            checks.append(["probe", [ffprobe, str(path)]])
            got = by_name[Path(path).name].get("probe", HD)
            if got == "fail":
                raise RuntimeError("ffprobe failed")
            return dict(got)

        def oshash_file(path):
            checks.append(["oshash_file", str(path)])
            return f"{Path(path).stem}-oshash"

        def rotation(path):
            checks.append(["display_rotation", str(path)])
            return by_name[Path(path).name].get("rotation", 0)

        def quality(frames):
            checks.append(["frame_quality", str(frames)])
            lost = Path(frames).name in case.get("lose", []) and any(e[0] == "save_state" and e[1].get("metadata_assets_media_ids") is not None
                                                                     for e in events)
            return {"ready": False} if lost else {"ready": True, "frame_count": 36, "corrupt_frames": []}

        async def caption(db_, video, meta, *, oshash_value=None, media_id=None):
            checks.append(["build_caption", [str(video), meta, oshash_value, media_id]])
            return f"<b>{Path(video).stem}</b>"

        async def wait(ctx_, child_id, **kw):
            events.append(["wait_for_child", child_id])
            return child_row(case, folder)

        def validate(db_, path):
            if case.get("blocked"):
                raise ValueError(case["blocked"])

        patches = [(u, "probe", probe), (fingerprint, "oshash_file", oshash_file), (u, "display_rotation", rotation),
                   (u, "time", SimpleNamespace(monotonic=monotonic, time=lambda: WALL)), (u, "asyncio", AsyncioInline()),
                   (u, "ffmpeg_tools", lambda: ("/usr/bin/ffmpeg", "/usr/bin/ffprobe")), (u, "validate_local_upload_folder", validate),
                   (preview_prefetch, "frame_quality_sync", quality),
                   (thumbnail_cache, "local_playback_snapshot_frames_path", lambda p: Path(p).parent / "frames" / Path(p).name),
                   (resource_registry, "ensure_resource_tables", lambda _db: checks.append(["ensure"])),
                   (u, "build_local_upload_caption", caption), (automation, "_wait_for_orchestrated_child", wait)]
        saved = [(m, n, getattr(m, n)) for m, n, _ in patches]
        for m, n, f in patches:
            setattr(m, n, f)
        try:
            await u.run(ctx)
            result = {"error": "NotStopped", "text": ""}
        except Stop:
            result = {"ok": True}
        except Exception as exc:  # noqa: BLE001 - the error is what is recorded
            result = {"error": type(exc).__name__, "text": str(exc)}
        finally:
            for m, n, f in saved:
                setattr(m, n, f)
        out = {**case, "given_state": case.get("state", {}), "result": result, "events": events, "checks": sorted(checks, key=json.dumps),
               "plan": plan, "calls": dict(sorted(fake.calls.items()))}
        out.pop("state", None)
        if case.get("brief"):
            out.pop("files")
            out["events"] = [e for e in events if e[0] == "log"]
            out["checks"] = []
            out["plan"] = {"total": plan.get("total")}
        return signed(norm(out, folder))


def signed(value):
    """The preparation signature digests this folder's paths: written as `<signature>` (tests/uploader_catalogue.rs checks it)."""
    if isinstance(value, dict):
        return {k: "<signature>" if k == "metadata_assets_signature" else signed(v) for k, v in value.items()}
    if isinstance(value, list):
        return [signed(v) for v in value]
    return value


async def record() -> dict:
    return {"world": WORLD, "hd": HD, "wall": WALL, "mtime": MTIME_NS, "two": TWO, "plans": [await run_case(case) for case in CASES]}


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
