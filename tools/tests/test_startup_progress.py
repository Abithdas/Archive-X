"""A slow start says so: a line every few seconds naming the step, so the desktop shell does not stop it as silent, and a stopped one leaves a trace."""
import os, sys, tempfile, time
from pathlib import Path
os.environ.update(ARCHIVE_X_DATA_DIR=tempfile.mkdtemp(prefix="axsp_"))
sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
import importlib


def test_it_prints_the_current_step_and_stops_when_ready(capsys, tmp_path):
    from telegram_archive.core import startup_progress as sp
    sp = importlib.reload(sp)
    log = tmp_path / "startup-progress.log"
    sp.set_label("opening the database: schema")
    th = sp.start(log, beat_seconds=0.05)
    time.sleep(0.3)
    sp.done()
    th.join(2)
    out = capsys.readouterr().out
    assert "still starting: opening the database: schema" in out
    text = log.read_text(encoding="utf-8")
    assert "still starting" in text and "started in" in text


def test_the_schema_step_records_the_parts_that_are_slow(tmp_path):
    from telegram_archive.core import database as dbm
    db = dbm.Database(tmp_path / "a.db")
    try:
        db.startup_steps.clear()
        db._timed("fast", lambda: None)
        assert "schema/fast" not in db.startup_steps
        db._timed("slow", lambda: time.sleep(0.6))
        assert db.startup_steps["schema/slow"] >= 0.6
    finally:
        db.close()


def test_main_starts_the_beat_and_the_ready_line_ends_it():
    root = Path(__file__).resolve().parents[2] / "telegram_archive"
    assert 'startup_progress.start(config.LOG_DIR / "startup-progress.log")' in (root / "main.py").read_text(encoding="utf-8")
    assert "startup_progress.done()" in (root / "core" / "desktop_mode.py").read_text(encoding="utf-8")
