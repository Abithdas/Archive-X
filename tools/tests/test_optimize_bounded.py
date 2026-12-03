"""The statistics refresh never holds the shared database lock for long."""
import os, sys, tempfile, threading, sqlite3, time
from pathlib import Path
from types import SimpleNamespace
os.environ.update(ARCHIVE_X_DATA_DIR=tempfile.mkdtemp(prefix="axopt_"))
sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from telegram_archive.core import db_maintenance as dm  # noqa: E402


def _db():
    c = sqlite3.connect(":memory:", check_same_thread=False)
    c.execute("create table t(a,b)"); c.execute("create index i on t(a)")
    c.executemany("insert into t values(?,?)", [(i % 7, i) for i in range(5000)])
    return SimpleNamespace(conn=c, lock=threading.RLock())


def test_optimize_finishes_and_releases_the_lock():
    db = _db()
    assert dm.optimize(db) is True
    assert db.lock.acquire(timeout=1)
    db.lock.release()


def test_optimize_is_cut_short_after_the_deadline(monkeypatch):
    db = _db()
    monkeypatch.setattr(dm, "OPTIMIZE_MAX_HOLD_SECONDS", -1.0)
    monkeypatch.setattr(dm.time, "monotonic", lambda: 10 ** 9)
    assert dm.optimize(db) is False
    assert db.lock.acquire(timeout=1)
    db.lock.release()


def test_optimize_gives_up_when_the_lock_is_busy(monkeypatch):
    db = _db()
    held = threading.Event(); done = threading.Event()
    def hold():
        with db.lock:
            held.set(); done.wait(8)
    threading.Thread(target=hold, daemon=True).start(); held.wait()
    class Fast:
        def __init__(s, lock): s.lock, s.conn = SimpleNamespace(acquire=lambda timeout: lock.acquire(timeout=0.1), release=lock.release), db.conn
    assert dm.optimize(Fast(db.lock)) is False
    done.set()
