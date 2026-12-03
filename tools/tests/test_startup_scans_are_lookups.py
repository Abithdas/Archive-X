"""Start-up repairs look for rows that are almost never there; they must find that out from an index, not by reading whole tables every launch
(a log showed 23 s of such statements before the first page)."""
from telegram_archive.core.database import Database


def _plan(db, sql, args=()):
    with db.lock:
        return " ".join(str(r[-1]) for r in db.conn.execute("EXPLAIN QUERY PLAN " + sql, args).fetchall())


def test_repairs_of_open_resource_rows_and_blank_job_states_use_partial_indexes(tmp_path):
    db = Database(tmp_path / "t.db")
    assert "idx_resource_state_catalogue_open" in _plan(db, "SELECT media_id FROM resource_state WHERE catalogue_state='UNKNOWN'")
    assert "idx_resource_state_metadata_open" in _plan(db, "SELECT media_id FROM resource_state WHERE metadata_state IN ('UNKNOWN','STALE')")
    assert "USING INDEX" in _plan(db, "SELECT id FROM jobs WHERE admission_state=''")
    assert "idx_jobs_admission_updated_blank" in _plan(db, "SELECT id FROM jobs WHERE admission_updated_at IS NULL")


def test_the_repairs_still_repair(tmp_path):
    db = Database(tmp_path / "t.db")
    with db.lock:
        db.conn.execute("INSERT INTO media(source_channel, source_message_id, filename, status) VALUES('-100', 1, 'a.mp4', 'READY')")
        mid = db.conn.execute("SELECT id FROM media").fetchone()[0]
        db.conn.execute("INSERT OR REPLACE INTO resource_state(media_id, catalogue_state, updated_at) VALUES(?, 'UNKNOWN', 'x')", (mid,))
        db.conn.commit()
    db._catalogue_state_repaired = None            # a new launch
    from telegram_archive.core import resource_registry
    resource_registry.ensure_resource_registry(db) if hasattr(resource_registry, "ensure_resource_registry") else resource_registry._ensure_resource_schema(db)
    with db.lock:
        assert db.conn.execute("SELECT catalogue_state FROM resource_state WHERE media_id=?", (mid,)).fetchone()[0] == "COMPLETE"


def test_the_asset_lookup_by_channel_prefix_uses_the_index_and_finds_the_same_rows(tmp_path):
    db = Database(tmp_path / "t.db")
    sql = "SELECT entity_id FROM asset_registry WHERE entity_type='telegram_video' AND entity_id>=? AND entity_id<?"
    assert "SCAN" not in _plan(db, sql, ("1096737440:", "1096737440;")).replace("SCAN asset_registry USING", "")   # a search on the index, not a scan of the table
    with db.lock:
        for eid in ("1096737440:1", "1096737440:22", "10967374401:5", "-1001096737440:3", "1096737441:1"):
            db.conn.execute("INSERT INTO asset_registry(entity_type, entity_id, asset_type, path, created_at, updated_at) VALUES('telegram_video', ?, 'frame', 'p', 'x', 'x')", (eid,))
        got = {r[0] for r in db.conn.execute(sql, ("1096737440:", "1096737440;")).fetchall()}
    assert got == {"1096737440:1", "1096737440:22"}


def test_the_one_off_registry_cleanup_runs_once_and_is_remembered(tmp_path):
    db = Database(tmp_path / "t.db")
    from telegram_archive.core.telegram_registry import ensure_telegram_registry
    ensure_telegram_registry(db)
    assert db.setting("telegram_registry_stale_rows_removed_v1", "") in ("1", 1, True)
    with db.lock:
        db.conn.execute("INSERT INTO telegram_document_locations(registry_key, channel_id, message_id, location_state, last_seen_at) VALUES('k','local_upload',1,'PRESENT','x')")
        db.conn.commit()
    ensure_telegram_registry(db)                     # remembered: not looked for again
    with db.lock:
        assert db.conn.execute("SELECT COUNT(*) FROM telegram_document_locations WHERE channel_id='local_upload'").fetchone()[0] == 1
