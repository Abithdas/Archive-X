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
    monkeypatch.setattr(rr.time, "sleep", lambda s: slept.append(s))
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
