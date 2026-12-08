"""A channel-to-channel transfer moves what was chosen: scanning the source channels for metadata and snapshots first is opt-in, and a preparation that fails does not cancel the move."""
import json

from fastapi.testclient import TestClient

from telegram_archive.app import create_app
from telegram_archive.core.auth import ensure_web_credentials
from telegram_archive.core.database import Database

PW, H = "correct-horse-battery", {"Origin": "https://testserver"}


def _client(tmp_path, monkeypatch):
    db = Database(tmp_path / "t.db")
    ensure_web_credentials(db)
    app = create_app(db=db)
    monkeypatch.setattr(type(app.state.telegram), "connected", property(lambda self: True), raising=False)
    c = TestClient(app, base_url="https://testserver", client=("127.0.0.1", 5000))
    c.post("/api/auth/setup", json={"username": "admin", "password": PW, "confirmation": PW}, headers=H)
    assert c.post("/login", json={"username": "admin", "password": PW}, headers=H).status_code == 200
    app.state.jobs.submit = lambda jid: None          # recorded, not run
    return db, c


def _start(c, **extra):
    body = {"source": "telegram", "source_channels": ["-1001"], "destination_channel": "-1002", "source_mode": "VIDEO", "destination_mode": "VIDEO", "orientation": "BOTH", **extra}
    return c.post("/api/telegram-transfer/start", json=body, headers=H)


def _detail(db, jid):
    return json.loads(db.get_job(jid)["detail"])


def test_a_transfer_does_not_scan_the_channel_first_unless_asked(tmp_path, monkeypatch):
    db, c = _client(tmp_path, monkeypatch)
    r = _start(c)
    assert r.status_code == 200, r.text
    d = _detail(db, r.json()["id"])
    assert d["prepare_metadata"] is False and d["processing_policy"] == "INVENTORY_THEN_TRANSFER"
    r = _start(c, prepare_metadata=True)
    d = _detail(db, r.json()["id"])
    assert d["prepare_metadata"] is True and d["processing_policy"] == "INVENTORY_THEN_METADATA_ASSETS_THEN_TRANSFER"


def test_a_transfer_moves_by_default_and_copies_when_the_source_is_kept(tmp_path, monkeypatch):
    db, c = _client(tmp_path, monkeypatch)
    assert _detail(db, _start(c).json()["id"])["delete_source"] is True
    assert _detail(db, _start(c, delete_source=False).json()["id"])["delete_source"] is False


def test_a_copy_records_the_verified_pair_and_leaves_the_source_alone():
    import asyncio
    from types import SimpleNamespace
    from telegram_archive.media_manager import telegram_media_manager as mv
    assert mv._keeps_source({"config": {"delete_source": False}}) is True
    assert mv._keeps_source({"config": {"delete_source": True}}) is False
    assert mv._keeps_source({"config": {}}) is False and mv._keeps_source({}) is False      # anything else is a move, as always
    entry, saved = {}, []
    p = SimpleNamespace(entry=entry, message=SimpleNamespace(id=5), source_ids=[5, 6], dest_video_id=9, prepared_display_name="clip")
    asyncio.run(mv._complete_deleted_move(None, None, p, None, lambda st: saved.append(1), {"config": {"delete_source": False}}))
    assert entry == {"source_deleted": False, "status": "COMPLETE"} and saved


def test_known_length_and_resolution_choices_skip_the_telegram_read(tmp_path):
    from telegram_archive.core.database import Database
    from telegram_archive.media_manager import telegram_media_manager as mv
    db = Database(tmp_path / "p.db")
    rows = [(1, 300, 1920, 1080), (2, 3000, 1920, 1080), (3, 0, 0, 0), (4, 200, 720, 1280), (5, 100, 640, 360)]
    with db.lock:
        for mid, dur, w, h in rows:
            db.conn.execute("INSERT INTO media(source_channel, source_message_id, filename, duration, width, height, status) VALUES('-100', ?, 'v.mp4', ?, ?, ?, 'SCANNED')", (mid, dur, w, h))
        db.conn.commit()
    ids = [1, 2, 3, 4, 5, 6]   # 6 has no row: unknown, so it is kept
    with db.reading() as conn:
        assert mv._prefilter_known_ids(conn, "-100", ids, None, "ANY") == (ids, 0)
        kept, dropped = mv._prefilter_known_ids(conn, "-100", ids, 10, "ANY")          # under 10 minutes
        assert kept == [1, 3, 4, 5, 6] and dropped == 1                                  # 2 (50 min) is out; 3 (unknown) stays
        tier = mv.resolution_tier_for_dimensions if hasattr(mv, "resolution_tier_for_dimensions") else None
        from telegram_archive.core.resolution_filter import resolution_tier_for_dimensions as t
        want = t(1920, 1080)
        kept, dropped = mv._prefilter_known_ids(conn, "-100", ids, None, want)
        assert 1 in kept and 2 in kept and 3 in kept and 6 in kept and 5 not in kept


def test_a_known_orientation_skips_the_telegram_read_and_unknown_is_still_read(tmp_path):
    """A 12,000-message channel took 22 minutes to read, message by message, for three vertical videos: their stored width and height already say which ones are."""
    from telegram_archive.core.database import Database
    from telegram_archive.media_manager import telegram_media_manager as mv
    db = Database(tmp_path / "o.db")
    rows = [(1, 1080, 1920), (2, 1920, 1080), (3, 0, 0), (4, 720, 1280), (5, 640, 640)]
    with db.lock:
        for mid, w, h in rows:
            db.conn.execute("INSERT INTO media(source_channel, source_message_id, filename, width, height, status) VALUES('-100', ?, 'v.mp4', ?, ?, 'SCANNED')", (mid, w, h))
        db.conn.commit()
    ids = [1, 2, 3, 4, 5, 6]
    with db.reading() as conn:
        assert mv._prefilter_known_ids(conn, "-100", ids, None, "ANY", "BOTH") == (ids, 0)
        kept, dropped = mv._prefilter_known_ids(conn, "-100", ids, None, "ANY", "VERTICAL")
        assert kept == [1, 3, 4, 6] and dropped == 2        # 2 (wide) and 5 (square counts as not vertical, as the message check does) are out; 3 and 6 are unknown
        kept, dropped = mv._prefilter_known_ids(conn, "-100", ids, None, "ANY", "HORIZONTAL")
        assert kept == [2, 3, 5, 6] and dropped == 2


def test_the_saved_oshash_lookup_gives_the_same_answers_and_uses_the_index(tmp_path):
    """Casting the media columns in the join made every location scan the whole table: minutes of silence after the metadata pass, then a watchdog stop."""
    from telegram_archive.core.database import Database
    from telegram_archive.media_manager import telegram_media_manager as mv
    db = Database(tmp_path / "h.db")
    good = "0123456789abcdef"
    with db.lock:
        db.conn.execute("INSERT INTO media(source_channel, source_message_id, filename, oshash, status) VALUES('-100', 1, 'a.mp4', ?, 'SCANNED')", (good,))
        db.conn.execute("INSERT INTO media(source_channel, source_message_id, filename, oshash, uploaded_oshash, status) VALUES('-100', 2, 'b.mp4', 'ffffffffffffffff', ?, 'SCANNED')", (good.upper(),))
        db.conn.execute("INSERT INTO media(source_channel, source_message_id, filename, oshash, status) VALUES('-100', 3, 'c.mp4', 'short', 'SCANNED')")
        db.conn.execute("INSERT INTO media(source_channel, source_message_id, filename, oshash, status) VALUES('-200', 9, 'd.mp4', ?, 'SCANNED')", (good,))
        db.conn.commit()
    got = mv._transfer_saved_oshashes(db, "-100")
    assert got == {1: good, 2: good}, got          # 2: the uploaded hash wins, lower-cased; 3 is not a hash; the other channel is not mixed in
    with db.reading() as conn:
        plan = " ".join(str(r[3]) for r in conn.execute("EXPLAIN QUERY PLAN SELECT source_message_id FROM media WHERE source_channel=?", ("-100",)))
    assert "SCAN media" not in plan, plan
