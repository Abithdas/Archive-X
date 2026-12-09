"""A login session ended in the table ends everywhere (Phase 2.5 of docs/rust-migration-plan.md, step 1).

The Rust front door is going to end and slide sessions in `web_sessions` itself. Python's SessionStore keeps a memory copy, which used to
be the authority once a session had been seen: a session removed from the table by another process stayed valid in Python until it
expired. Now every lookup asks the table, and the memory copy only carries the expiry slid forward since the last write."""
import sqlite3
import time


def _store(tmp_path):
    from telegram_archive.core.auth import SessionStore
    from telegram_archive.core.database import Database
    db = Database(tmp_path / "a.db")
    return db, SessionStore(db)


def test_a_session_removed_by_another_process_ends(tmp_path):
    db, store = _store(tmp_path)
    token = store.create("admin")
    assert store.get(token)["username"] == "admin"            # now in the memory copy
    other = sqlite3.connect(tmp_path / "a.db")                 # another process: the front door's own connection
    other.execute("DELETE FROM web_sessions")
    other.commit()
    assert store.get(token) is None
    assert token not in store.sessions


def test_a_session_created_by_another_process_is_accepted(tmp_path):
    db, store = _store(tmp_path)
    other = sqlite3.connect(tmp_path / "a.db")
    other.execute("INSERT INTO web_sessions(token_hash,username,expires) VALUES(?,?,?)", (store._hash("from-rust"), "admin", time.time() + 60))
    other.commit()
    assert store.get("from-rust")["username"] == "admin"


def test_the_expiry_still_slides_between_writes(tmp_path):
    db, store = _store(tmp_path)
    token = store.create("admin")
    other = sqlite3.connect(tmp_path / "a.db")
    other.execute("UPDATE web_sessions SET expires=?", (time.time() + 5,))   # the table is behind the memory copy
    other.commit()
    entry = store.get(token)
    from telegram_archive import config
    assert entry["expires"] > time.time() + config.SESSION_TTL_SECONDS - 5, "the use slides it forward"
    assert store.get(token) is not None


def test_an_expired_session_ends_even_with_a_row(tmp_path):
    db, store = _store(tmp_path)
    other = sqlite3.connect(tmp_path / "a.db")
    other.execute("INSERT INTO web_sessions(token_hash,username,expires) VALUES(?,?,?)", (store._hash("old"), "admin", time.time() - 1))
    other.commit()
    assert store.get("old") is None


def test_an_unreadable_table_falls_back_to_the_memory_copy(tmp_path, monkeypatch):
    db, store = _store(tmp_path)
    token = store.create("admin")
    monkeypatch.setattr(store, "_db_row", lambda t: False)
    assert store.get(token)["username"] == "admin"
