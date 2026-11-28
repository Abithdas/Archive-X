"""Which artwork is still to be fetched is worked out in short holds of the database lock (one 11.7 s hold froze the app in the field)."""
from telegram_archive.core.database import Database
from telegram_archive.engines import asset_prefetch as ap


def _db(tmp_path, performers=450):
    db = Database(tmp_path / "a.db")
    with db.lock:
        for i in range(1, performers + 1):
            db.conn.execute("INSERT INTO performers (id, name, image) VALUES (?,?,?)", (i, f"P{i}", f"https://img.example/p{i}.jpg"))
        db.conn.execute("INSERT INTO studios (id, name, image) VALUES (1,'S1','https://img.example/s1.jpg')")
        db.conn.execute("INSERT INTO performer_image_cache (performer_id, url, data, updated_at) VALUES (2,'https://img.example/p2.jpg',x'FF','2026-01-01')")      # already cached
        db.conn.execute("UPDATE performers SET image_locked=1 WHERE id=3")                                                            # locked: left alone
        db.conn.execute("UPDATE performers SET image='' WHERE id=4")                                                                  # no picture to fetch
        db.conn.commit()
    return db


def test_pending_artwork_in_id_order_with_a_limit_and_without_the_cached_locked_or_empty(tmp_path):
    db = _db(tmp_path)
    performers, studios = ap._pending_assets(db, 1000)
    assert [r["id"] for r in performers] == [1] + list(range(5, 451)) and [r["id"] for r in studios] == [1]
    performers, studios = ap._pending_assets(db, 3)
    assert [r["id"] for r in performers] == [1, 5, 6] and studios == []
    assert ap.needs_prefetch(db) is True


def test_a_url_that_failed_recently_is_skipped_and_the_table_is_read_in_batches(tmp_path, monkeypatch):
    db = _db(tmp_path)
    monkeypatch.setattr(ap, "_recent_failures", {("performer", 1, "https://img.example/p1.jpg"): __import__("time").monotonic()})
    holds = []
    real = db.lock

    class Counting:
        def __enter__(self): holds.append(1); return real.__enter__()
        def __exit__(self, *a): return real.__exit__(*a)
        def __getattr__(self, name): return getattr(real, name)
    monkeypatch.setattr(db, "lock", Counting(), raising=False)
    performers, _ = ap._pending_assets(db, 1000)
    assert 1 not in [r["id"] for r in performers] and len(performers) == 446
    assert len(holds) >= 3                                         # 450 rows / 200 per batch: several short holds, not one long one
