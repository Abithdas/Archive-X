"""The channel-ID repair rewrites stored cache paths inside SQLite (only the rows that carry the old folder), instead of reading whole tables into Python under the lock."""
from telegram_archive.core.database import Database
from telegram_archive.core.telegram_identity_migration import _rewrite_cache_paths


def test_only_old_folder_paths_are_rewritten(tmp_path):
    db = Database(tmp_path / "t.db")
    with db.lock:
        db.conn.executemany(
            "INSERT INTO timeline_preview_cache (source_channel, video_message_id, path, status, updated_at, frames_path) VALUES ('c',?,?,'ready','now',?)", [
                (1, "/x/123/b.jpg", "C:\\cache\\123\\a.jpg"),
                (2, "/x/999/b.jpg", None),
                (3, "/x/1234/b.jpg", None),
            ])
        db.conn.commit()
    stats: dict = {}
    _rewrite_cache_paths(db, "123", "-100123", stats)
    with db.lock:
        rows = {r[0]: (r[1], r[2]) for r in db.conn.execute("SELECT video_message_id, frames_path, path FROM timeline_preview_cache")}
    assert rows[1] == ("C:\\cache\\-100123\\a.jpg", "/x/-100123/b.jpg")
    assert rows[2] == (None, "/x/999/b.jpg")
    assert rows[3] == (None, "/x/1234/b.jpg")
    assert stats["cache_paths_rekeyed"] == 2


def test_done_once_and_remembered(tmp_path):
    db = Database(tmp_path / "t.db")
    with db.lock:
        db.conn.execute("INSERT INTO timeline_preview_cache (source_channel, video_message_id, path, status, updated_at) VALUES ('c',1,'/x/123/b.jpg','ready','now')")
        db.conn.commit()
    _rewrite_cache_paths(db, "123", "-100123", {})
    with db.lock:
        db.conn.execute("UPDATE timeline_preview_cache SET path='/x/123/again.jpg'")
        db.conn.commit()
    stats: dict = {}
    _rewrite_cache_paths(db, "123", "-100123", stats)           # already done for this channel: no second scan
    with db.lock:
        assert db.conn.execute("SELECT path FROM timeline_preview_cache").fetchone()[0] == "/x/123/again.jpg"
    assert not stats


def test_path_changes_do_not_run_the_library_ready_refresh_but_state_changes_do(tmp_path):
    db = Database(tmp_path / "t.db")
    with db.lock:
        triggers = {r[0]: r[1] for r in db.conn.execute("SELECT name, sql FROM sqlite_master WHERE type='trigger' AND name LIKE 'ax_lr_%'")}
    assert "ax_lr_asset_registry_update" not in triggers and "ax_lr_timeline_preview_cache_update" not in triggers
    for name in ("ax_lr_asset_registry_update_scoped", "ax_lr_timeline_preview_cache_update_scoped"):
        sql = triggers[name]
        assert " UPDATE OF " in sql and "path" not in sql.split(" ON ")[0]
    assert "frames_path" not in triggers["ax_lr_timeline_preview_cache_update_scoped"].split(" BEGIN ")[0]
    assert "state" in triggers["ax_lr_asset_registry_update_scoped"].split(" BEGIN ")[0]


def test_resource_state_refresh_runs_for_state_changes_not_for_timestamps(tmp_path):
    db = Database(tmp_path / "t.db")
    with db.lock:
        names = {r[0] for r in db.conn.execute("SELECT name FROM sqlite_master WHERE type='trigger' AND name LIKE 'ax_lr_resource_state%'")}
        assert "ax_lr_resource_state_update" not in names and "ax_lr_resource_state_update_scoped" in names
        db.conn.execute("INSERT INTO media(source_channel, source_message_id, filename, status) VALUES('-100', 1, 'a.mp4', 'READY')")
        mid = db.conn.execute("SELECT id FROM media").fetchone()[0]
        db.conn.execute("INSERT INTO resource_state(media_id, updated_at) VALUES(?, 'x')", (mid,))
        # a sentinel row proves whether the refresh ran: the refresh deletes and re-evaluates the video's row
        db.conn.execute("INSERT OR REPLACE INTO ax_library_ready(media_id, source_channel) VALUES(?, 'sentinel')", (mid,))
        db.conn.execute("UPDATE resource_state SET updated_at='y', last_reason='z' WHERE media_id=?", (mid,))
        assert db.conn.execute("SELECT source_channel FROM ax_library_ready WHERE media_id=?", (mid,)).fetchone()[0] == "sentinel"
        db.conn.execute("UPDATE resource_state SET snapshot_state='READY' WHERE media_id=?", (mid,))
        row = db.conn.execute("SELECT source_channel FROM ax_library_ready WHERE media_id=?", (mid,)).fetchone()
        assert row is None or row[0] != "sentinel"
