"""While the front door runs, `watch_history`, `entity_favorites` and `scene_markers` have one writer, Rust (rule 5; Phase 2 step 1): Python's routes hand
every write to `ax-server tool play` (the provider marker import too). Without the front door, or when the tool cannot run, Python writes as before. The Python source
writes the three tables nowhere else, apart from the two moves OWNERSHIP.md names."""
import re
import sqlite3
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[2]
# the newest build: an older one has no `tool play`
EXE = max((p for p in (ROOT / "target" / "release" / "ax-server", ROOT / "target" / "debug" / "ax-server") if p.is_file()),
          key=lambda p: p.stat().st_mtime, default=None)
WRITES = re.compile(r"^\s*(INSERT|REPLACE|UPDATE|DELETE)\b.*\b(watch_history|entity_favorites|scene_markers)\b", re.I | re.S)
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
    # only this table's hand-overs (the opening's own settings writes fall back too, with their own event)
    monkeypatch.setattr(diagnostics, "record_event", lambda **kw: events.append(kw) if kw.get("event") == "play.rust_fallback" else None)
    broken = tmp_path / "not-a-tool"
    broken.write_text("")
    db, here = _db(tmp_path, monkeypatch, broken)
    assert _writes(db) == ANSWERS, "no heart or position is lost"
    assert {e["event"] for e in events} == {"play.rust_fallback"} and len(events) == 4
    assert len(set(here)) == 2


def _marker_writes(db):
    from telegram_archive.core.play_writes import provider_marker, write
    a = write(db, {"op": "marker_add", "media_id": 7, "position": 2.0, "title": "mine", "note": "", "tag": "", "now": NOW})
    b = write(db, {"op": "provider_markers", "media_id": 7, "provider": "tpdb", "now": NOW,
                   "markers": [provider_marker({"position": 5, "title": "p", "note": "", "tag": "", "provider_marker_id": 1})]})
    c = write(db, {"op": "marker_remove", "media_id": 7, "marker_id": 2, "now": NOW})
    d = write(db, {"op": "provider_markers_none", "media_id": 8, "status": "NO_MARKERS", "now": NOW})
    sql = sqlite3.connect(str(db.path))
    try:
        markers = sql.execute("SELECT id, title, source FROM scene_markers ORDER BY id").fetchall()
        sync = sql.execute("SELECT entity_type, status FROM provider_sync_state ORDER BY entity_type").fetchall()
    finally:
        sql.close()
    return [a, b, c, d], markers, sync


MARKERS = ([{"found": True, "id": 1}, {"done": True}, {"done": True}, {"done": True}], [(1, "mine", "local")],
           [("scene_markers:7", "USER_MODIFIED"), ("scene_markers:8", "NO_MARKERS")])


@pytest.mark.skipif(EXE is None, reason="build ax-server first (cargo build -p ax-server)")
def test_with_the_front_door_every_marker_write_is_made_by_rust(tmp_path, monkeypatch):
    db, here = _db(tmp_path, monkeypatch, EXE)
    assert _marker_writes(db) == MARKERS
    assert here == [], f"Python wrote the tables itself: {here}"


def test_without_the_front_door_python_writes_the_markers_as_before(tmp_path, monkeypatch):
    db, here = _db(tmp_path, monkeypatch, None)
    assert _marker_writes(db) == MARKERS
    assert here


def _heart_writes(db):
    from telegram_archive.core.play_writes import write
    out = [write(db, {"op": "video_favorite", "media_id": 7}), write(db, {"op": "video_favorite", "media_id": 70}),
           write(db, {"op": "video_favorites", "media_ids": [70, 7], "favorite": False, "now": NOW})]
    sql = sqlite3.connect(str(db.path))
    try:
        return out, sql.execute("SELECT favorite, updated_at FROM media WHERE id=7").fetchone()
    finally:
        sql.close()


HEARTS = ([{"found": True, "favorite": True}, {"found": False}, {"media_ids": [7]}], (0, NOW))


@pytest.mark.skipif(EXE is None, reason="build ax-server first (cargo build -p ax-server)")
def test_with_the_front_door_every_video_heart_is_set_by_rust(tmp_path, monkeypatch):
    db, _ = _db(tmp_path, monkeypatch, EXE)
    seen = []
    db.conn.set_trace_callback(lambda sql: seen.append(sql) if re.match(r"^\s*UPDATE\s+media\b", sql, re.I) else None)
    assert _heart_writes(db) == HEARTS
    assert seen == [], seen


def test_without_the_front_door_python_sets_the_hearts_as_before(tmp_path, monkeypatch):
    db, _ = _db(tmp_path, monkeypatch, None)
    assert _heart_writes(db) == HEARTS


def test_an_unknown_table_never_reaches_the_sql(tmp_path, monkeypatch):
    db, _ = _db(tmp_path, monkeypatch, None)
    from telegram_archive.core.play_writes import write
    with pytest.raises(ValueError):
        write(db, {"op": "favorite", "entity_type": "x", "table": "media; --", "entity_id": 1, "now": NOW})
    with pytest.raises(ValueError):
        write(db, {"op": "provider_markers_none", "media_id": 1, "status": "SYNCED", "now": NOW})


# The Python files that may still write the two tables: the hand-over's own fallback, and the two moves inside their own transactions.
ALLOWED = {
    "telegram_archive/core/play_writes.py",
    "telegram_archive/core/telegram_identity_migration.py",
    "telegram_archive/engines/entity_identity.py",
}
SQL_WRITE = re.compile(r"\b(INSERT(\s+OR\s+\w+)?\s+INTO|REPLACE\s+INTO|DELETE\s+FROM|UPDATE)\s+(watch_history|entity_favorites|scene_markers)\b", re.I)


def test_no_other_python_code_writes_the_three_tables():
    found = set()
    for p in (ROOT / "telegram_archive").rglob("*.py"):
        rel = p.relative_to(ROOT).as_posix()
        if "/tests/" in rel:
            continue
        if SQL_WRITE.search(p.read_text(encoding="utf-8", errors="replace")):
            found.add(rel)
    assert found == ALLOWED, f"writers of watch_history / entity_favorites / scene_markers outside the list: {sorted(found - ALLOWED)}; gone: {sorted(ALLOWED - found)}"


def test_no_other_python_code_sets_a_video_heart():
    """The `favorite` column of `media` is Rust's: only the hand-over's fallback sets it (row copies carry it along)."""
    found = set()
    sets = re.compile(r"UPDATE\s+media\s+SET[^\"']*\bfavorite\s*=", re.I)
    for p in (ROOT / "telegram_archive").rglob("*.py"):
        rel = p.relative_to(ROOT).as_posix()
        if "/tests/" not in rel and sets.search(p.read_text(encoding="utf-8", errors="replace")):
            found.add(rel)
    assert found == {"telegram_archive/core/play_writes.py"}, sorted(found)
