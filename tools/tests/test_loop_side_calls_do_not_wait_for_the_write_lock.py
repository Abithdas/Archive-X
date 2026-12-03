"""Code on the event loop must not queue behind a long hold of the database write lock: the watchdog log showed the whole app frozen for 8-10 s at
`active_jobs` and at the stage-telemetry write while another thread held the lock."""
import threading
import time

from telegram_archive.core.database import Database
from telegram_archive.jobs.context import JobContext


def _hold_lock(db, seconds):
    started, release = threading.Event(), threading.Event()

    def run():
        with db.lock:
            started.set()
            release.wait(seconds)
    t = threading.Thread(target=run, daemon=True)
    t.start()
    assert started.wait(2)
    return release, t


def test_active_jobs_is_answered_while_the_write_lock_is_held(tmp_path):
    db = Database(tmp_path / "t.db")
    jid = db.create_job("TELEGRAM_TRANSFER", "", "", False, detail="{}")
    release, t = _hold_lock(db, 5)
    try:
        began = time.monotonic()
        got = db.active_jobs("TELEGRAM_TRANSFER")
        assert time.monotonic() - began < 1.0            # not queued behind the hold
        assert [j["id"] for j in got] == [jid]
    finally:
        release.set(); t.join(2)


def test_reading_unfiltered_ignores_the_content_filter(tmp_path):
    from telegram_archive.core.content_mode import FILTER_ACTIVE
    db = Database(tmp_path / "t.db")
    token = FILTER_ACTIVE.set(True)
    try:
        with db.reading_unfiltered():
            assert FILTER_ACTIVE.get() is False          # background work sees every row
        assert FILTER_ACTIVE.get() is True               # and the page's mode is back afterwards
    finally:
        FILTER_ACTIVE.reset(token)


def test_stage_telemetry_returns_at_once_and_is_written_when_the_lock_is_free(tmp_path):
    db = Database(tmp_path / "t.db")
    jid = db.create_job("METADATA_CHANNEL_PIPELINE", "", "", False, detail="{}")
    ctx = object.__new__(JobContext)
    ctx.db, ctx.job_id = db, jid
    ctx.job = {"job_type": "METADATA_CHANNEL_PIPELINE"}
    ctx._telemetry_stage, ctx._telemetry_item = "inventory", "channel 1"
    ctx._telemetry_gate = threading.Lock(); ctx._telemetry_pending = None; ctx._telemetry_writer_running = False
    release, t = _hold_lock(db, 5)
    try:
        began = time.monotonic()
        ctx._publish_stage_telemetry()
        ctx._telemetry_stage = "snapshots"; ctx._publish_stage_telemetry()           # latest wins
        assert time.monotonic() - began < 0.5            # the loop is not held up
    finally:
        release.set(); t.join(2)
    for _ in range(100):
        with db.reading() as conn:
            row = conn.execute("SELECT telemetry FROM job_transfer_telemetry WHERE job_id=?", (jid,)).fetchone()
        if row and "snapshots" in str(row["telemetry"]):
            break
        time.sleep(0.05)
    assert row and "snapshots" in str(row["telemetry"])
