"""Build a small, deterministic, populated Archive X database for the parity checks.

    python tools/parity/seed_fixture.py --data-dir /path/to/data

Creates <data-dir>/database/archive.db (the normal schema, through the real Database class) and the photo cache files:
4 channels, 72 videos with performers, studios and tags, 32 photos, 3 face groups, and performer face vectors.
Every date is fixed and every random choice is seeded, so two data folders built by this script are identical and a
difference between the Python and the Rust answers is a real difference.

It does not create a login: sign in once on each server being compared (the first-run setup form, or
POST /api/auth/setup) with the same user name and password, and give them to tools/parity/compare.py.
Order matters: the server re-creates the library views each time it starts, which hides the videos from the library list until
the seed's own views replace them. So start the server first, then run this script (it can be run again at any time; it resets
the videos and photos to the fixture state). The database is created if it does not exist yet.
"""
import argparse
import datetime
import hashlib
import json
import math
import os
import random
import sqlite3
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

BASE = datetime.datetime(2025, 6, 1, 12, 0, 0)


def iso(days: int) -> str:
    return (BASE - datetime.timedelta(days=days)).isoformat()


def library_views(c):
    """Every fixture video is in the library (the server's own views would hide them until they are scanned)."""
    c.execute("DROP VIEW IF EXISTS archive_x_library_media")
    c.execute("DROP VIEW IF EXISTS archive_x_published_media")
    c.execute("CREATE VIEW archive_x_library_media AS SELECT m.*, 1 AS library_ready FROM media m")
    c.execute("CREATE VIEW archive_x_published_media AS SELECT m.* FROM media m")


def seed_videos(c):
    random.seed(7)
    library_views(c)
    chs = [("-1001", "Main Archive", "main"), ("-1002", "Vertical Clips", "vertical"), ("-1003", "A Very Long Channel Name That Should Truncate Nicely", "main"), ("-1004", "Misc", "main")]
    for i, (tid, t, role) in enumerate(chs, 1):
        c.execute("INSERT OR REPLACE INTO channels(id,telegram_id,title,username,role,updated_at) VALUES(?,?,?,?,?,?)", (i, tid, t, "ch%d" % i, role, iso(0)))
    c.execute("INSERT OR REPLACE INTO channels(id,telegram_id,title,username,role,updated_at) VALUES(5,'-1009999','Not yet scanned channel','ch5','main',?)", (iso(0),))
    perf = ["Ava Stone", "Mia Rivera", "Zoë Castellanos-Whitfield", "Li", "Priya Raman", "Jordan Lee", "Sofia Marchetti", "Nina Volkov", "Amélie Dubois", "Chloe Park", "Isabella Fernández de la Cruz", "Ruby"]
    for i, n in enumerate(perf, 1):
        c.execute("INSERT OR REPLACE INTO performers(id,name,normalized_name,gender,image_crop_version,profile,bio) VALUES(?,?,?,?,0,?,?)",
                  (i, n, n.lower(), "female" if i % 4 else "male", "Born 1995 · 168 cm", "Short bio text. " * (i % 5 + 1)))
    studs = ["Northlight", "Aurora Films", "Big Studio Productions International", "Zed", "Velvet House", "Sunrise Media"]
    for i, n in enumerate(studs, 1):
        c.execute("INSERT OR REPLACE INTO studios(id,name,normalized_name) VALUES(?,?,?)", (i, n, n.lower()))
    tags = ["4k", "pov", "outdoor", "long-form", "compilation", "vertical", "hd", "interview"]
    for i, n in enumerate(tags, 1):
        c.execute("INSERT OR REPLACE INTO tags(id,name,normalized_name) VALUES(?,?,?)", (i, n, n))
    titles = ["Short", "A medium length title for a scene",
              "An extremely long scene title that goes on and on to test how the cards truncate multi line text in narrow columns and wide ones alike",
              "Scene 07", "Évènement spécial — 完整版", "S01E03 Finale (Uncut Director's Edition) [2160p]"]
    res = [(3840, 2160, "4K"), (1920, 1080, "1080p"), (1280, 720, "720p"), (720, 1280, "1080p"), (640, 480, "480p")]
    for i in range(1, 73):
        w, h, rc = random.choice(res)
        ch = chs[i % 4][0]
        d = iso(i * 3)
        c.execute("""INSERT OR REPLACE INTO media(id,source_channel,source_message_id,filename,title,size,duration,width,height,fps,codec,resolution_category,streamable,thumbnail_message_id,thumbnail_status,upload_date,favorite,status,created_at,updated_at,identification_state,orientation,site_name)
                     VALUES(?,?,?,?,?,?,?,?,?,30,'h264',?,1,?, 'READY',?,?, 'ACTIVE',?,?, 'MATCHED',?,?)""",
                  (i, ch, 1000 + i, f"file_{i}.mp4", random.choice(titles), random.randint(200_000_000, 9_000_000_000), random.choice([95, 640, 1800, 3725, 7300]),
                   w, h, rc, 1000 + i, d, 1 if i % 9 == 0 else 0, d, d, "portrait" if h > w else "landscape", random.choice(studs)))
        for p in random.sample(range(1, 13), random.randint(0, 3)):
            c.execute("INSERT OR IGNORE INTO video_performers(video_id,performer_id,confidence) VALUES(?,?,1)", (i, p))
        for s in random.sample(range(1, 7), random.randint(0, 1)):
            c.execute("INSERT OR IGNORE INTO video_studios(video_id,studio_id,confidence) VALUES(?,?,1)", (i, s))
        for t in random.sample(range(1, 9), random.randint(0, 4)):
            c.execute("INSERT OR IGNORE INTO video_tags(video_id,tag_id,confidence) VALUES(?,?,1)", (i, t))
    # What providers told us about the studios, in the shapes /api/studios/{id}/family reads: a parent given as an object under details or at
    # the top, as plain text, with a numeric id, in upper-case provider spelling, as text that is not JSON, and twice for one studio.
    c.execute("DELETE FROM entity_metadata WHERE entity_type='studio'")
    meta = [
        (1, "tpdb", "t1", {"id": "t1", "details": {"parent": {"id": "p1", "name": "Parent Co"}}}),
        (2, "tpdb", "t2", {"id": "t2", "parent": {"id": "p1"}}),
        (3, "tpdb", "p1", {"id": "p1"}),
        (4, "stashdb", "s4", {"details": {"parent": "Parent Co"}}),
        (5, "stashdb", "s5", {"id": 5, "parent": {"name": "parent co"}}),
        (5, "tpdb", "t1", {}),
        (6, "TPDB", "T6", "not json"),
    ]
    for studio_id, provider, provider_id, normalized in meta:
        text = normalized if isinstance(normalized, str) else json.dumps(normalized)
        c.execute("INSERT INTO entity_metadata(entity_type,entity_id,provider,provider_id,payload,normalized,fetched_at,updated_at) VALUES('studio',?,?,?,?,?,?,?)",
                  (studio_id, provider, provider_id, "{}", text, 1.0, iso(0)))
    # What providers told us about three performers, for /api/performers/{id}/career-counts: StashDB's count as text with a comma and
    # ThePornDB's as a whole float; a StashDB count of 3.0 under details beside a different one at the top; a ThePornDB link with no count
    # (with no token set, neither side asks ThePornDB).
    c.execute("DELETE FROM entity_metadata WHERE entity_type='performer'")
    for performer_id, provider, provider_id, normalized in [
        (1, "stashdb", "s1", {"details": {"scene_count": "1,204"}}),
        (1, "tpdb", "", {"scenes_count": 88.0}),
        (2, "StashDB", "s2", {"details": {"scene_count": 3.0}, "scene_count": 9}),
        (3, "theporndb", "t3", {}),
        # Profiles for /api/performers/{id}/similar (ids 4, 8 and 12 are male, the rest female), in the shapes the scoring reads: camelCase
        # keys, a cup inside measurements, "34DD", year-only and full birth dates, "29 years", country and hair aliases, a list and an
        # object as values, details at the top instead of under "details", and a second provider filling StashDB's gaps.
        (1, "freeones", "f1", {"details": {"country": "USA", "birthDate": "1995-04-12", "ethnicity": "Caucasian", "hairColor": "Blond hair",
                                           "breastType": "Fake", "measurements": {"cup": "34DD"}}}),
        (2, "freeones", "f2", {"country": "United States", "birth_date": "1994", "ethnicity": ["Caucasian"], "hair": "blonde", "breasts": "implants",
                               "cup_size": "DD"}),
        (3, "freeones", "f3", {"details": {"nationality": "Spain", "age": "29 years", "ethnicity": {"name": "Latin"}, "hair_colour": "Brunette"}}),
        (5, "stashdb", "s5", {"details": {"country": "India", "birth_date": "1996-02-29", "ethnicity": "Asian", "hair_color": "Black", "cup_size": "C"}}),
        (6, "stashdb", "s6", {"details": {"country": "US", "age": 31, "hair_color": "Brown", "breast_type": "Natural"}}),
        (7, "stashdb", "s7", {"details": {"country": "Italy", "birth_date": "1993-07-01", "hair_color": "brown hair", "breast_type": "real", "cup_size": "32 c"}}),
        (7, "tpdb", "t7", {"details": {"ethnicity": "Caucasian", "cupsize": "D"}}),
        (9, "stashdb", "s9", {"details": {"country": "France", "birth_date": "1998", "ethnicity": "Caucasian", "hair_color": "Red hair", "cup_size": "B"}}),
        (10, "stashdb", "s10", {"details": {"country": "South Korea", "birth_date": "1997-11-30", "ethnicity": "Asian", "hair_color": "Black"}}),
        (11, "stashdb", "s11", {"details": {"country": "Spain", "age": "27", "ethnicity": "Latin", "hair_color": "Brunette", "breast_type": "Natural"}}),
        (4, "stashdb", "s4", {"details": {"country": "UK", "birth_date": "1990-01-15", "ethnicity": "Caucasian", "hair_color": "Brown"}}),
        (8, "stashdb", "s8", {"details": {"country": "England", "age": "33", "hair_color": "brown"}}),
        (12, "stashdb", "s12", {"details": {"country": "Russia", "birth_date": "1991-06-01", "ethnicity": "Caucasian", "hair_color": "Blond"}}),
    ]:
        c.execute("INSERT INTO entity_metadata(entity_type,entity_id,provider,provider_id,payload,normalized,fetched_at,updated_at) VALUES('performer',?,?,?,?,?,?,?)",
                  (performer_id, provider, provider_id, "{}", json.dumps(normalized), 1.0, iso(0)))
    # What the Library's channel list reads besides the channels themselves: the registry of what each channel holds (some present and
    # prepared, some present and pending, one moved away), a Telegram channel with videos but no channel row, a local folder with videos, and
    # a channel known only from history.
    for table in ("telegram_document_locations", "telegram_document_registry", "telegram_channel_registry_state", "local_sources"):
        c.execute(f"DELETE FROM {table}")
    n = 0
    for channel, present_prepared, present_pending, moved in [("-1001", 5, 2, 1), ("-1003", 3, 0, 0), ("-1007777", 2, 1, 0), ("-1008888", 0, 0, 2)]:
        for kind, count in (("PREPARED", present_prepared), ("PENDING", present_pending), ("MOVED", moved)):
            for _ in range(count):
                n += 1
                c.execute("INSERT INTO telegram_document_registry(registry_key,identity_kind,size_bytes,duration,width,height,companion_message_ids_json,known_state,prepared_state,prepared_json,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?,?,?,?,?)",
                          (f"k{n}", "document", 1000, 60.0, 1280, 720, "[]", "KNOWN", "PREPARED" if kind == "PREPARED" else "PENDING", "{}", iso(0), iso(0)))
                c.execute("INSERT INTO telegram_document_locations(channel_id,message_id,registry_key,location_state,last_seen_at) VALUES(?,?,?,?,?)",
                          (channel, 5000 + n, f"k{n}", "MOVED_BY_ARCHIVE_X" if kind == "MOVED" else "PRESENT", iso(0)))
    for channel, status, mark in [("-1001", "OK", 9001), ("-1007777", "OK", 5)]:
        c.execute("INSERT INTO telegram_channel_registry_state(channel_id,high_water_mark,last_scan_at,last_scan_status,last_scan_detail,updated_at) VALUES(?,?,?,?,?,?)", (channel, mark, iso(1), status, "", iso(1)))
    c.execute("INSERT INTO local_sources(id,path,recursive,excluded,created_at,last_status,last_error,photos,videos) VALUES(1,'/data/Films/Local Folder/',1,'[]',?,'OK','',0,1)", (iso(0),))
    # Saved videos sharing an identity (GET /api/channel-maintenance/duplicates/all). Videos 4k+1 are on -1002 and 4k on -1001 (NSFW), 4k+2 on
    # -1003 and 4k+3 on -1004 (SFW). An OSHASH group in each mode with one video of the other mode on the same hash and size, a document id
    # group with one video of the other mode, a "doc:" key with no registry row, a "doc:0" key (no identity), a deleted video on a shared
    # hash, a thumbnail only the registry has, and a complete scan spelled loosely.
    for vid, size, own, uploaded in [(4, 500_000_000, "aaaaaaaaaaaaaaaa", None), (8, 500_000_000, None, " AAAAAAAAAAAAAAAA"),
                                     (2, 700_000_000, "bbbbbbbbbbbbbbbb", None), (6, 700_000_000, "bbbbbbbbbbbbbbbb", None),
                                     (3, 700_000_000, None, " BBBBBBBBBBBBBBBB "), (5, 700_000_000, "bbbbbbbbbbbbbbbb", None),
                                     (18, 700_000_000, "bbbbbbbbbbbbbbbb", None), (22, 700_000_001, "bbbbbbbbbbbbbbbb", None)]:
        c.execute("UPDATE media SET size=?,oshash=?,uploaded_oshash=? WHERE id=?", (size, own, uploaded, vid))
    c.execute("UPDATE media SET status='deleted_by_archive_x' WHERE id=18")
    c.execute("UPDATE media SET thumbnail_message_id=NULL WHERE id=14")
    c.execute("INSERT INTO telegram_document_registry(registry_key,document_id,identity_kind,known_state,prepared_state,created_at,updated_at) VALUES('dupdoc',' D77 ','document','KNOWN','PENDING',?,?)", (iso(0), iso(0)))
    for vid, key, thumb in [(10, "dupdoc", None), (14, "dupdoc", 7777), (9, "dupdoc", None), (12, "doc:999", None), (16, "doc:999", None), (20, "doc:0", None), (24, "doc:0", None)]:
        channel = ("-1001", "-1002", "-1003", "-1004")[vid % 4]
        c.execute("INSERT INTO telegram_document_locations(channel_id,message_id,registry_key,thumbnail_message_id,location_state,last_seen_at) VALUES(?,?,?,?,'PRESENT',?)",
                  (channel, 1000 + vid, key, thumb, iso(0)))
    c.execute("INSERT INTO telegram_channel_registry_state(channel_id,high_water_mark,last_scan_at,last_scan_status,last_scan_detail,updated_at) VALUES('-1003',1,?,' complete ','',?)", (iso(2), iso(2)))
    for channel, base, how_many in [("-1007777", 8000, 2), ("-9000000000001", 8100, 2), ("-9000000000002", 8200, 1)]:
        for i in range(how_many):
            d = iso(100 + base % 50 + i)
            c.execute("""INSERT OR REPLACE INTO media(id,source_channel,source_message_id,filename,title,size,duration,width,height,fps,codec,resolution_category,streamable,thumbnail_message_id,thumbnail_status,upload_date,favorite,status,created_at,updated_at,identification_state,orientation)
                         VALUES(?,?,?,?,?,1000,60,1280,720,30,'h264','720p',1,?, 'READY',?,0,'ACTIVE',?,?, 'MATCHED','landscape')""",
                      (base + i, channel, base + i, f"orphan_{base + i}.mp4", f"Orphan {base + i}", base + i, d, d, d))
    # Half of the library is SFW, so the SFW pass of the parity run lists real items and the rows of the other mode have to stay hidden.
    # Everything above is NSFW by default; these are the SFW ones (two channels with their videos and photos, two performers' worth of
    # names, two studios and two tags).
    c.execute("UPDATE channels SET content_rating='sfw' WHERE telegram_id IN ('-1003','-1004')")
    c.execute("UPDATE performers SET content_rating='sfw' WHERE id IN (7,8,11,12)")
    c.execute("UPDATE studios SET content_rating='sfw' WHERE id IN (5,6)")
    c.execute("UPDATE tags SET content_rating='sfw' WHERE id IN (7,8)")
    # earlier filename auto-matches for /api/metadata/auto-match-review: SFW 6 and 7, NSFW 4, and 5 whose mark is in another case
    for vid, payload in [
        (6, {"confidence": "filename search — please confirm", "title": "File Party", "performers": ["Sofia Marchetti"], "source": "tpdb"}),
        (7, {"confidence": "filename search", "title": "Other", "performer_details": [{"name": "Nina Volkov"}], "source": "stashdb"}),
        (4, {"confidence": "filename search", "title": "File", "performers": ["Ava Stone"], "source": "tpdb"}),
        (5, {"confidence": "Filename Search", "title": "X"}),
    ]:
        c.execute("UPDATE media SET provider_payload=? WHERE id=?", (json.dumps(payload, ensure_ascii=False), vid))
    # pending provider suggestions for /api/performers/{id}/suggested and /api/studios/{id}/suggested: SFW videos 10 and 11 (performers 7
    # and 8, studios 5 and 6 by name and provider id), NSFW videos 12 and 13 (performer 1, studios 1 and 2), and a rejected one
    for sid, vid, provider, record, pid, conf, score, status, payload in [
        (1, 10, "tpdb", "r-1", 7, "MEDIUM", 0.8, "PENDING", {"title": "Sofia Scene", "performers": ["Sofia Marchetti"], "studio": "Velvet House", "url": "https://x/1", "date": "2024-01-02"}),
        (2, 11, "stashdb", None, 8, "LOW", 0.4, "PENDING", {"performer_details": [{"name": "Nina Volkov"}], "site": "sunrise  media", "id": "p-2"}),
        (3, 12, "tpdb", "r-3", 1, "MEDIUM", 0.7, "PENDING", {"title": "Ava Scene", "performers": ["Ava Stone"], "studio": "Northlight"}),
        (4, 13, "tpdb", "r-4", 1, "LOW", 0.2, "PENDING", {"studio": "aurora films", "links": {"scene": "http://y/4"}}),
        (5, 10, "tpdb", "r-5", 7, "LOW", 0.9, "REJECTED", {}),
    ]:
        c.execute("INSERT INTO metadata_suggestions(id,video_id,provider,provider_record_id,suggested_performer_id,confidence,score,reason,payload,status,created_at,updated_at) "
                  "VALUES(?,?,?,?,?,?,?,?,?,?,?,?)", (sid, vid, provider, record, pid, conf, score, "fixture", json.dumps(payload), status, iso(1), iso(1)))
    # Performer records that may be one person (GET /api/performers/duplicate-audit), in each mode: the same name spelled twice, a shared
    # provider id, an alias, a conflicting provider id, a similar name, title fragments, and an SFW and an NSFW record with one name, which
    # must never be paired in either mode. canonical_key is unique, so the records that share a name carry a stored key of an older version
    # of the rules (the audit works the key out from the name again), as a library migrated from one would.
    from telegram_archive.engines.entity_identity import canonical_key
    for pid, name, rating, aliases, ids in [
        (13, "sofia marchetti", "sfw", None, None),
        (14, "Nina Volkova", "sfw", None, None),
        (15, "Chloe.Park.1080p.WEB-DL", "sfw", None, None),
        (16, "AVA-STONE", "nsfw", None, None),
        (17, "Mia R.", "nsfw", None, '{"stashdb": "m-1"}'),
        (18, "Li Na", "nsfw", '["Li", "  Li  Na ", 7]', None),
        (19, "Priya Raman Sharma", "nsfw", '["Priya Raman"]', '{"TPDB": ["p-2"]}'),
        (20, "isabella fernandez de la cruz", "nsfw", None, None),
        (21, "hot teen scene compilation", "nsfw", None, None),
        (22, "Ruby X264", "nsfw", None, None),
    ]:
        key = f"legacy-{pid}" if pid in (13, 16, 20) else canonical_key(name)
        c.execute("INSERT OR REPLACE INTO performers(id,name,normalized_name,canonical_key,gender,image_crop_version,content_rating,aliases,provider_ids) VALUES(?,?,?,?,'female',0,?,?,?)",
                  (pid, name, name.lower(), key, rating, aliases, ids))
    c.execute("""UPDATE performers SET provider_ids='{"StashDB": ["m-1"], "tpdb": []}' WHERE id=2""")
    c.execute("""UPDATE performers SET provider_ids='{"tpdb": "p-1"}', image='  ' WHERE id=5""")
    c.execute("UPDATE performers SET name_locked=1, image='x.jpg' WHERE id=1")
    # Which provider gave each field (GET /api/metadata/provenance/{id}): video 1 is NSFW, video 2 SFW; each mode sees only its own.
    c.execute("DELETE FROM provider_field_sources")
    for vid, field, provider, record, confidence in [(1, "title", "tpdb", "t-1", 1.0), (1, "date", "stashdb", "s-1", 0.75), (2, "title", "tpdb", "t-2", 0.5)]:
        c.execute("INSERT INTO provider_field_sources(media_id,field,provider,provider_record_id,value_hash,confidence,is_effective,updated_at) VALUES(?,?,?,?,?,?,1,?)",
                  (vid, field, provider, record, "h" + record, confidence, iso(1)))
    # The look and behaviour settings (GET /api/settings/experience), each in a shape Python reads its own way.
    for key, value in [("ta_autoplay", "0"), ("ta_autonext", 0), ("ax_theme_mode", "auto-time"), ("ax_theme_preset", " Golden-NOIR "),
                       ("ax_ui_scale", " 120 "), ("ta_pages_sfw", "/ai, /photos,/nope"), ("ax_grid_density", "Spacious")]:
        c.execute("INSERT INTO settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value", (key, json.dumps(value)))
    # Mapping locks and history (GET /api/mapping/locks and /history): video 1 is NSFW, video 2 SFW; one lock is switched off.
    for vid, field, locked in [(1, "performers", 1), (1, "studio", 0), (2, "tags", 1), (3, "title", 1)]:
        c.execute("INSERT OR REPLACE INTO metadata_mapping_locks(video_id,field,locked,reason,updated_at) VALUES(?,?,?,?,?)", (vid, field, locked, "manual", iso(1)))
    for n, (vid, field, old_v, new_v) in enumerate([(1, "performers", "[]", '["Ava"]'), (1, "studio", None, "Studio A"), (2, "tags", "[1]", "[1, 2]")], 1):
        c.execute("INSERT OR REPLACE INTO metadata_mapping_history(id,video_id,field,old_value,new_value,action,created_at) VALUES(?,?,?,?,?,?,?)", (n, vid, field, old_v, new_v, "set", iso(n)))
    # What the management reads count (GET /api/performer-gender/missing, /api/operations/library-health): two performers with no gender (one
    # NSFW, one SFW), an empty snapshot, and ready previews whose files are not there on an NSFW, an SFW and an unknown channel
    # (artwork cache rows are left out: a URL there could send Python to fetch it). The counts cover both modes; the preview list only the current mode's channels.
    c.execute("UPDATE performers SET gender='' WHERE id IN (4,8)")
    c.execute("INSERT OR REPLACE INTO thumbnail_cache(source_channel,video_message_id,mime,data,source,updated_at) VALUES('-1001',1004,'image/jpeg',x'','playback-snapshot',?)", (iso(1),))
    for ch, msg, days in [("-1001", 1004, 1), ("-1003", 1003, 2), ("-1007777", 8000, 3)]:
        c.execute("INSERT OR REPLACE INTO timeline_preview_cache(source_channel,video_message_id,path,frames_path,frame_count,status,updated_at) "
                  "VALUES(?,?,'/nonexistent/ax-parity/sheet.jpg','/nonexistent/ax-parity/frames',12,'READY',?)", (ch, msg, iso(days)))


def vec(rng):
    v = [rng.gauss(0, 1) for _ in range(128)]
    n = math.sqrt(sum(x * x for x in v))
    return [x / n for x in v]


def seed_photos(c, data_dir: Path):
    from PIL import Image, ImageDraw
    random.seed(3)
    cache = data_dir / "cache" / "photo_library"
    for d in ("originals", "thumbnails", "previews"):
        (cache / d).mkdir(parents=True, exist_ok=True)
    c.execute("DELETE FROM photo_library_items")
    c.execute("DELETE FROM photo_library_scan_state")
    sizes = [(1200, 800), (800, 1200), (1000, 1000), (1600, 900), (900, 1400), (1100, 740)]
    n = 0
    for ch in ["-1001", "-1002", "-1003"]:
        for m in range(1, 17 if ch == "-1001" else 9):
            w, h = sizes[(m + n) % len(sizes)]
            n += 1
            k = hashlib.sha256(f"{ch}:{m}".encode()).hexdigest()
            im = Image.new("RGB", (w, h), tuple(random.randint(40, 200) for _ in range(3)))
            dr = ImageDraw.Draw(im)
            dr.rectangle([w // 8, h // 8, w * 7 // 8, h * 7 // 8], outline=(255, 255, 255), width=8)
            dr.text((w // 2 - 30, h // 2), f"{ch}/{m}", fill=(255, 255, 255))
            im.save(cache / "originals" / f"{k}.bin", "JPEG", quality=85)
            t = im.copy()
            t.thumbnail((360, 360))
            t.save(cache / "thumbnails" / f"{k}.jpg", "JPEG")
            c.execute("INSERT INTO photo_library_items(channel_id,message_id,filename,caption,mime_type,size,width,height,message_date,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?,?,?,?)",
                      (ch, m, f"IMG_{ch[-1]}{m:03d}.jpg", "Caption " + str(m), "image/jpeg", os.path.getsize(cache / "originals" / f"{k}.bin"), w, h, iso(m * 3 + n), iso(0), iso(0)))
    for ch, cnt in [("-1001", 16), ("-1002", 8), ("-1003", 8)]:
        c.execute("INSERT INTO photo_library_scan_state(channel_id,status,last_scan_at,messages_scanned,photos_found,updated_at) VALUES(?,?,?,?,?,?)", (ch, "COMPLETE", iso(0), cnt, cnt, iso(0)))

    for table in ("photo_face_groups", "photo_face_detections", "photo_face_analysis", "performer_face_embeddings"):
        c.execute(f"DELETE FROM {table}")
    crops = data_dir / "cache" / "photo_face_groups" / "crops"
    crops.mkdir(parents=True, exist_ok=True)
    ids = [r[0] for r in c.execute("SELECT id FROM photo_library_items ORDER BY id")]
    rng = random.Random(11)
    base_vec = vec(rng)
    plan = [(1, "Face group 1", None, ids[0:4]), (2, "Face group 2", None, ids[4:7]), (3, "Face group 3", 1, ids[7:9])]
    ts = iso(0)
    for gid, label, perf, photos in plan:
        c.execute("INSERT INTO photo_face_groups(id,label,performer_id,created_at,updated_at) VALUES(?,?,?,?,?)", (gid, label, perf, ts, ts))
        for k, pid in enumerate(photos):
            crop = crops / f"g{gid}_{k}.jpg"
            Image.new("RGB", (160, 160), (40 * gid, 120, 200 - 30 * gid)).save(crop, "JPEG")
            emb = [x + rng.gauss(0, 0.03) for x in base_vec] if gid == 1 else vec(rng)
            c.execute("INSERT INTO photo_face_detections(photo_id,face_index,group_id,bbox_json,embedding_json,crop_path,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?)",
                      (pid, 0, gid, "[0,0,10,10]", json.dumps(emb), str(crop), ts, ts))
    # a crop outside the crop folder (the front door and Python both refuse it) and a detection with no crop
    c.execute("INSERT INTO photo_face_detections(id,photo_id,face_index,group_id,bbox_json,embedding_json,crop_path,created_at,updated_at) VALUES(50,?,1,3,'[0,0,10,10]','[]',?,?,?)",
              (ids[0], str(sorted((cache / "originals").iterdir())[0]), ts, ts))
    c.execute("INSERT INTO photo_face_detections(id,photo_id,face_index,group_id,bbox_json,embedding_json,crop_path,created_at,updated_at) VALUES(51,?,2,3,'[0,0,10,10]','[]','',?,?)", (ids[0], ts, ts))
    # finished photo jobs for /api/photos/scan-status/{job_id}
    c.execute("DELETE FROM jobs WHERE id LIKE 'photo-scan-%'")
    c.execute("INSERT INTO jobs(id,job_type,status,progress,current_item,current_operation,created_at,updated_at) VALUES"
              "('photo-scan-1','PHOTO_LIBRARY_SCAN','COMPLETED',42.5,'Films','Scanning photos',?,?),"
              "('photo-scan 2','PHOTO_LIBRARY_SCAN','FAILED',100,'','',?,?)", (ts, ts, ts, ts))
    for pid in ids[:9]:
        c.execute("INSERT INTO photo_face_analysis(photo_id,status,face_count,analyzed_at,updated_at) VALUES(?,?,?,?,?)", (pid, "COMPLETE", 1, ts, ts))
    c.execute("UPDATE photo_library_items SET caption='Mia Rivera shoot' WHERE id=?", (ids[4],))
    # SFW faces and the content tags of both modes, for the photo filters: photos 25 to 32 are in the SFW channel -1003. Group 4 is named
    # (performer 7), group 5 is not; 25 to 28 are analysed (27 and 28 with no face found), 29 to 32 not yet
    sfw = ids[24:32]
    for gid, label, perf in [(4, "Face group 4", 7), (5, "Face group 5", None)]:
        c.execute("INSERT INTO photo_face_groups(id,label,performer_id,created_at,updated_at) VALUES(?,?,?,?,?)", (gid, label, perf, ts, ts))
    for pid, index, gid in [(sfw[0], 0, 4), (sfw[1], 0, 5), (sfw[1], 1, 4)]:
        c.execute("INSERT INTO photo_face_detections(photo_id,face_index,group_id,bbox_json,embedding_json,crop_path,created_at,updated_at) VALUES(?,?,?,'[0,0,10,10]','[]','',?,?)",
                  (pid, index, gid, ts, ts))
    for pid in sfw[:4]:
        c.execute("INSERT INTO photo_face_analysis(photo_id,status,face_count,analyzed_at,updated_at) VALUES(?,?,?,?,?)", (pid, "COMPLETE", 1, ts, ts))
    for pid, tag in [(ids[0], "breasts"), (ids[1], "breasts"), (ids[1], "hair_blonde"), (sfw[0], "hair_blonde"), (sfw[1], "feet"), (sfw[1], "hair_blonde")]:
        c.execute("INSERT INTO photo_content_tags(photo_id,tag) VALUES(?,?)", (pid, tag))
    c.execute("INSERT INTO performer_face_embeddings VALUES(?,?,?,?)", (1, "k", json.dumps([x + rng.gauss(0, 0.03) for x in base_vec]), ts))
    c.execute("INSERT INTO performer_face_embeddings VALUES(?,?,?,?)", (2, "k", json.dumps(vec(rng)), ts))
    return n


def seed_ai(c):
    """The assistant's notebook: three NSFW investigations (the second one active) and one SFW one, messages, observations and evidence, so the front door's
    /api/ai/history and /api/ai/investigations answer instead of handing the request to Python (which repairs an empty notebook)."""
    for t in ("ai_evidence_history", "ai_observations", "ai_chat_messages", "ai_investigations"):
        c.execute(f"DELETE FROM {t}")
    c.execute("DELETE FROM sqlite_sequence WHERE name LIKE 'ai_%'")
    c.executemany("INSERT INTO ai_investigations(id,title,status,stage,local_session_id,summary,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?)", [
        (1, "General", "ACTIVE", "OBSERVE", "", "", iso(30), iso(30)),
        (2, "Uploads stop — “Lola & Leo” ü", "ACTIVE", "DIAGNOSE", "sess-1", "Remux was silent", iso(10), iso(2)),
        (3, "Old one", "DONE", "DONE", "", "", iso(60), iso(2)),
    ])
    # each content mode has its own investigations (an old row counts as NSFW): one for SFW, with its own active choice
    c.execute("INSERT INTO ai_investigations(id,title,status,stage,local_session_id,summary,content_mode,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?,?)",
              (4, "Films check", "ACTIVE", "OBSERVE", "", "", "sfw", iso(20), iso(1)))
    c.execute("INSERT INTO settings(key,value) VALUES('ai_active_investigation_id','2') ON CONFLICT(key) DO UPDATE SET value=excluded.value")
    c.execute("INSERT INTO settings(key,value) VALUES('ai_active_investigation_id_sfw','4') ON CONFLICT(key) DO UPDATE SET value=excluded.value")
    c.execute("INSERT INTO ai_chat_messages(conversation_id,role,content,response_id,created_at,investigation_id) VALUES('conv-s','user','about the films','',?,4)", (iso(1),))
    for i in range(1, 8):
        c.execute("INSERT INTO ai_chat_messages(conversation_id,role,content,response_id,created_at,investigation_id) VALUES(?,?,?,?,?,?)",
                  (f"conv-{i % 2}", "user" if i % 2 else "assistant", f"message {i} with ünïcode and \"quotes\"", f"r{i}" if i % 2 == 0 else "", iso(9 - i), 2 if i < 6 else 1))
    for i, kind in enumerate(("OBSERVATION", "PROBLEM", "SUGGESTION"), 1):
        c.execute("INSERT INTO ai_observations(kind,content,created_at,investigation_id) VALUES(?,?,?,?)", (kind, f"note {i}", iso(8 - i), 2))
    c.executemany("INSERT INTO ai_evidence_history(evidence_id,investigation_id,kind,reason,scope,source_page,source,status,sha256,summary_json,created_at,updated_at) "
                  "VALUES(?,?,?,?,?,?,?,?,?,?,?,?)", [
        ("ev-1", 2, "logs", "why it stopped", "last hour", "/jobs", "user", "SENT", "ab" * 32, json.dumps({"lines": 120, "errors": ["x", 1.5]}), iso(5), iso(4)),
        ("ev-2", 2, "screenshot", "", "", "", "", "STAGED", "", "{}", iso(3), iso(3)),
        ("ev-3", 2, "state", "", "", "", "", "DISCARDED", "", "not json", iso(2), iso(2)),
    ])


def seed_screen(c):
    """A few movies and shows the videos are matched to, and episodes airing soon, for the Movies & Shows reads."""
    titles = [(901, "movie", "The Long Night", 2019, "/ln.jpg"), (902, "tv", "harbour Lights", 2021, "https://img.example/hl.jpg"),
              (903, "tv", "Évasion", None, ""), (904, "movie", "the long night", 2020, "")]
    titles = [(i, kind, i, title, year, poster) for i, kind, title, year, poster in titles]
    c.executemany("INSERT OR REPLACE INTO screen_titles(id,kind,tmdb_id,title,year,poster,updated_at) VALUES(?,?,?,?,?,?,'2026-01-01')", titles)
    for media_id, title_id, state in ((1, 901, "MATCHED"), (2, 902, "MATCHED"), (3, 902, "MATCHED"), (4, 903, "MATCHED"), (5, 904, "MATCHED"),
                                      (6, 902, "PENDING"), (7, 903, "MATCHED"), (8, None, "REVIEW"), (9, None, "UNMATCHED"), (10, None, "REVIEW")):
        c.execute("INSERT OR REPLACE INTO media_screen(media_id,title_id,season,episode,state,confidence,updated_at) VALUES(?,?,1,?,?,1,'2026-01-01')",
                  (media_id, title_id, media_id, state))
    c.execute("UPDATE media_screen SET candidates=? WHERE media_id=8", (json.dumps([{"id": 902, "title": "harbour Lights", "score": 0.71}, {"id": 5, "title": "Harbor", "score": 0.6}]),))
    for title_id, season, episode, name, offset in ((902, 1, 8, "Low Tide, Part 1", 2), (902, 1, 9, "", 40), (903, 2, 1, "Retour; encore", 0),
                                                    (903, 2, 2, "Plus tard", 120), (901, 1, 1, "Not a show", 5)):
        c.execute("INSERT INTO screen_episodes(title_id,season,episode,name,air_date) VALUES(?,?,?,?,date('now',?))", (title_id, season, episode, name, f"+{offset} day"))


def seed_entity_images(c, data_dir: Path):
    """Stored pictures of two performers and a studio, and one smaller copy already made, for the picture routes. The bytes are not real
    images, so a copy that is not made yet is never made (Python sends the stored picture): every answer is the same on both servers."""
    import hashlib
    pictures = ((6, b"\x89PNG parity performer six"), (12, b"\xff\xd8\xff parity performer twelve"))
    for performer_id, data in pictures:
        c.execute("UPDATE performers SET image='' WHERE id=?", (performer_id,))
        c.execute("INSERT OR REPLACE INTO performer_image_cache(performer_id,url,mime,data,updated_at) VALUES(?,?,?,?,'2026-01-01')",
                  (performer_id, "", "image/png" if data.startswith(b"\x89") else None, data))
    c.execute("UPDATE studios SET image='' WHERE id=4")
    c.execute("INSERT OR REPLACE INTO studio_image_cache(studio_id,url,mime,data,updated_at) VALUES(4,'','image/png',?,'2026-01-01')", (b"\x89PNG parity studio four",))
    digest = hashlib.sha1(pictures[0][1]).hexdigest()
    copy = data_dir / "cache" / "image_derivatives" / digest[:2] / f"{digest}.w240.jpg"
    copy.parent.mkdir(parents=True, exist_ok=True)
    copy.write_bytes(b"parity copy, 240 wide " * 8)


def settle_background_sweeps(db_path):
    """Do now what the server's background sweep does 20 s after it starts (link names found in file names, then list what is left under
    Unknown Performer / Unknown Studio). Otherwise each server makes those rows at its own moment during the comparison, and one answers with
    an Unknown Performer the other does not have yet. Run on the fixture, the sweep finds nothing left to do."""
    from telegram_archive.core.database import Database
    from telegram_archive.core.resource_registry import link_known_for_unmapped, link_unmapped_to_unknown
    db = Database(db_path)
    try:
        while link_known_for_unmapped(db):
            pass
        link_unmapped_to_unknown(db, pause=0)
    finally:
        close = getattr(db, "close", None)
        if callable(close):
            close()


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--data-dir", required=True, help="the Archive X data folder (ARCHIVE_X_DATA_DIR)")
    args = ap.parse_args()
    data = Path(args.data_dir).resolve()
    db_path = data / "database" / "archive.db"
    db_path.parent.mkdir(parents=True, exist_ok=True)
    from telegram_archive.core.database import Database
    Database(db_path)           # creates the schema and runs the migrations when the file is new
    c = sqlite3.connect(db_path, timeout=30)
    seed_videos(c)
    photos = seed_photos(c, data)
    seed_ai(c)
    seed_screen(c)
    seed_entity_images(c, data)
    c.commit()
    c.close()
    settle_background_sweeps(db_path)
    c = sqlite3.connect(db_path, timeout=30)
    library_views(c)      # opening a Database above re-created the server's views
    c.commit()
    n = c.execute("SELECT COUNT(*) FROM media").fetchone()[0]
    print(f"seeded {db_path}: {n} videos, {photos} photos")


if __name__ == "__main__":
    main()
