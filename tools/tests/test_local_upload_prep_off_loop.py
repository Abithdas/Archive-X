"""The per-video snapshot check of a local upload opens 36 images per video; run on the event loop for hundreds of videos it froze the app for minutes and the
watchdog stopped the upload ("heartbeat_lag"). Every call must run in a worker thread under the job's supervised wait."""
import os
import re
import sys
import tempfile
from pathlib import Path

os.environ.update(ARCHIVE_X_DATA_DIR=tempfile.mkdtemp(prefix="axup_"), ARCHIVE_X_AUTO_OPEN_BROWSER="0")
sys.path.insert(0, str(Path(__file__).resolve().parents[2]))


def test_no_call_site_runs_the_snapshot_check_on_the_loop():
    src = (Path(__file__).resolve().parents[2] / "telegram_archive" / "engines" / "uploader.py").read_text(encoding="utf-8")
    calls = [ln.strip() for ln in src.splitlines() if "_require_local_upload_assets_ready" in ln and not ln.lstrip().startswith(("def ", "#", '"""'))]
    assert calls, "the check is no longer used: update this test"
    for line in calls:
        if "_swallowed_note" in line or "from " in line:
            continue
        assert "asyncio.to_thread(_require_local_upload_assets_ready" in line, f"called directly on the event loop: {line}"


def test_the_checking_loops_report_progress():
    src = (Path(__file__).resolve().parents[2] / "telegram_archive" / "engines" / "uploader.py").read_text(encoding="utf-8")
    assert "checking snapshots" in src and "last check before sending" in src
