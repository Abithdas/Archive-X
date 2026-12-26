"""Record the local uploader's catalogue step (`engines/uploader.py`, `_prepare_local_upload_catalogue`) for
`ax_telegram::uploader::prepare_local_upload_catalogue`.

Each case catalogues a few videos in a temporary folder: some already prepared by an earlier run (an inventory row, its resource
state and representative still), the others handed to a preparation job whose finished row the case gives. The job's calls (its
reports, activities, saved states, log, the preparation job made, read and awaited, the content hashes read) are recorded in order;
the readiness checks, which Python runs eight at a time, are recorded apart and sorted. The manifest, failures and final state
are recorded after it.

The preparation signature is a digest of the videos' paths, so the text it was made from is recorded too (its folder replaced)
and the digest itself written as `<signature>`.

`crates/ax-telegram/tests/uploader_catalogue.rs` replays them.

    python tools/parity/gen_uploader_catalogue_vectors.py            # rewrite the cases
    python tools/parity/gen_uploader_catalogue_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import contextlib
import copy
import hashlib
import json
import os
import sqlite3
import sys
import tempfile
import threading
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools" / "parity"))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "uploader_catalogue_cases.json"

from gen_uploader_prepare_vectors import SCHEMA, norm  # noqa: E402

from telegram_archive.core import resource_registry  # noqa: E402
from telegram_archive.engines import preview_prefetch, thumbnail_cache  # noqa: E402
from telegram_archive.engines import uploader as u  # noqa: E402
from telegram_archive.operations import automation  # noqa: E402

MTIME_NS = 1_700_000_000_123_456_700
GOOD = {"ready": True, "frame_count": 36, "corrupt_frames": []}
TWO = [{"name": "a.mp4"}, {"name": "b.mp4"}]
CHILD = [{"name": "a.mp4", "media_id": 11, "message_id": 501}, {"name": "b.mp4", "media_id": 12, "message_id": 502}]
TWO_ROWS = [{"name": "a.mp4", "row": 11, "row_match": False}, {"name": "b.mp4", "row": 12, "row_match": False}]

CASES = [
    {"label": "no videos", "videos": []},
    {"label": "all handed to a new preparation job", "videos": TWO_ROWS, "child_videos": CHILD},
    {"label": "all prepared by an earlier run", "videos": [{"name": "a.mp4", "row": 11}, {"name": "b.mp4", "row": 12}]},
    {"label": "one reused, one prepared", "videos": [{"name": "a.mp4", "row": 11}, {"name": "b.mp4", "row": 12, "row_match": False}],
     "child_videos": [CHILD[1]]},
    {"label": "the hash from the manifest", "videos": [{"name": "a.mp4", "row": 11, "oshash": "  Given-Hash "}]},
    {"label": "an upper-case hash prepared", "videos": [{"name": "a.mp4", "row": 11, "row_match": False, "oshash": "Upper-Hash"}],
     "child_videos": [CHILD[0]]},
    {"label": "the child's staging id 0", "videos": [{"name": "a.mp4", "row": 11, "row_match": False, "manifest": {"media_id": 11}}],
     "child_videos": [{**CHILD[0], "media_id": 0}]},
    {"label": "a stored size that differs", "videos": [{"name": "a.mp4", "row": 11, "row_size": 6}], "child_videos": [CHILD[0]]},
    {"label": "an earlier job resumed", "videos": TWO_ROWS, "child_videos": CHILD, "resume": True, "child": {"status": "running"}},
    {"label": "an earlier job that failed", "videos": TWO_ROWS, "child_videos": CHILD, "resume": True, "child": {"status": "failed"}},
    {"label": "an earlier job that finished with errors", "videos": TWO_ROWS, "child_videos": CHILD, "resume": True,
     "child": {"status": "COMPLETED_WITH_ERRORS"}},
    {"label": "an earlier job gone", "videos": TWO_ROWS, "child_videos": CHILD, "resume": True, "child": None},
    {"label": "an earlier job of other videos", "videos": TWO_ROWS, "child_videos": CHILD,
     "state": {"metadata_assets_job_id": "child-old", "metadata_assets_signature": "other"}},
    {"label": "the job's channel id", "videos": TWO_ROWS, "child_videos": CHILD, "job": {"channel_id": "-100777"}},
    {"label": "the job's destination", "videos": TWO_ROWS, "child_videos": CHILD, "job": {"destination_channel": "-100888", "channel_id": "-100777"}},
    {"label": "the child gave no queue", "videos": TWO_ROWS, "child_detail": "{}"},
    {"label": "the child's detail unreadable", "videos": TWO_ROWS, "child_detail": "not json"},
    {"label": "the child's queue not a list", "videos": TWO_ROWS, "child_detail": "{\"channel_queue\": {\"videos\": []}}"},
    {"label": "the child's first queue not a dict", "videos": TWO_ROWS, "child_detail": "{\"channel_queue\": [[1]]}"},
    {"label": "the child's videos missing", "videos": TWO_ROWS, "child_detail": "{\"channel_queue\": [{}]}"},
    {"label": "a staging id from the manifest", "videos": [{"name": "a.mp4", "row": 11, "row_match": False, "manifest": {"media_id": 11}}],
     "child_detail": "{}"},
    {"label": "the child's video without a path", "videos": TWO_ROWS, "child_videos": [CHILD[0], {"media_id": 12, "message_id": 502}]},
    {"label": "the child's video twice", "videos": TWO_ROWS, "child_videos": [CHILD[0], CHILD[1], {**CHILD[1], "media_id": 13}]},
    {"label": "a video not ready", "videos": TWO_ROWS, "child_videos": CHILD, "bad": ["b.mp4"]},
    {"label": "a video without its state", "videos": [{"name": "a.mp4", "row": 11, "row_match": False, "row_state": "PENDING"}],
     "child_videos": [CHILD[0]]},
    {"label": "the caption failing", "videos": TWO_ROWS, "child_videos": CHILD, "caption_fail": {"a.mp4": "provider down"}},
    {"label": "the caption failing silently", "videos": TWO_ROWS, "child_videos": CHILD, "caption_fail": {"a.mp4": ""}},
    {"label": "a long reason cut", "videos": TWO_ROWS, "child_videos": CHILD, "caption_fail": {"a.mp4": "x" * 1200}},
    {"label": "the probe passed on", "videos": [{"name": "a.mp4", "row": 11, "row_match": False, "manifest": {"probe": {"duration": 3.5}}}],
     "child_videos": [CHILD[0]]},
    {"label": "the manifest kept", "videos": [{"name": "a.mp4", "row": 11, "manifest": {"caption": "old", "extra": 1}}]},
    {"label": "earlier failures kept", "videos": TWO_ROWS, "child_videos": CHILD, "failed": {"z.mp4": "earlier"}},
    {"label": "a source missing", "videos": [{"name": "a.mp4", "file": None}]},
    {"label": "groups of one", "videos": TWO_ROWS, "child_videos": CHILD, "parallel": 1},
    {"label": "groups of three", "videos": [{"name": f"v{i}.mp4", "row": 20 + i, "row_match": False} for i in range(5)],
     "child_videos": [{"name": f"v{i}.mp4", "media_id": 20 + i, "message_id": 600 + i} for i in range(5)], "parallel": 3},
    # brief: only the count's texts are recorded (its first report and the log), not a thousand videos' manifest and checks
    {"label": "a thousand-scale count", "videos": [{"name": f"w{i:04d}.mp4", "row": 100 + i} for i in range(1001)], "brief": True},
    {"label": "a manifest entry that is not a dict", "videos": [{"name": "a.mp4", "manifest": "x"}]},
    {"label": "a manifest entry that is a number", "videos": [{"name": "a.mp4", "manifest": 5}]},
    {"label": "a manifest entry of pairs", "videos": [{"name": "a.mp4", "row": 11, "manifest": [["oshash", "pair-hash"], "xy"]}], "child_detail": "{}"},
    {"label": "a manifest entry of short pairs", "videos": [{"name": "a.mp4", "manifest": [["oshash"]]}]},
    {"label": "a manifest entry of numbers", "videos": [{"name": "a.mp4", "manifest": [5]}]},
]


class Db:
    def __init__(self, conn, case, events, checks):
        self.conn = conn
        self.case = case
        self.events = events
        self.checks = checks
        self.lock = threading.Lock()

    @contextlib.contextmanager
    def reading_unfiltered(self):
        with self.lock:   # one sqlite connection read from the checks' eight threads (the app's database gives each its own)
            yield self.conn

    def log(self, message, level="INFO", event=None, job_id=None, details=None):
        if threading.current_thread() is threading.main_thread():
            self.events.append(["log", [message, level, event or "", details]])
        else:
            self.checks.append(["log", [message, level]])

    def get_job(self, job_id):
        self.events.append(["get_job", job_id])
        return copy.deepcopy(self.case.get("child"))

    def create_job(self, job_type, source, channel, flag, detail="", priority=0, max_retries=0):
        self.events.append(["create_job", [job_type, source, channel, json.loads(detail), priority, max_retries]])
        return "child-new"


def world(folder: Path, case: dict, events: list, checks: list):
    conn = sqlite3.connect(":memory:", check_same_thread=False)
    conn.row_factory = sqlite3.Row
    conn.executescript(SCHEMA)
    videos, manifest = [], {}
    for spec in case.get("videos", []):
        video = folder / spec["name"]
        videos.append(video)
        if spec.get("file", 5) is not None:
            video.write_bytes(b"v" * spec.get("file", 5))
            os.utime(video, ns=(MTIME_NS, MTIME_NS))
        if "manifest" in spec or "oshash" in spec:
            entry = spec.get("manifest", {})
            if isinstance(entry, dict) and "oshash" in spec:
                entry = {**entry, "oshash": spec["oshash"]}
            manifest[str(video)] = copy.deepcopy(entry)
        if spec.get("row"):
            oshash = str(spec.get("oshash") or "").strip() or f"{video.stem}-oshash"
            message_id = u._local_message_id(oshash) if spec.get("row_match", True) else 999
            conn.execute("INSERT INTO media VALUES(?,'local_upload',?,?,?)", (spec["row"], message_id, spec["name"], spec.get("row_size", 5)))
            conn.execute("INSERT INTO resource_state VALUES(?,'COMPLETE',?)", (spec["row"], spec.get("row_state", "READY")))
            rep = folder / f"rep-{spec['row']}.jpg"
            rep.write_bytes(b"rrr")
            conn.execute("INSERT INTO asset_registry(media_id,asset_type,state,path,updated_at) VALUES(?,'PLAYBACK_REPRESENTATIVE','READY',?,'2026-01-02')",
                         (spec["row"], str(rep)))
    return Db(conn, case, events, checks), videos, manifest


def child_row(case: dict, folder: Path) -> dict:
    if "child_detail" in case:
        return {"status": "COMPLETED", "detail": case["child_detail"]}
    videos = [{**{k: v for k, v in c.items() if k != "name"}, **({"path": str(folder / c["name"])} if "name" in c else {})}
              for c in case.get("child_videos", [])]
    return {"status": "COMPLETED", "detail": json.dumps({"channel_queue": [{"videos": videos}]})}


async def run_once(case: dict, folder: Path, state: dict) -> tuple[dict, list, list, list]:
    events, checks, digests = [], [], []
    db, videos, manifest = world(folder, case, events, checks)
    failed = dict(case.get("failed", {}))
    bad = set(case.get("bad", []))

    def save_state(s):
        events.append(["save_state", copy.deepcopy(s)])

    ctx = SimpleNamespace(
        db=db, job_id="job-1", job=case.get("job", {"destination_channel": "-100999"}), save_state=save_state,
        report=lambda **kw: events.append(["report", {"completed": kw["completed"], "total": kw["total"], "current_item": kw["current_item"],
                                                      "operation": kw["operation"], "progress": kw.get("progress"), "force": kw.get("force", False)}]),
        activity=lambda message, **kw: events.append(["activity", {"message": message, **{k: kw[k] for k in ("operation", "current_item", "event", "details")}}]),
    )

    async def blocking(fn, *args):
        return fn(*args)

    async def cancellable(fn, activity=False):
        return await fn()

    ctx.blocking, ctx.cancellable = blocking, cancellable

    async def wait(ctx_, child_id, **kw):
        events.append(["wait_for_child", child_id])
        return child_row(case, folder)

    async def caption(db_, video, meta, *, oshash_value=None, media_id=None):
        checks.append(["build_caption", [str(video), meta, oshash_value, media_id]])
        fail = case.get("caption_fail", {})
        if Path(video).name in fail:
            raise RuntimeError(fail[Path(video).name])
        return f"<b>{Path(video).stem}</b>"

    def quality(frames):
        checks.append(["frame_quality", str(frames)])
        return {"ready": False} if Path(frames).name in bad else dict(GOOD)

    def oshash_file(path):
        events.append(["oshash_file", str(path)])
        return f"{Path(path).stem}-oshash"

    real_sha = hashlib.sha256

    def sha(data=b""):
        if data.startswith(b"["):   # the signature's parts (the inventory ids are digests too)
            digests.append(data.decode("utf-8"))
        return real_sha(data)

    from telegram_archive.metadata import fingerprint
    patches = [(automation, "_wait_for_orchestrated_child", wait), (u, "build_local_upload_caption", caption),
               (preview_prefetch, "frame_quality_sync", quality),
               (thumbnail_cache, "local_playback_snapshot_frames_path", lambda p: Path(p).parent / "frames" / Path(p).name),
               (resource_registry, "ensure_resource_tables", lambda _db: checks.append(["ensure"])), (fingerprint, "oshash_file", oshash_file),
               (u, "LOCAL_PREFLIGHT_PARALLEL", case.get("parallel", 8)), (hashlib, "sha256", sha)]
    saved = [(m, n, getattr(m, n)) for m, n, _ in patches]
    for m, n, f in patches:
        setattr(m, n, f)
    try:
        got = await u._prepare_local_upload_catalogue(ctx, videos, manifest, state, failed)
        result = {"ok": got is manifest}
    except Exception as exc:  # noqa: BLE001 - the error is what is recorded
        result = {"error": type(exc).__name__, "text": str(exc)}
    finally:
        for m, n, f in saved:
            setattr(m, n, f)
    return {"result": result, "manifest": manifest, "failed": failed, "state": state}, events, sorted(checks, key=json.dumps), digests


async def run_case(case: dict) -> dict:
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        state = copy.deepcopy(case.get("state", {}))
        if case.get("resume"):
            with tempfile.TemporaryDirectory() as first:
                *_, digests = await run_once({**case, "child": None}, Path(first), {})
            # the same videos in this folder: the digest of the earlier run's text with this folder in it
            text = digests[0].replace(str(Path(first).resolve()).casefold(), str(folder.resolve()).casefold())
            state = {"metadata_assets_job_id": "child-old", "metadata_assets_signature": hashlib.sha256(text.encode("utf-8")).hexdigest()}
        out, events, checks, digests = await run_once(case, folder, state)
        recorded = norm({"signature_text": digests[0] if digests else None}, folder)
        signature = hashlib.sha256(digests[0].encode("utf-8")).hexdigest() if digests else None
        given = {"metadata_assets_job_id": "child-old", "metadata_assets_signature": "<signature>"} if case.get("resume") else case.get("state", {})
        case = {**{k: v for k, v in case.items() if k != "state"}, "given_state": given}
        if case.get("brief"):
            case = {k: v for k, v in case.items() if k != "videos"}
            out = {"result": out["result"]}
            events = [e for e in events if e[0] == "log"] + [e for e in events if e[0] == "report"][:1]
            checks = []
        text = json.dumps(norm({**case, **out, "events": events, "checks": checks}, folder), ensure_ascii=False)
        if signature:
            text = text.replace(signature, "<signature>")
        return {**json.loads(text), **recorded}


async def record() -> dict:
    return {"catalogues": [await run_case(case) for case in CASES]}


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
