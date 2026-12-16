"""While the front door runs, `web_sessions` has one writer, Rust (rule 5; Phase 2.5 step 4): Python's `SessionStore` hands every write
to `ax-server tool sessions`. Without the front door, or when the tool cannot run, Python writes as before."""
import re
import sqlite3
import time
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[2]
# the newest build: an older one has no `tool sessions`
EXE = max((p for p in (ROOT / "target" / "release" / "ax-server", ROOT / "target" / "debug" / "ax-server") if p.is_file()),
          key=lambda p: p.stat().st_mtime, default=None)
WRITES = re.compile(r"^\s*(INSERT|REPLACE|UPDATE|DELETE)\b.*\bweb_sessions\b", re.I | re.S)


def _store(tmp_path, monkeypatch, tool):
    from telegram_archive.core.auth import SessionStore
    from telegram_archive.core.database import Database
    if tool:
        monkeypatch.setenv("ARCHIVE_X_PROXY_KEY", "0123456789abcdef0123456789abcdef")
        monkeypatch.setenv("ARCHIVE_X_RUST_TOOL", str(tool))
    else:
        monkeypatch.delenv("ARCHIVE_X_PROXY_KEY", raising=False)
    db = Database(tmp_path / "s.db")
    here = []
    db.conn.set_trace_callback(lambda sql: here.append(sql) if WRITES.match(sql) else None)
    return SessionStore(db), db, here


def _rows(db):
    c = sqlite3.connect(str(db.path))
    try:
        return c.execute("SELECT token_hash, username, expires FROM web_sessions ORDER BY username").fetchall()
    finally:
        c.close()


@pytest.mark.skipif(EXE is None, reason="build ax-server first (cargo build -p ax-server)")
def test_with_the_front_door_every_session_write_is_made_by_rust(tmp_path, monkeypatch):
    store, db, here = _store(tmp_path, monkeypatch, EXE)
    a = store.create("me")
    b = store.create("you")
    rows = _rows(db)
    assert [(r[0], r[1]) for r in rows] == [(store._hash(a), "me"), (store._hash(b), "you")]
    assert store.get(a)["username"] == "me"
    # a refresh slides the stored expiry forward (in the background)
    before = rows[0][2]
    store.sessions[a]["saved"] = 0
    store.get(a)
    for _ in range(100):
        if _rows(db)[0][2] > before:
            break
        time.sleep(0.05)
    assert _rows(db)[0][2] > before
    store.destroy(a)
    assert [r[1] for r in _rows(db)] == ["you"]
    assert store.get(a) is None
    store.destroy_all()
    assert _rows(db) == []
    assert here == [], f"Python wrote the table itself: {here}"


@pytest.mark.skipif(EXE is None, reason="build ax-server first (cargo build -p ax-server)")
def test_a_slide_never_brings_back_an_ended_session(tmp_path, monkeypatch):
    store, db, here = _store(tmp_path, monkeypatch, EXE)
    a = store.create("me")
    store.get(a)
    sqlite3.connect(str(db.path)).execute("DELETE FROM web_sessions").connection.commit()   # ended by the front door's sign-out
    store._slide(a, time.time() + 3600)
    assert _rows(db) == []
    assert store.get(a) is None and here == []


def test_without_the_front_door_python_writes_as_before(tmp_path, monkeypatch):
    store, db, here = _store(tmp_path, monkeypatch, None)
    a = store.create("me")
    store.destroy(a)
    assert _rows(db) == [] and [s.split()[0] for s in here] == ["DELETE", "INSERT", "DELETE"], here   # the start-up prune, then the two


def test_when_the_tool_cannot_run_python_writes_and_says_so(tmp_path, monkeypatch):
    events = []
    import telegram_archive.core.diagnostics as diagnostics
    # only this table's hand-overs (the opening's own settings writes fall back too, with their own event)
    monkeypatch.setattr(diagnostics, "record_event", lambda **kw: events.append(kw) if kw.get("event") == "sessions.rust_fallback" else None)
    broken = tmp_path / "not-a-tool"
    broken.write_text("")
    store, db, here = _store(tmp_path, monkeypatch, broken)
    a = store.create("me")
    assert [r[1] for r in _rows(db)] == ["me"], "the session is not lost"
    store.destroy_all()
    assert _rows(db) == [], "nor is a password change"
    assert {e["event"] for e in events} == {"sessions.rust_fallback"} and len(events) >= 2
    assert a and len(here) >= 2
