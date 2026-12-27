"""While the front door runs, the `settings` table has one writer, Rust (rule 5; Phase 2 step 4): `Database.set_setting` and Python's
other runtime writes of the table hand their rows to `ax-server tool settings`. Without the front door, or when the tool cannot answer,
Python writes as before. The Python source writes the table nowhere else, apart from the steps OWNERSHIP.md names."""
import re
import sqlite3
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[2]
EXE = max((p for p in (ROOT / "target" / "release" / "ax-server", ROOT / "target" / "debug" / "ax-server") if p.is_file()),
          key=lambda p: p.stat().st_mtime, default=None)
WRITES = re.compile(r"^\s*(INSERT|REPLACE|UPDATE|DELETE)\b.*\bsettings\b", re.I | re.S)


def _db(tmp_path, monkeypatch, tool):
    from telegram_archive import config
    from telegram_archive.core import rust_writer
    from telegram_archive.core.database import Database
    monkeypatch.setattr(config, "SECRETS_PATH", tmp_path / "credentials.json")
    monkeypatch.setattr(config, "METADATA_KEYS_PATH", tmp_path / "provider_keys.json")
    monkeypatch.setenv("ARCHIVE_X_ENCRYPTION_KEY", "settings-written-by-rust-key-0123456789")
    db = Database(tmp_path / "s.db")   # opened first: the opening writes the table itself, before any front door runs
    if tool:
        monkeypatch.setenv("ARCHIVE_X_PROXY_KEY", "0123456789abcdef0123456789abcdef")
        monkeypatch.setenv("ARCHIVE_X_RUST_TOOL", str(tool))
    else:
        monkeypatch.delenv("ARCHIVE_X_PROXY_KEY", raising=False)
    server = rust_writer._Server()
    monkeypatch.setattr(rust_writer, "_SERVER", server)
    here = []
    db.conn.set_trace_callback(lambda sql: here.append(sql) if WRITES.match(sql) and "data_versions" not in sql else None)
    return db, here, server


def _row(db, key):
    c = sqlite3.connect(str(db.path))
    try:
        row = c.execute("SELECT value FROM settings WHERE key=?", (key,)).fetchone()
        return row[0] if row else None
    finally:
        c.close()


def _writes(db):
    db.set_setting("theme", {"a": [1, 2.5, "é"]})
    db.conn.execute("INSERT INTO settings(key,value) VALUES('telegram_api_hash','\"old\"')")   # an old row of a secret, uncommitted
    db.set_setting("telegram_api_hash", "new")
    from telegram_archive.core import settings_writes
    settings_writes.remove(db, "theme", "missing")
    db.set_setting("job_state:j", {"done": 1})
    return _row(db, "theme"), _row(db, "telegram_api_hash"), _row(db, "job_state:j"), db.setting("telegram_api_hash")


EXPECTED = (None, None, '{"done": 1}', "new")


@pytest.mark.skipif(EXE is None, reason="build ax-server first (cargo build -p ax-server)")
def test_with_the_front_door_every_settings_row_is_written_by_rust(tmp_path, monkeypatch):
    db, here, server = _db(tmp_path, monkeypatch, EXE)
    try:
        assert _writes(db) == EXPECTED
        # the uncommitted INSERT is the test's own; nothing else was written by Python
        assert [s for s in here if "telegram_api_hash','\"old\"'" not in s] == [], here
        assert server.proc is not None, "one long-lived process served them"
    finally:
        server.stop()


def test_without_the_front_door_python_writes_as_before(tmp_path, monkeypatch):
    db, here, _ = _db(tmp_path, monkeypatch, None)
    assert _writes(db) == EXPECTED
    assert len(here) >= 4


def test_when_the_tool_cannot_run_python_writes_and_says_so(tmp_path, monkeypatch):
    events = []
    import telegram_archive.core.diagnostics as diagnostics
    monkeypatch.setattr(diagnostics, "record_event", lambda **kw: events.append(kw))
    broken = tmp_path / "not-a-tool"
    broken.write_text("")
    db, _, server = _db(tmp_path, monkeypatch, broken)
    assert _writes(db) == EXPECTED, "no setting is lost"
    assert {e["event"] for e in events} == {"settings.rust_fallback"} and len(events) == 4
    server.stop()


# Python files that may still write the table: the hand-over's fallback, the opening of the database (database.py, its secret and
# assistant-key migrations), the engine schema step that notes the Library-readiness table done, and the channel-id repair.
ALLOWED = {
    "telegram_archive/core/settings_writes.py",
    "telegram_archive/core/database.py",
    "telegram_archive/ai/ai_persistence.py",
    "telegram_archive/core/library_ready.py",
    "telegram_archive/core/telegram_identity_migration.py",
}
SQL_WRITE = re.compile(r"\b(INSERT(\s+OR\s+\w+)?\s+INTO|REPLACE\s+INTO|DELETE\s+FROM|UPDATE)\s+settings\b", re.I)
# In database.py only the opening's own steps may write the table (every function named here runs inside `Database()`).
OPENING = {"_repair_ambiguous_title_mappings", "_rebuild_search_indexes", "_load_persistent_metadata_keys", "_migrate_secret_settings"}


def test_no_other_python_code_writes_the_table():
    found = set()
    for p in (ROOT / "telegram_archive").rglob("*.py"):
        rel = p.relative_to(ROOT).as_posix()
        if "/tests/" not in rel and SQL_WRITE.search(p.read_text(encoding="utf-8", errors="replace")):
            found.add(rel)
    assert found == ALLOWED, f"writers of settings outside the list: {sorted(found - ALLOWED)}; gone: {sorted(ALLOWED - found)}"
    current, where = None, set()
    for line in (ROOT / "telegram_archive" / "core" / "database.py").read_text(encoding="utf-8").splitlines():
        m = re.match(r"\s{4}def (\w+)\(", line)
        if m:
            current = m.group(1)
        if SQL_WRITE.search(line):
            where.add(current)
    assert where <= OPENING, f"database.py writes settings outside its opening: {sorted(where - OPENING)}"
