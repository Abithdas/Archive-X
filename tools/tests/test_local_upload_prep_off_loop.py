"""The per-video snapshot check of a local upload opens 36 images per video; run on the event loop for hundreds of videos it froze the app for minutes and the
watchdog stopped the upload ("heartbeat_lag"). It must run in a worker thread under the job's supervised wait."""
import inspect
import os
import sys
import tempfile
from pathlib import Path

os.environ.update(ARCHIVE_X_DATA_DIR=tempfile.mkdtemp(prefix="axup_"), ARCHIVE_X_AUTO_OPEN_BROWSER="0")
sys.path.insert(0, str(Path(__file__).resolve().parents[2]))


def test_the_snapshot_check_runs_in_a_thread_not_on_the_loop():
    from telegram_archive.engines import uploader
    src = inspect.getsource(uploader._prepare_local_upload_catalogue)
    assert "asyncio.to_thread(_require_local_upload_assets_ready" in src
    for line in src.splitlines():
        if "_require_local_upload_assets_ready(" in line:
            raise AssertionError(f"called directly on the event loop: {line.strip()}")
    assert "checking snapshots" in src          # and the job reports progress while it works
