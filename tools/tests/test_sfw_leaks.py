"""Nothing adult in SFW: the places an adult name could still get through (management lists, provider searches, raw logs, matching)."""
import os
import sys
import tempfile

os.environ.update(ARCHIVE_X_DATA_DIR=tempfile.mkdtemp(prefix="axleak_"), ARCHIVE_X_AUTO_OPEN_BROWSER="0", ARCHIVE_X_LOCAL_RESCAN="0")
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.dirname(__file__))))
sys.path.insert(0, os.path.dirname(__file__))

from telegram_archive.core import content_mode as cm  # noqa: E402
from telegram_archive.core.database import Database  # noqa: E402
from telegram_archive.engines import screen_identify as sid  # noqa: E402

from test_local_folders import _client  # noqa: E402

M = "ZZADULT"


def _db(tmp_path):
    db = Database(tmp_path / "l.db")
    with db.lock:
        db.conn.execute("INSERT INTO channels(telegram_id,title,role,in_library,content_rating,holds,updated_at) VALUES('-1001',?,'available',1,'nsfw','both','2026-01-01')", (M + " Channel",))
        db.conn.execute("INSERT INTO channels(telegram_id,title,role,in_library,content_rating,holds,updated_at) VALUES('-1002','Films','available',1,'sfw','both','2026-01-01')")
        db.conn.execute("INSERT INTO channels(telegram_id,title,role,in_library,content_rating,holds,updated_at) VALUES('-1003','New channel','available',0,'nsfw','both','2026-01-01')")
        db.conn.commit()
    return db


def _nsfw(c, H):
    assert c.post("/api/content-mode", json={"mode": "nsfw", "new_pin": "2468"}, headers=H).status_code == 200


def test_the_channel_catalogue_does_not_list_adult_channels_in_sfw(tmp_path):
    db = _db(tmp_path)
    assert cm.hidden_channels(db) == {"-1001", "-1003"}              # every channel marked NSFW, in the library or not (a channel not sorted yet counts as NSFW)
    c, H = _client(db)
    assert sorted(r["title"] for r in c.get("/api/source-channels").json()) == ["Films"]
    _nsfw(c, H)
    assert sorted(r["title"] for r in c.get("/api/source-channels").json()) == ["Films", "New channel", M + " Channel"]
    assert cm.hidden_channels(db) == set()


def test_adult_provider_searches_are_not_available_in_sfw(tmp_path, monkeypatch):
    import telegram_archive.metadata.providers as providers
    asked = []

    async def fake(db, name, limit=8):
        asked.append(name)
        return [{"provider": "stashdb", "provider_id": "1", "name": M + " Person"}]
    monkeypatch.setattr(providers, "search_performer_providers", fake)
    monkeypatch.setattr(providers, "search_studio_providers", fake)
    db = _db(tmp_path)
    db.set_setting("stashdb_api_key", "k" * 20)
    c, H = _client(db)
    for url in ("/api/performers/provider-search?q=zzadult", "/api/studios/provider-search?q=zzadult", "/api/photos/faces/performers/provider-search?q=zzadult"):
        body = c.get(url).json()
        assert M not in str(body) and asked == [], (url, body)       # nothing is returned and the provider is not even asked
    assert c.post("/api/photos/faces/performers/import", json={"name": "X Y", "provider": "stashdb", "provider_id": "9"}, headers=H).status_code == 403
    _nsfw(c, H)
    for url in ("/api/performers/provider-search?q=zzadult", "/api/studios/provider-search?q=zzadult", "/api/photos/faces/performers/provider-search?q=zzadult"):
        assert M in str(c.get(url).json()), url                       # NSFW: unchanged
    assert len(asked) == 3


def test_raw_logs_and_reports_are_exported_from_nsfw_only(tmp_path):
    db = _db(tmp_path)
    db.log(M + " moved " + M + " file.mp4")
    c, H = _client(db)
    for url in ("/api/log/download", "/api/diagnostics/report", "/api/diagnostics/report/html", "/api/diagnostics/logs", "/api/diagnostics/logs.zip"):
        r = c.get(url)
        assert r.status_code == 403 and M not in r.text, url
    _nsfw(c, H)
    assert c.get("/api/log/download").status_code == 200


def test_a_cast_member_never_takes_over_an_adult_record_that_the_matcher_would_pick(tmp_path):
    db = _db(tmp_path)
    with db.lock:   # an adult performer known under a name that is an alias of the actor's spelling
        db.conn.execute("INSERT INTO performers(name,content_rating,aliases,canonical_key,normalized_name) VALUES('Mia Wallace','nsfw','[\"Mia Wallis\"]','mia wallace','mia wallace')")
        db.conn.commit()
    actor = sid._entity(db, "performers", "Mia Wallace", 1234)
    with db.reading() as c:
        rows = {r["name"]: r["content_rating"] for r in c.execute("SELECT name,content_rating FROM performers")}
    assert rows["Mia Wallace"] == "nsfw"                               # the adult record keeps its mark
    assert rows.get("Mia Wallace (Actor)") == "sfw" and actor is not None
    studio = sid._entity(db, "studios", "Some Studio")
    again = sid._entity(db, "studios", "Some Studio")
    assert studio == again                                              # the SFW record is found again, not duplicated


def test_an_empty_sfw_performer_list_does_not_fall_back_to_the_adult_ones(tmp_path):
    """The performer list retried an empty answer through an unfiltered connection (for a stale snapshot): in SFW with no movie cast yet, that returned every adult performer."""
    db = _db(tmp_path)
    with db.lock:
        db.conn.execute("INSERT INTO media(source_channel,source_message_id,filename,title,status,streamable) VALUES('-1001',1,'a.mp4','A','SCANNED',1)")
        db.conn.execute("INSERT INTO performers(name,content_rating,profile,provider_ids) VALUES(?, 'nsfw','bio','{}')", (M + " Performer",))
        db.conn.execute("INSERT INTO video_performers(video_id,performer_id) VALUES(1,1)")
        # library-ready, as the Library requires: snapshots, thumbnail and a playback representative
        db.conn.execute("INSERT OR IGNORE INTO resource_state(media_id,catalogue_state,metadata_state,entity_state,snapshot_state,updated_at) VALUES(1,'COMPLETE','COMPLETE','COMPLETE','READY','x')")
        db.conn.execute("UPDATE resource_state SET snapshot_state='READY',catalogue_state='COMPLETE' WHERE media_id=1")
        db.conn.execute("INSERT OR REPLACE INTO timeline_preview_cache(source_channel,video_message_id,path,status,duration,width,height,frame_count,version,updated_at) VALUES('-1001',1,'p','READY',100,1,1,36,7,'x')")
        db.conn.execute("INSERT OR REPLACE INTO thumbnail_cache(source_channel,video_message_id,mime,width,height,data,source,updated_at) VALUES('-1001',1,'image/jpeg',1,1,x'ffd8ffd9','playback-snapshot','x')")
        db.conn.execute("INSERT INTO asset_registry(media_id,entity_type,entity_id,asset_type,path,state,content_revision,created_at,updated_at) VALUES(1,'telegram_video','-1001:1','PLAYBACK_REPRESENTATIVE','p','READY',1,'x','x')")
        db.conn.commit()
    c, H = _client(db)
    assert c.get("/api/performers").json() == [] and M not in c.get("/api/performers?brief=1&limit=5000").text
    assert c.get("/api/studios").json() == [] and c.get("/api/tags").status_code == 200
    _nsfw(c, H)
    assert [r["name"] for r in c.get("/api/performers").json()] == [M + " Performer"]       # and NSFW still lists them


def test_job_text_and_transfer_console_are_blank_in_sfw(tmp_path):
    db = _db(tmp_path)
    jid = db.create_job("TELEGRAM_TRANSFER", "-1001", "-1002", False)
    db.update_job(jid, status="RUNNING", current_item=M + " file.mp4", current_operation="moving " + M)
    c, H = _client(db)
    body = str(c.get("/api/status").json())
    assert M not in body, body
    assert M not in str(c.get("/api/telegram-transfer").json())
    _nsfw(c, H)
    assert M in str(c.get("/api/status").json())


def test_a_channel_marked_nsfw_is_listed_nowhere_in_sfw_whether_or_not_it_is_in_the_library(tmp_path):
    """The four states a channel can be in: SFW or NSFW, in the library or not. Only the SFW ones may be named in SFW, on every list that names channels."""
    db = Database(tmp_path / "four.db")
    with db.lock:
        for tid, title, in_lib, rating in (("-1007", "ZZ-SFW-IN", 1, "sfw"), ("-1008", "ZZ-NSFW-IN", 1, "nsfw"), ("-1009", "ZZ-NSFW-OUT", 0, "nsfw"), ("-1010", "ZZ-SFW-OUT", 0, "sfw")):
            db.conn.execute("INSERT INTO channels(telegram_id,title,role,in_library,content_rating,holds,updated_at) VALUES(?,?,'available',?,?,'both','2026-01-01')", (tid, title, in_lib, rating))
        db.conn.commit()
    c, H = _client(db)

    def named():
        lists = {"source-channels": [r["title"] for r in c.get("/api/source-channels").json()],
                 "channel-marks": [r["title"] for r in c.get("/api/telegram/channel-marks").json()["channels"]]}
        return {k: sorted(t for t in v if t.startswith("ZZ-")) for k, v in lists.items()}
    assert named() == {"source-channels": ["ZZ-SFW-IN", "ZZ-SFW-OUT"], "channel-marks": ["ZZ-SFW-IN", "ZZ-SFW-OUT"]}      # no NSFW name, not even the one outside the library
    assert c.get("/api/telegram/channel-marks").json()["hidden"] == 2
    _nsfw(c, H)
    every = ["ZZ-NSFW-IN", "ZZ-NSFW-OUT", "ZZ-SFW-IN", "ZZ-SFW-OUT"]
    assert named() == {"source-channels": every, "channel-marks": every}                                                  # NSFW mode manages them all


def test_library_health_lists_only_the_current_modes_jobs_and_previews(tmp_path):
    db = _db(tmp_path)
    with db.lock:
        for ch, rating in (("-1005551", "nsfw"), ("-1006661", "sfw")):
            db.conn.execute("INSERT INTO channels(telegram_id,title,role,in_library,content_rating,holds,updated_at) VALUES(?,?,'available',1,?,'both','2026-01-01')", (ch, ch, rating))
        rows = [("-1005551", 1), ("-1006661", 2), ("-1777777", 3)]       # the last one names a channel the library does not know: NSFW
        for ch, msg in rows:
            db.conn.execute("INSERT INTO timeline_preview_cache(source_channel,video_message_id,path,status,updated_at,frames_path,frame_count) "
                            "VALUES(?,?,'/nowhere/sheet.jpg','READY','2026-01-01','',0)", (ch, msg))
        jobs = [("j-adult", "-1005551", M + " file.mp4"), ("j-films", "-1006661", "film.mp4"), ("j-backup", None, "backup")]
        for jid, ch, item in jobs:
            db.conn.execute("INSERT INTO jobs(id,job_type,source_channel,status,current_item,error,created_at,updated_at,admission_state,admission_reason,"
                            "priority,attempt,worker_state,retry_count,max_retries,failure_class,resource_requirements) "
                            "VALUES(?,'TELEGRAM_TRANSFER',?,'PAUSED',?,'','2020-01-01','2020-01-01','ADMITTED','',0,0,'IDLE',0,0,'','{}')", (jid, ch, item))
        db.conn.commit()
    c, H = _client(db)

    def report():
        r = c.get("/api/operations/library-health?limit=100&stale_job_hours=24", headers=H)
        assert r.status_code == 200, r.text
        return r.json()

    sfw = report()
    assert M not in str(sfw)
    assert [j["id"] for j in sfw["details"]["stale_jobs"]] == ["j-films", "j-backup"]
    assert [(p["channel_id"], p["message_id"]) for p in sfw["details"]["missing_preview_files"]] == [("-1006661", 2)]
    assert sfw["summary"]["stale_jobs"] == 2 and sfw["summary"]["ready_preview_rows_checked"] == 1
    _nsfw(c, H)
    nsfw = report()
    assert sorted(j["id"] for j in nsfw["details"]["stale_jobs"]) == ["j-adult", "j-backup"]
    assert sorted(p["message_id"] for p in nsfw["details"]["missing_preview_files"]) == [1, 3]
    assert list(nsfw["details"]["stale_jobs"][0]) == ["id", "job_type", "status", "updated_at", "current_item", "error"]
    assert nsfw["summary"]["active_media"] == sfw["summary"]["active_media"]      # the counts are of the whole library, as before


def test_metadata_provenance_shows_only_the_current_modes_videos(tmp_path):
    db = _db(tmp_path)
    with db.lock:
        for mid, ch in ((1, "-1001"), (2, "-1002")):
            db.conn.execute("INSERT INTO media(id,source_channel,source_message_id,filename,title,status) VALUES(?,?,10,'v.mp4','V','ACTIVE')", (mid, ch))
            db.conn.execute("INSERT INTO provider_field_sources(media_id,field,provider,provider_record_id,value_hash,confidence,is_effective,updated_at) "
                            "VALUES(?,'title','tpdb',?,'h',1.0,1,'2026-01-01')", (mid, M + str(mid)))
        db.conn.commit()
    c, H = _client(db)

    def records(mid):
        r = c.get(f"/api/metadata/provenance/{mid}", headers=H)
        assert r.status_code == 200, r.text
        return [x["provider_record_id"] for x in r.json()]

    assert records(1) == [] and records(2) == [M + "2"]       # the adult video's provider ids are not shown in SFW
    _nsfw(c, H)
    assert records(1) == [M + "1"] and records(2) == []


def test_the_performer_duplicate_review_and_its_cleanup_stay_in_the_current_mode(tmp_path):
    db = _db(tmp_path)
    with db.lock:
        for pid, name, rating in ((1, "Ava Stone", "nsfw"), (2, "ava stone", "sfw"), (3, "Bea Lane", "sfw"), (4, "bea-lane", "sfw"),
                                  (5, M + " Star", "nsfw"), (6, M.lower() + " star", "nsfw")):
            db.conn.execute("INSERT INTO performers(id,name,normalized_name,content_rating) VALUES(?,?,?,?)", (pid, name, name.lower(), rating))
        db.conn.commit()
    c, H = _client(db)

    def audit():
        r = c.get("/api/performers/duplicate-audit", headers=H)
        assert r.status_code == 200, r.text
        body = r.json()
        return body, sorted(sorted(p["id"] for p in g["performers"]) for g in body["groups"] if g["kind"] != "junk_fragment")

    def remaining():
        with db.lock:
            return sorted(r[0] for r in db.conn.execute("SELECT id FROM performers WHERE id BETWEEN 1 AND 6"))

    body, groups = audit()
    assert groups == [[3, 4]] and M not in str(body) and M.lower() not in str(body), body   # the adult namesake of Ava is not paired with her in SFW
    r = c.post("/api/performers/duplicate-audit/auto-cleanup", headers=H)
    assert r.status_code == 200, r.text
    assert M not in str(r.json()), r.json()
    assert remaining() in ([1, 2, 4, 5, 6], [1, 2, 3, 5, 6]), (r.json(), remaining())   # only the two SFW Beas became one
    _nsfw(c, H)
    body, groups = audit()
    assert groups == [[5, 6]], body                                                     # and the SFW Ava is not paired with the adult one in NSFW
    assert c.post("/api/performers/duplicate-audit/auto-cleanup", headers=H).status_code == 200
    assert {1, 2} <= set(remaining()) and len({5, 6} & set(remaining())) == 1          # one record each for the two Avas: never merged across modes
