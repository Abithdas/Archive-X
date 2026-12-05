"""Telemetry never freezes its caller on a busy write lock, reads skip the lock, and the bundle carries a database health snapshot."""
import json, os, sys, tempfile, threading, time
from pathlib import Path
os.environ.update(ARCHIVE_X_DATA_DIR=tempfile.mkdtemp(prefix="axdbw_"))
sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
import pytest  # noqa: E402
from telegram_archive.core.database import Database  # noqa: E402
from telegram_archive.core import db_maintenance as dm  # noqa: E402


@pytest.fixture()
def db(tmp_path):
    d = Database(tmp_path / "a.db")
    yield d
    d.close()


def _hold(db, seconds):
    ready, done = threading.Event(), threading.Event()
    def run():
        with db.lock:
            ready.set(); done.wait(seconds)
    t = threading.Thread(target=run, daemon=True); t.start(); ready.wait(2)
    return done, t


def test_telemetry_gives_up_quickly_when_the_write_lock_is_busy(db):
    done, t = _hold(db, 5)
    start = time.monotonic()
    assert db.set_job_transfer_telemetry("j1", {"stage": "sending"}) is False
    assert time.monotonic() - start < 2
    done.set(); t.join()
    assert db.set_job_transfer_telemetry("j1", {"stage": "sending"}) is True


def test_telemetry_throttle_is_decided_without_the_lock(db):
    assert db.set_job_transfer_telemetry("j2", {"stage": "a", "bytes_done": 1}) is True
    done, t = _hold(db, 5)
    start = time.monotonic()
    assert db.set_job_transfer_telemetry("j2", {"stage": "a", "bytes_done": 2}) is False   # throttled: no lock wait at all
    assert time.monotonic() - start < 0.1
    done.set(); t.join()


def test_telemetry_merges_and_reads_without_the_write_lock(db):
    db.set_job_transfer_telemetry("j3", {"stage": "a", "file_name": "x.mp4", "bytes_done": 5}, min_interval=0)
    time.sleep(0.3)
    db.set_job_transfer_telemetry("j3", {"bytes_total": 9}, min_interval=0)
    done, t = _hold(db, 5)
    got = db.get_job_transfer_telemetry(["j3"])["j3"]
    assert got["bytes_done"] == 5 and got["bytes_total"] == 9
    done.set(); t.join()


def test_job_reads_do_not_wait_for_the_write_lock(db):
    db.set_job_checkpoint("jx", stage="s", item_id="1") if hasattr(db, "set_job_checkpoint") else None
    done, t = _hold(db, 5)
    start = time.monotonic()
    db.jobs(); db.get_job_checkpoint("jx"); db.active_jobs()
    assert time.monotonic() - start < 2
    done.set(); t.join()


def test_health_snapshot_lists_tables_without_the_write_lock(db):
    done, t = _hold(db, 5)
    snap = dm.health_snapshot(db)
    done.set(); t.join()
    assert snap["journal_mode"] == "wal" and snap["pragmas"]["page_count"] > 0
    names = {x["table"] for x in snap["tables"]}
    assert "jobs" in names or snap["tables_total"] > 40
    json.dumps(snap)


def test_health_snapshot_stops_at_its_time_budget(db):
    snap = dm.health_snapshot(db, max_seconds=-1)
    # even with no time left, every table still has its instant row estimate; only the exact counts are skipped
    assert snap["tables"] and all("max_rowid" in t for t in snap["tables"])
    assert len(snap["tables_not_counted_in_time"]) == snap["tables_total"]


def test_health_snapshot_estimates_which_tables_are_fat(db):
    with db.lock:
        db.conn.executemany("INSERT INTO settings(key,value) VALUES(?,?)", [(f"k{i}", "x" * 5000) for i in range(300)])
        db.conn.commit()
    snap = dm.health_snapshot(db)
    row = next(t for t in snap["tables"] if t["table"] == "settings")
    assert row["rows"] >= 300 and row["avg_row_bytes"] >= 5000 and row["approx_bytes"] >= 5000 * 300
    assert snap["tables"][0]["table"] == "settings"        # the fattest table comes first
