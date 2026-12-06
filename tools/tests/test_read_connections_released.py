"""A read connection belongs to the thread that opened it and must go when the thread does.

They were also kept in a set on the database, so every finished worker thread (each job makes its own pool) left its connection open for good:
about 150 MB each on a mid-sized database, tens of GB over a long session.
"""
import concurrent.futures as cf
import gc

from telegram_archive.core.database import Database


def _read(db):
    with db.reading_unfiltered() as conn:
        conn.execute("SELECT COUNT(*) FROM media").fetchone()


def test_connections_of_finished_threads_are_closed(tmp_path):
    db = Database(tmp_path / "t.db")
    try:
        for _ in range(4):
            with cf.ThreadPoolExecutor(6) as pool:
                list(pool.map(lambda _: _read(db), range(6)))
        gc.collect()
        assert len(db._read_conns) <= 1, f"{len(db._read_conns)} read connections are still open after their threads ended"
    finally:
        db.close()


def test_closing_the_database_closes_the_live_ones_and_a_thread_can_read_again(tmp_path):
    db = Database(tmp_path / "t.db")
    try:
        _read(db)
        db._close_read_connections()
        _read(db)   # the same thread opens a new one rather than using the closed one
    finally:
        db.close()
