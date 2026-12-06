"""The per-video snapshot check of a local upload opens 36 images per video; run on the event loop for hundreds of videos it froze the app for minutes and the
watchdog stopped the upload ("heartbeat_lag"). Every call must run in a worker thread, and a set that has not changed is not decoded again."""
import os
import sys
import tempfile
from pathlib import Path

os.environ.update(ARCHIVE_X_DATA_DIR=tempfile.mkdtemp(prefix="axup_"), ARCHIVE_X_AUTO_OPEN_BROWSER="0")
sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

SRC = (Path(__file__).resolve().parents[2] / "telegram_archive" / "engines" / "uploader.py").read_text(encoding="utf-8")


def test_the_snapshot_check_only_runs_in_worker_threads():
    lines = [ln.strip() for ln in SRC.splitlines() if "_require_local_upload_assets_ready(" in ln and not ln.lstrip().startswith(("def ", "#"))]
    # the two places it is called plainly are inside functions that are themselves handed to asyncio.to_thread
    # plain calls: the send-time recheck (inside _recheck, handed to to_thread) and the "already prepared" lookup (itself only run through to_thread)
    assert len(lines) == 2 and any(ln.startswith("_require_local_upload_assets_ready(ctx.db") for ln in lines), lines
    assert "asyncio.to_thread(_already_prepared_local_media, ctx.db, media_items, check_progress)" in SRC
    assert "asyncio.to_thread(_recheck)" in SRC
    assert "asyncio.to_thread(_require_local_upload_assets_ready, ctx.db, media_id, video)" in SRC
    assert "asyncio.to_thread(_require_local_upload_assets_ready, ctx.db, prepared_media_id, source_path)" in SRC


def test_the_loops_report_progress_and_check_in_parallel():
    assert "checking snapshots" in SRC and "last check before sending" in SRC
    from telegram_archive.engines import uploader
    assert uploader.LOCAL_PREFLIGHT_PARALLEL >= 2


def _frames(root, color=(10, 20, 30)):
    from PIL import Image
    import random
    root.mkdir(parents=True, exist_ok=True)
    for i in range(1, 37):
        im = Image.new("RGB", (320, 180), (color[0] + i * 5 % 200, color[1], color[2]))
        rnd = random.Random(i)
        for _ in range(300):
            im.putpixel((rnd.randrange(320), rnd.randrange(180)), (rnd.randrange(256), rnd.randrange(256), rnd.randrange(256)))
        im.save(root / f"frame_{i:02d}.jpg", quality=90)


def test_a_validated_snapshot_set_is_not_decoded_again_until_a_file_changes(tmp_path, monkeypatch):
    from telegram_archive.engines import preview_prefetch as pp
    pp._QUALITY_CACHE.clear()
    root = tmp_path / "frames"
    _frames(root)
    calls = []
    real = pp._frame_quality_uncached
    monkeypatch.setattr(pp, "_frame_quality_uncached", lambda r: (calls.append(1), real(r))[1])
    first = pp.frame_quality_sync(root)
    assert first["ready"], first
    assert pp.frame_quality_sync(root) == first and len(calls) == 1                # the second check costs file stats only
    (root / "frame_05.jpg").write_bytes(b"not a jpeg" * 500)
    changed = pp.frame_quality_sync(root)
    assert len(calls) == 2 and not changed["ready"] and "frame_05.jpg" in changed["corrupt_frames"]
    pp.frame_quality_sync(root)
    assert len(calls) == 3                                                         # a failing set is never remembered


def test_cancellable_accepts_the_future_that_gather_returns():
    """30.12.29 handed `asyncio.gather(...)` to the wait wrapper, which wanted a coroutine: the upload failed with "a coroutine was expected" right after preparing."""
    import asyncio
    from types import SimpleNamespace
    from telegram_archive.jobs.context import JobContext

    async def one(n):
        await asyncio.sleep(0.01)
        return n

    stub = SimpleNamespace(
        _publish_stage_telemetry=lambda: None, watchdog=None, pipeline=None, job_id="j", _operation="", db=None,
        _manager=SimpleNamespace(cancel_requested=lambda _j: False),
        pause_requested=lambda: False, skip_requested=lambda: False,
    )
    got = asyncio.run(JobContext.cancellable(stub, lambda: asyncio.gather(one(1), one(2)), activity=True))
    assert got == [1, 2]


def test_the_chunked_check_hands_the_wrapper_a_coroutine():
    assert "ctx.cancellable(lambda chunk=chunk: _check_chunk(chunk), activity=True)" in SRC
    assert "async def _check_chunk(chunk):" in SRC


def test_reading_file_details_reports_progress_and_saves_rarely(tmp_path):
    """Starting a local upload showed nothing for four minutes: the manifest was re-saved (all 862 entries) after every file, and no progress was reported."""
    import asyncio
    from types import SimpleNamespace
    from telegram_archive.engines import uploader

    files = []
    for i in range(30):
        f = tmp_path / f"v{i:02d}.mp4"
        f.write_bytes(b"x" * (100 + i))
        files.append(f)
    reports, saves = [], []

    async def blocking(fn, *a, **k):
        return fn(*a, **k)

    def probe(_ff, _v):
        return {"width": 1920, "height": 1080, "duration": 60}

    ctx = SimpleNamespace(
        report=lambda **kw: reports.append(kw), blocking=blocking,
        save_state=lambda st: saves.append(len(st.get("file_manifest") or {})),
    )
    uploader.probe, saved = probe, uploader.probe
    try:
        state = {}
        asyncio.run(uploader._prefetch_local_upload_manifest(ctx, files, None, state, total=len(files)))
    finally:
        uploader.probe = saved
    texts = [r.get("operation") for r in reports]
    assert any(t == f"Reading file details {len(files)}/{len(files)}" for t in texts), texts[-3:]
    assert len(saves) <= 3, saves                       # not once per file
    assert len(state["file_manifest"]) == len(files)


def test_videos_already_prepared_skip_the_preparation_job(tmp_path, monkeypatch):
    """Only a video whose record matches the file (hash, size) AND passes the send-time readiness check is reused; the rest still go to the preparation job."""
    import hashlib
    from telegram_archive.core.database import Database
    from telegram_archive.engines import uploader

    db = Database(tmp_path / "a.db")
    try:
        def mid(oshash):                       # the formula run_local_media uses for a local video's id
            d = hashlib.sha256(("local_upload:" + oshash).encode()).digest()
            return (int.from_bytes(d[:8], "big") & 0x7FFFFFFFFFFFFFFF) or 1

        def row(name, oshash, size):
            with db.lock:
                db.conn.execute("INSERT INTO media(source_channel,source_message_id,filename,size,oshash,status,created_at,updated_at) VALUES('local_upload',?,?,?,?,'SCANNED','t','t')",
                                (mid(oshash), name, size, oshash))
                db.conn.commit()

        row("ok.mp4", "aa", 10); row("resized.mp4", "bb", 10); row("broken.mp4", "cc", 10)
        items = [{"path": str(tmp_path / n), "filename": n, "oshash": h, "metadata": {"duration": 1}, "metadata_signature": {"size": s}}
                 for n, h, s in [("ok.mp4", "aa", 10), ("resized.mp4", "bb", 99), ("broken.mp4", "cc", 10), ("new.mp4", "dd", 10)]]

        def fake_ready(_db, media_id, path, *, log=True, ensure=True):
            assert log is False                # the quiet check: an unready video is expected here, not a warning
            if path.name == "broken.mp4":
                raise RuntimeError("36 validated snapshots")
            return {}
        monkeypatch.setattr(uploader, "_require_local_upload_assets_ready", fake_ready)
        counter = {}
        got = uploader._already_prepared_local_media(db, items, counter)
        assert counter["done"] == len(items), "every video counted, so the job can show how far the check is"
    finally:
        db.close()
    assert [Path(v["path"]).name for v in got.values()] == ["ok.mp4"]
    only = next(iter(got.values()))
    assert only["message_id"] == mid("aa") and only["media_id"] > 0 and only["channel_id"] == "local_upload"


def test_the_catalogue_step_only_queues_the_videos_that_are_not_ready():
    assert "_already_prepared_local_media, ctx.db, media_items" in SRC
    assert "if media_items and (not child or" in SRC
    assert "prepared_videos: list = list(reused.values())" in SRC


def test_the_telegram_calls_between_videos_are_supervised_and_their_saves_are_off_the_loop():
    """A connection that has just timed out can leave the next bare Telegram call waiting with no heartbeat, and the watchdog stopped the whole job (heartbeat_lag)."""
    import inspect
    from telegram_archive.engines import uploader
    src = inspect.getsource(uploader.run)
    assert "await _latest_destination_message_id(" not in src, "the baseline lookup must go through ctx.cancellable"
    assert "ctx.cancellable(lambda: _latest_destination_message_id(" in src
    assert "await verify_delivery(" not in src and "ctx.cancellable(lambda: verify_delivery(" in src
    assert src.count("await ctx.blocking(ctx.save_state, state)") >= 2
