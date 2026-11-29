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


def test_a_name_in_the_file_name_that_is_already_in_the_library_links_before_unknown_does(tmp_path):
    db = Database(tmp_path / "k.db")
    with db.lock:
        db.conn.execute("INSERT INTO channels(telegram_id,title,updated_at,in_library,content_rating) VALUES ('-100','a','t',1,'nsfw')")
        db.conn.execute("INSERT INTO media(source_channel,source_message_id,filename,status,created_at,updated_at,duration,streamable) VALUES ('-100',1,'SweetSinner.23.01.03.Rachael.Cavalli.XXX.1080p.HEVC.x265.PRT.mp4','ACTIVE','t','t',600,1)")
        db.conn.execute("INSERT INTO media(source_channel,source_message_id,filename,status,created_at,updated_at,duration,streamable) VALUES ('-100',2,'Nobody.Known.mp4','ACTIVE','t','t',600,1)")
        db.conn.execute("INSERT INTO performers(name,content_rating) VALUES ('Rachael Cavalli','nsfw')")
        db.conn.execute("INSERT INTO studios(name,content_rating) VALUES ('Sweet Sinner','nsfw')")
        db.conn.commit()
    rr._known_cursor["id"] = 0
    assert rr.link_known_for_unmapped(db) >= 2                  # the performer and the studio, from the file name (SweetSinner = Sweet Sinner)
    rr.link_unmapped_to_unknown(db)
    with db.lock:
        got = {r[0]: (r[1], r[2]) for r in db.conn.execute(
            "SELECT m.source_message_id,(SELECT group_concat(p.name) FROM video_performers vp JOIN performers p ON p.id=vp.performer_id WHERE vp.video_id=m.id),"
            "(SELECT group_concat(s.name) FROM video_studios vs JOIN studios s ON s.id=vs.studio_id WHERE vs.video_id=m.id) FROM media m")}
    assert got[1] == ("Rachael Cavalli", "Sweet Sinner")        # named, not Unknown
    assert got[2] == ("Unknown Performer", "Unknown Studio")    # nothing in the library matches: Unknown
