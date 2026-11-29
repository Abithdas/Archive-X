"""Adult-library videos with no performer or studio are listed under Unknown Performer / Unknown Studio by a sweep; SFW folders are left alone."""
from telegram_archive.core import resource_registry as rr
from telegram_archive.core.database import Database


def _world(tmp_path):
    db = Database(tmp_path / "a.db")
    with db.lock:
        for tid, rating in (("-100", "nsfw"), ("-200", "sfw")):
            db.conn.execute("INSERT INTO channels(telegram_id,title,updated_at,in_library,content_rating) VALUES (?,?,'t',1,?)", (tid, tid, rating))
        for ch, n in (("-100", 5), ("-200", 2)):
            for i in range(n):
                db.conn.execute("INSERT INTO media(source_channel,source_message_id,filename,status,created_at,updated_at,duration,streamable) VALUES (?,?,?,'ACTIVE','t','t',600,1)", (ch, i + 1, f"{ch}_{i}.mp4"))
        db.conn.execute("INSERT INTO performers(name,content_rating) VALUES ('Star','nsfw')")
        db.conn.execute("INSERT INTO studios(name,content_rating) VALUES ('Studio','nsfw')")
        db.conn.commit()
        vid = db.conn.execute("SELECT id FROM media WHERE filename='-100_0.mp4'").fetchone()[0]
        db.conn.execute("INSERT INTO video_performers(video_id,performer_id) VALUES (?,(SELECT id FROM performers WHERE name='Star'))", (vid,))
        db.conn.execute("INSERT INTO video_studios(video_id,studio_id) VALUES (?,(SELECT id FROM studios WHERE name='Studio'))", (vid,))
        db.conn.commit()
    return db


def test_every_unmapped_adult_video_gets_the_unknown_records_and_sfw_does_not(tmp_path):
    db = _world(tmp_path)
    n = rr.link_unmapped_to_unknown(db, batch=2)               # small batches: the loop must carry on until none is left
    assert n == 8                                               # four adult videos, each lacking a performer and a studio
    with db.lock:
        unk_p = db.conn.execute("SELECT COUNT(*) FROM video_performers vp JOIN performers p ON p.id=vp.performer_id WHERE p.name='Unknown Performer'").fetchone()[0]
        unk_s = db.conn.execute("SELECT COUNT(*) FROM video_studios vs JOIN studios s ON s.id=vs.studio_id WHERE s.name='Unknown Studio'").fetchone()[0]
        sfw = db.conn.execute("SELECT COUNT(*) FROM video_performers vp JOIN media m ON m.id=vp.video_id WHERE m.source_channel='-200'").fetchone()[0]
        mapped = db.conn.execute("SELECT COUNT(*) FROM video_performers vp JOIN media m ON m.id=vp.video_id WHERE m.filename='-100_0.mp4'").fetchone()[0]
    assert unk_p == 4 and unk_s == 4                            # the one video that already has a cast and a studio is not touched
    assert sfw == 0 and mapped == 1


def test_a_second_run_changes_nothing(tmp_path):
    db = _world(tmp_path)
    rr.link_unmapped_to_unknown(db)
    assert rr.link_unmapped_to_unknown(db) == 0
