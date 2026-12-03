"""A lifecycle write decided from a stale snapshot is dropped when the job already reached a final state."""
import asyncio
import os
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

os.environ.update(ARCHIVE_X_DATA_DIR=tempfile.mkdtemp(prefix="axrec_"), ARCHIVE_X_AUTO_OPEN_BROWSER="0")
sys.path.insert(0, str(Path(__file__).resolve().parents[2]))


def test_a_late_completed_write_after_cancel_is_dropped_not_an_error():
    from telegram_archive.core.database import Database
    from telegram_archive.jobs.manager import JobManager
    db = Database()
    jid = db.create_job("MEDIA_MANAGER", "", "", False)
    db.update_job(jid, status="RUNNING")
    db.update_job(jid, status="CANCELLED")
    fake = SimpleNamespace(db=db)
    asyncio.run(JobManager._reconcile_job(fake, jid, status="COMPLETED", progress=100))
    assert db.get_job(jid)["status"] == "CANCELLED"
    db.close()


def test_a_real_error_still_raises():
    import pytest
    from telegram_archive.core.database import Database
    from telegram_archive.jobs.manager import JobManager
    db = Database()
    fake = SimpleNamespace(db=db)
    with pytest.raises(Exception):
        asyncio.run(JobManager._reconcile_job(fake, "no-such-job", status="NOT_A_STATUS"))
    db.close()
