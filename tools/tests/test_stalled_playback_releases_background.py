"""A playback stream that is open but delivers nothing (its data centre cannot be reached) must stop holding background jobs back, and a normal stream must keep doing so."""
import asyncio
import time

from telegram_archive.core.resource_manager import InteractiveResourceManager


def _manager():
    return InteractiveResourceManager()


def test_stream_with_recent_bytes_blocks_background():
    async def run():
        rm = _manager()
        await rm.playback_enter()
        rm.note_playback_activity()
        assert not rm.playback_stalled()
        task = asyncio.create_task(rm.cooperative_background_checkpoint(category="transfer"))
        await asyncio.sleep(0.2)
        assert not task.done()
        await rm.playback_exit()
        await asyncio.wait_for(task, 2)
    asyncio.run(run())


def test_stalled_stream_lets_background_continue():
    async def run():
        rm = _manager()
        await rm.playback_enter()
        rm._last_stream_activity = time.monotonic() - (rm.STREAM_STALL_SECONDS + 1)
        assert rm.playback_stalled()
        await asyncio.wait_for(rm.cooperative_background_checkpoint(category="transfer"), 2)
        rm.note_playback_activity()                       # a byte arrives: playback counts again
        assert not rm.playback_stalled()
    asyncio.run(run())


def test_unknown_sweep_pauses_between_batches(monkeypatch):
    from telegram_archive.core import resource_registry as rr
    slept = []
    monkeypatch.setattr(rr, "_breathe", lambda s=0.05: slept.append(s))
    import sqlite3, threading
    class DB:
        lock = threading.RLock()
        def __init__(self):
            self.conn = sqlite3.connect(":memory:")
            self.conn.row_factory = sqlite3.Row
        def log(self, *a, **k): pass
    db = DB()
    monkeypatch.setattr(rr, "ensure_resource_tables", lambda d: d.conn.executescript(
        "CREATE TABLE IF NOT EXISTS performers(id INTEGER PRIMARY KEY, name TEXT UNIQUE);CREATE TABLE IF NOT EXISTS studios(id INTEGER PRIMARY KEY, name TEXT UNIQUE);"
        "CREATE TABLE IF NOT EXISTS media(id INTEGER PRIMARY KEY, source_channel TEXT, status TEXT);CREATE TABLE IF NOT EXISTS video_performers(video_id INT, performer_id INT, UNIQUE(video_id,performer_id));"
        "CREATE TABLE IF NOT EXISTS local_video_performers(video_id INT, performer_id INT);CREATE TABLE IF NOT EXISTS video_studios(video_id INT, studio_id INT, confidence REAL, UNIQUE(video_id,studio_id));"))
    from telegram_archive.core import content_mode
    monkeypatch.setattr(content_mode, "NOT_SFW_SOURCE", "IS NOT NULL")
    rr.ensure_resource_tables(db)
    db.conn.executemany("INSERT INTO media(source_channel,status) VALUES('c','')", [()] * 25)
    n = rr.link_unmapped_to_unknown(db, batch=10)
    assert n == 50                                         # 25 performer links + 25 studio links
    assert len(slept) >= 4                                 # a pause after every batch


def test_db_lock_warns_about_a_long_wait_and_still_gets_the_lock(monkeypatch, caplog):
    import threading, logging
    from telegram_archive.core import db_lock
    monkeypatch.setattr(db_lock, "LONG_WAIT_SECONDS", 0.1)
    lock = db_lock.TrackedRLock()
    got = []
    started = threading.Event()
    def holder():
        with lock:
            started.set()
            time.sleep(0.35)
    t = threading.Thread(target=holder); t.start(); started.wait()
    with caplog.at_level(logging.WARNING, logger="archive_x.db_lock"):
        with lock:
            got.append(True)
    t.join()
    assert got and any("waited" in r.message for r in caplog.records)


def test_db_lock_timeout_acquire_still_works():
    from telegram_archive.core import db_lock
    lock = db_lock.TrackedRLock()
    assert lock.acquire(timeout=1)
    lock.release()
    assert lock.acquire(False)
    lock.release()


def test_manual_mode_lanes_start_at_three():
    rm = _manager()
    rm.configure(mode="manual", limits={"metadata": 5})
    assert rm._configured_category_limit("metadata") == 5                       # what the operator set
    for lane in ("conversion", "thumbnail", "preview", "upload"):
        assert rm._configured_category_limit(lane) == 3                          # everything else: the default of 3


def test_a_cancelled_release_still_frees_the_slot():
    """A viewer who leaves a converting video cancels the stream while it is giving its slot back: the slot must be free anyway."""
    async def run():
        rm = _manager()
        await rm.acquire_background("conversion")
        assert rm._non_metadata_active == 1 and rm.background_active == 1
        await rm._condition.acquire()                                   # someone else holds the lock: the release has to wait for it...
        task = asyncio.create_task(rm.release_background("conversion"))
        await asyncio.sleep(0.05)
        task.cancel()                                                    # ...and is cancelled while it waits
        rm._condition.release()
        try:
            await task
        except asyncio.CancelledError:
            pass
        assert rm._non_metadata_active == 0 and rm.background_active == 0 and rm._category_active.get("conversion", 0) == 0
        await asyncio.sleep(0.05)                                        # and waiters are still told (no hang): a new acquire goes straight through
        await asyncio.wait_for(rm.acquire_background("conversion"), 1)
    asyncio.run(run())


def test_leaked_slots_can_be_freed_and_waiters_go_through():
    async def run():
        rm = _manager()
        rm.background_capacity = 8
        rm.configure(mode="manual", limits={"conversion": 8})
        for _ in range(3):
            await asyncio.wait_for(rm.acquire_background("conversion"), 1)
        assert rm._non_metadata_active == 3
        assert await rm.release_leaked_slots() == 3
        assert rm.background_active == 0 and rm._non_metadata_active == 0 and not rm._category_active
        await asyncio.wait_for(rm.acquire_background("conversion"), 1)
    asyncio.run(run())
