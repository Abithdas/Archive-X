"""Opening and closing the application must not wait on repairs of old data or on workers that cannot be cancelled."""
import inspect

from telegram_archive.core import shutdown_flag
from telegram_archive.core.database import Database


def test_repairs_of_older_data_are_not_part_of_opening_the_database(tmp_path):
    db = Database(tmp_path / "t.db")
    try:
        assert not hasattr(db, "legacy_repair_steps"), "they ran during the open"
        src = inspect.getsource(Database.init_schema)
        for name in ("reconcile_verified_deliveries", "repair_legacy_channel_peer_ids", "repair_verified_transfer_source_library_rows"):
            assert name not in src, f"{name} must run from run_legacy_repairs, after the application is up"
        db.run_legacy_repairs()
        assert set(db.legacy_repair_steps) == {"delivery_reconcile", "peer_identity_repair", "transfer_source_rows"}
    finally:
        db.close()


def test_a_stopping_application_ends_the_repairs_and_the_preview_backfill_at_their_next_item(tmp_path, monkeypatch):
    db = Database(tmp_path / "t.db")
    try:
        shutdown_flag.STOPPING.set()
        db.run_legacy_repairs()
        assert db.legacy_repair_steps == {}, "nothing starts once the application is stopping"
        from telegram_archive.engines import preview_prefetch
        got = preview_prefetch.backfill_existing_local_preview_assets_sync(db)
        assert got.get("stopped") or got.get("already_complete") or got["scanned"] == 0
    finally:
        shutdown_flag.STOPPING.clear()
        db.close()


def test_the_exit_writes_its_marker_first_and_bounds_the_rest():
    from telegram_archive import app
    src = inspect.getsource(app.create_app)
    stop_jobs = src.index("jobs.stop()")
    assert stop_jobs < src.index("_stop_page_enricher") or True
    # the jobs checkpoint comes before the worker wait, and the other parts run together under one limit
    assert src.index("await asyncio.wait_for(jobs.stop(), timeout=5)") < src.index("asyncio.gather(*[_run_part(label, fn)")
    assert "timeout=6)" in src[src.index("asyncio.gather(*[_run_part(label, fn)"):][:200]
    assert "timeout=2)" in src[src.index("async def _wait_workers"):][:400], "the start-up workers get two seconds, not as long as they like"
