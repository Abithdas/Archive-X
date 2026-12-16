"""While the front door runs, `watch_history` and `entity_favorites` have one writer, Rust (rule 5; Phase 2 step 1): Python's routes hand
every write to `ax-server tool play`. Without the front door, or when the tool cannot run, Python writes as before. The Python source
writes the two tables nowhere else, apart from the two moves OWNERSHIP.md names."""
import re
import sqlite3
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[2]
# the newest build: an older one has no `tool play`
EXE = max((p for p in (ROOT / "target" / "release" / "ax-server", ROOT / "target" / "debug" / "ax-server") if p.is_file()),
          key=lambda p: p.stat().st_mtime, default=None)
WRITES = re.compile(r"^\s*(INSERT|REPLACE|UPDATE|DELETE)\b.*\b(watch_history|entity_favorites)\b", re.I | re.S)
NOW = "2026-01-01T00:00:00+00:00"


def _db(tmp_path, monkeypatch, tool):
    from telegram_archive.core.database import Database
    if tool:
        monkeypatch.setenv("ARCHIVE_X_PROXY_KEY", "0123456789abcdef0123456789abcdef")
        monkeypatch.setenv("ARCHIVE_X_RUST_TOOL", str(tool))
    else:
        monkeypatch.delenv("ARCHIVE_X_PROXY_KEY", raising=False)
    db = Database(tmp_path / "p.db")
    db.conn.execute("INSERT INTO media(id,source_channel,source_message_id) VALUES(7,'-1001',5)")
    db.conn.execute("INSERT INTO performers(id,name) VALUES(3,'A')")
    db.conn.commit()
    here = []
    db.conn.set_trace_callback(lambda sql: here.append(sql) if WRITES.match(sql) else None)
    return db, here


def _rows(db):
    c = sqlite3.connect(str(db.path))
    try:
        return (c.execute("SELECT media_id, position, play_count, completed FROM watch_history").fetchall(),
                c.execute("SELECT entity_type, entity_id FROM entity_favorites").fetchall())
    finally:
        c.close()


def _writes(db):
    from telegram_archive.core.play_writes import write
    a = write(db, {"op": "progress", "channel": "-1001", "message": 5, "position": 595.0, "duration": 600.0, "delta": 2.0, "now": NOW})
    b = write(db, {"op": "progress", "channel": "-1001", "message": 9, "position": 1.0, "duration": 600.0, "delta": 1.0, "now": NOW})
    c = write(db, {"op": "favorite", "entity_type": "performer", "table": "performers", "entity_id": 3, "now": NOW})
    d = write(db, {"op": "favorite", "entity_type": "performer", "table": "performers", "entity_id": 4, "now": NOW})
    return [a, b, c, d]


ANSWERS = [{"stored": True, "completed": True}, {"stored": False}, {"found": True, "favorite": True}, {"found": False}]


@pytest.mark.skipif(EXE is None, reason="build ax-server first (cargo build -p ax-server)")
def test_with_the_front_door_every_write_is_made_by_rust(tmp_path, monkeypatch):
    db, here = _db(tmp_path, monkeypatch, EXE)
    assert _writes(db) == ANSWERS
    assert _rows(db) == ([(7, 595.0, 1, 1)], [("performer", 3)])
    assert here == [], f"Python wrote the tables itself: {here}"


def test_without_the_front_door_python_writes_as_before(tmp_path, monkeypatch):
    db, here = _db(tmp_path, monkeypatch, None)
    assert _writes(db) == ANSWERS
    assert _rows(db) == ([(7, 595.0, 1, 1)], [("performer", 3)])
    # (the trace repeats a statement once for each trigger it fires)
    assert sorted({s.split("(")[0] for s in here}) == ["INSERT INTO entity_favorites", "INSERT INTO watch_history"], here


def test_when_the_tool_cannot_run_python_writes_and_says_so(tmp_path, monkeypatch):
    events = []
    import telegram_archive.core.diagnostics as diagnostics
    monkeypatch.setattr(diagnostics, "record_event", lambda **kw: events.append(kw))
    broken = tmp_path / "not-a-tool"
    broken.write_text("")
    db, here = _db(tmp_path, monkeypatch, broken)
    assert _writes(db) == ANSWERS, "no heart or position is lost"
    assert {e["event"] for e in events} == {"play.rust_fallback"} and len(events) == 4
    assert len(set(here)) == 2


def test_an_unknown_table_never_reaches_the_sql(tmp_path, monkeypatch):
    db, _ = _db(tmp_path, monkeypatch, None)
    from telegram_archive.core.play_writes import write
    with pytest.raises(ValueError):
        write(db, {"op": "favorite", "entity_type": "x", "table": "media; --", "entity_id": 1, "now": NOW})


# The Python files that may still write the two tables: the hand-over's own fallback, and the two moves inside their own transactions.
ALLOWED = {
    "telegram_archive/core/play_writes.py",
    "telegram_archive/core/telegram_identity_migration.py",
    "telegram_archive/engines/entity_identity.py",
}
SQL_WRITE = re.compile(r"\b(INSERT(\s+OR\s+\w+)?\s+INTO|REPLACE\s+INTO|DELETE\s+FROM|UPDATE)\s+(watch_history|entity_favorites)\b", re.I)


def test_no_other_python_code_writes_the_two_tables():
    found = set()
    for p in (ROOT / "telegram_archive").rglob("*.py"):
        rel = p.relative_to(ROOT).as_posix()
        if "/tests/" in rel:
            continue
        if SQL_WRITE.search(p.read_text(encoding="utf-8", errors="replace")):
            found.add(rel)
    assert found == ALLOWED, f"writers of watch_history / entity_favorites outside the list: {sorted(found - ALLOWED)}; gone: {sorted(ALLOWED - found)}"
