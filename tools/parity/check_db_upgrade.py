"""Old databases upgraded by Python and by the Rust tool (`ax-server tool db-upgrade`) must come out the same.

    python tools/parity/check_db_upgrade.py target/release/ax-server [case ...]

There are no real old databases to test with, so each case "ages" a database Python just made: it takes away what one opening step adds
(a column, a table, an index, a trigger, a view) or writes the rows a repair is for. Each case is then copied twice; Python's `Database()`
opens one copy and the Rust tool the other, each with its own data folder. The two must have the same schema (every `sqlite_master` row, in
order), the same rows in every table, the same database settings and the same sealed secrets and provider-keys files. Times written during
the run are compared as `<now>`.

Prints one line per case and exits 1 when any case differs.
"""
from __future__ import annotations

import json
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
os.environ.setdefault("ARCHIVE_X_ENCRYPTION_KEY", "upgrade-check-" + "k" * 32)

from telegram_archive import config  # noqa: E402
from telegram_archive.core import encrypted_files  # noqa: E402

STAMP = re.compile(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\+00:00")


# ---------------------------------------------------------------------------------------------------------------------------------------
# Making old databases
# ---------------------------------------------------------------------------------------------------------------------------------------

def _drop_dependents(con: sqlite3.Connection) -> None:
    """Views and triggers name columns, so they go before a column can (the upgrade makes them all again)."""
    for kind, name in con.execute("SELECT type, name FROM sqlite_master WHERE type IN ('view','trigger') ORDER BY type").fetchall():
        con.execute(f'DROP {kind.upper()} IF EXISTS "{name}"')


def drop_columns(con: sqlite3.Connection, table: str, *columns: str) -> None:
    _drop_dependents(con)
    for col in columns:
        for (name,) in con.execute("SELECT name FROM sqlite_master WHERE type='index' AND tbl_name=? AND sql IS NOT NULL", (table,)).fetchall():
            cols = [r[2] for r in con.execute(f'PRAGMA index_info("{name}")')]
            sql = con.execute("SELECT sql FROM sqlite_master WHERE name=?", (name,)).fetchone()[0]
            if col in cols or re.search(rf"\b{col}\b", sql):
                con.execute(f'DROP INDEX "{name}"')
        con.execute(f'ALTER TABLE "{table}" DROP COLUMN "{col}"')


def drop(con: sqlite3.Connection, kind: str, *names: str) -> None:
    for name in names:
        con.execute(f'DROP {kind} IF EXISTS "{name}"')


def setting(con: sqlite3.Connection, key: str, value, raw: bool = False) -> None:
    con.execute("INSERT OR REPLACE INTO settings(key,value) VALUES(?,?)", (key, value if raw else json.dumps(value)))


def base_rows(con: sqlite3.Connection) -> None:
    """A small library: two channels, five videos with performers, studios and tags, the state rows a prepared video has."""
    now = "2026-01-01T00:00:00+00:00"
    con.executemany("INSERT INTO channels(telegram_id,title,content_rating,holds,updated_at) VALUES(?,?,?,?,?)",
                    [("-1001001", "Main", "nsfw", "both", now), ("-1001002", "Films", "sfw", "both", now)])
    for i in range(1, 6):
        ch = "-1001001" if i < 4 else "-1001002"
        con.execute("INSERT INTO media(id,source_channel,source_message_id,filename,title,size,duration,width,height,status,streamable,"
                    "metadata_source,identification_state,created_at,updated_at,upload_date) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                    (i, ch, 100 + i, f"Video {i}.mp4", f"Video {i}", 1000 * i, 60.5 * i, 1920, 1080, "OK", 1,
                     "tpdb" if i % 2 else None, "MATCHED" if i % 2 else None, now, now, now))
    con.executemany("INSERT INTO performers(id,name,normalized_name,canonical_key,aliases,provider_ids) VALUES(?,?,?,?,?,?)",
                    [(1, "Anna Bell", "anna bell", "annabell", "[]", '{"tpdb": "p1"}'), (2, "Unknown Performer", "unknown performer", "unknownperformer", "[]", "{}"),
                     (3, "Zoë O'Neil", "zoe o'neil", "zoeoneil", "[]", "{}")])
    con.executemany("INSERT INTO studios(id,name,normalized_name,canonical_key,aliases) VALUES(?,?,?,?,?)",
                    [(1, "Blue Room", "blue room", "blueroom", "[]"), (2, "Unknown Studio", "unknown studio", "unknownstudio", "[]")])
    con.executemany("INSERT INTO tags(id,name,normalized_name) VALUES(?,?,?)", [(1, "Outdoor", "outdoor"), (2, "Indoor", "indoor")])
    con.executemany("INSERT INTO video_performers(video_id,performer_id,confidence) VALUES(?,?,?)", [(1, 1, 1.0), (2, 1, 1.0), (3, 3, 0.9)])
    con.executemany("INSERT INTO video_studios(video_id,studio_id,confidence) VALUES(?,?,?)", [(1, 1, 1.0), (4, 1, 1.0)])
    con.executemany("INSERT INTO video_tags(video_id,tag_id,confidence) VALUES(?,?,?)", [(1, 1, 1.0), (5, 2, 1.0)])
    con.execute("UPDATE resource_state SET catalogue_state='COMPLETE',metadata_state='COMPLETE',entity_state='COMPLETE',snapshot_state='READY' WHERE media_id IN (1,2)")
    for i in (1, 2):
        con.execute("INSERT INTO timeline_preview_cache(source_channel,video_message_id,path,status,frame_count,version,updated_at) VALUES(?,?,?,?,?,?,?)",
                    ("-1001001", 100 + i, f"p{i}.jpg", "READY", 36, 6, now))
        con.execute("INSERT INTO thumbnail_cache(source_channel,video_message_id,data,mime,source,updated_at) VALUES(?,?,?,?,?,?)",
                    ("-1001001", 100 + i, b"\xff\xd8thumb", "image/jpeg", "playback-snapshot", now))
        con.execute("INSERT INTO asset_registry(media_id,entity_type,entity_id,asset_type,path,state,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?)",
                    (i, "telegram_video", f"-1001001:{100 + i}", "PLAYBACK_REPRESENTATIVE", f"r{i}.jpg", "READY", now, now))
    con.execute("INSERT INTO jobs(id,job_type,status,created_at,updated_at) VALUES('job-1','scan','DONE',?,?)", (now, now))
    con.execute("INSERT INTO ai_investigations(title,created_at,updated_at) VALUES('Old question',?,?)", (now, now))


def age_everything(con: sqlite3.Connection) -> None:
    """The oldest shape these steps know: none of the views, triggers or later tables, and the early columns only."""
    _drop_dependents(con)
    drop(con, "TABLE", "ax_library_ready", "telegram_document_registry", "telegram_document_locations", "telegram_move_cleanup",
         "telegram_channel_registry_state", "archive_x_deliveries", "job_dependencies", "job_executions", "execution_lane_slots",
         "entity_merge_audit", "screen_titles", "screen_episodes", "media_screen", "local_sources", "local_video_files", "data_versions")
    drop_columns(con, "media", "video_phash", "uploaded_oshash", "identification_state")
    drop_columns(con, "performers", "image_crop_version", "name_locked")
    drop_columns(con, "channels", "holds", "content_rating")
    drop_columns(con, "jobs", "worker_state", "resource_requirements", "admission_state")
    drop_columns(con, "job_journal", "event_id", "retry_count")
    drop_columns(con, "resource_leases", "state", "last_heartbeat")
    drop_columns(con, "ai_investigations", "local_session_id")
    setting(con, "search_index_version", "search-index-v1")


def _case(fn):
    CASES.append((fn.__name__.removeprefix("case_"), (fn.__doc__ or "").strip().splitlines()[0], fn))
    return fn


CASES: list = []


@_case
def case_current(con):
    """A database Python made with this version: nothing to change."""


@_case
def case_oldest(con):
    """Every step at once on the oldest shape."""
    age_everything(con)


@_case
def case_ai_tables(con):
    """ai_persistence.ensure_schema: the assistant's tables and indexes."""
    drop(con, "TABLE", "ai_chat_messages", "ai_observations", "ai_evidence_history")
    drop(con, "INDEX", "idx_ai_investigations_updated")


@_case
def case_ai_legacy_session(con):
    """migrate_legacy_schema: the old OpenAI conversation id becomes the local session id."""
    drop_columns(con, "ai_investigations", "local_session_id")
    con.execute("ALTER TABLE ai_investigations ADD COLUMN openai_conversation_id TEXT")
    con.execute("UPDATE ai_investigations SET openai_conversation_id='conv_123'")
    setting(con, "openai_model", "gpt")
    setting(con, "ai_openai_conversation_id", "conv_123")


@_case
def case_init_tables(con):
    """init_schema's script: tables, indexes and seed rows of the main schema."""
    drop(con, "TABLE", "watch_history", "entity_favorites", "scene_markers", "reference_aliases", "photo_library_items")
    drop(con, "INDEX", "idx_media_source_message", "idx_events_created")


@_case
def case_search_tables(con):
    """The four full-text tables, rebuilt from the library."""
    drop(con, "TABLE", "media_fts", "performer_fts", "tag_fts", "studio_fts")


@_case
def case_columns(con):
    """_migrate_columns: the columns added since a table was first made, and its later tables."""
    drop_columns(con, "media", "caption", "provider_payload", "video_phash", "uploaded_probe_json")
    drop_columns(con, "performers", "image_locked", "profile_locked", "gender")
    drop_columns(con, "studios", "image_source", "name_locked")
    drop_columns(con, "tags", "normalized_name")
    drop_columns(con, "thumbnail_cache", "visual_hash")
    drop_columns(con, "scene_markers", "provider_marker_id", "source")
    drop_columns(con, "photo_library_items", "local_sha256", "cached_at")
    drop(con, "TABLE", "transfer_locations", "metadata_mapping_locks", "entity_metadata", "screen_titles")


@_case
def case_screen_parser(con):
    """media_screen from 30.4.0, without its parser column."""
    drop_columns(con, "media_screen", "parser")


@_case
def case_visibility_columns(con):
    """content_mode.VISIBILITY_COLUMNS: the SFW / NSFW marks of channels and entities."""
    drop_columns(con, "channels", "in_library", "content_rating", "holds")
    drop_columns(con, "performers", "content_rating", "tmdb_id")
    drop_columns(con, "tags", "content_rating")


@_case
def case_entity_identity(con):
    """_migrate_entity_identity: keys filled in, formatting duplicates merged into one record."""
    drop(con, "INDEX", "uq_performers_canonical_key", "uq_studios_canonical_key")
    drop(con, "TABLE", "entity_merge_audit")
    con.executemany("INSERT INTO performers(id,name,canonical_key,normalized_name,aliases,provider_ids,image,profile,image_locked) VALUES(?,?,?,?,?,?,?,?,?)",
                    [(10, "Sarah Vandella", "", "", None, '{"tpdb": "a"}', "", "bio a", 0), (11, "sarah-vandella", "", "", '["SV"]', '{"tpdb": "b", "stash": ["s1"]}', "", "", 0),
                     (12, "SARAH VANDELLA", None, None, None, None, "img2.jpg", "bio c", 1),
                     # the survivor (it has the provider ids) keeps its locked empty picture
                     (13, "Kim Lee", "", "", "[]", '{"tpdb": "k"}', "", "", 1), (14, "kim  lee", "", "", "[]", None, "kim.jpg", "kim bio", 0)])
    con.executemany("INSERT INTO video_performers(video_id,performer_id,confidence) VALUES(?,?,?)", [(4, 11, 0.5), (5, 12, 0.7), (1, 12, 0.7)])
    con.execute("INSERT INTO local_video_performers(video_id,performer_id,created_at) VALUES(2,12,'2026-01-01')")
    con.executemany("INSERT INTO studios(id,name,canonical_key,normalized_name,aliases,provider_ids) VALUES(?,?,?,?,?,?)",
                    [(10, "Red Door", "", "", None, None), (11, "red.door", "", "", "[]", '{"x": 1}')])
    con.execute("INSERT INTO video_studios(video_id,studio_id,confidence) VALUES(5,11,1.0)")


@_case
def case_unsafe_title_references(con):
    """_repair_unsafe_title_references: videos linked by a title-only scene key go back to identification."""
    con.execute("INSERT INTO reference_keys(canonical_key,title,updated_at) VALUES('title:video 1','Video 1','2026')")
    con.execute("INSERT INTO reference_keys(canonical_key,title,updated_at) VALUES('code:abc','ABC','2026')")
    con.executemany("INSERT INTO reference_aliases(normalized_filename,canonical_key,source_channel,source_message_id,created_at) VALUES(?,?,?,?,?)",
                    [("Video 1", "title:video 1", "-1001001", 101, "2026"), ("Video 1b", "title:video 1", "-1001001", "102", "2026"), ("ABC", "code:abc", "-1001001", 103, "2026")])


@_case
def case_ambiguous_titles(con):
    """_repair_ambiguous_title_mappings: one title, two casts; the provider links of the unverified ones are removed."""
    con.execute("DELETE FROM settings WHERE key='v18.25_ambiguous_title_repair_done'")
    con.execute("UPDATE media SET title='The Pizza Can Wait!' WHERE id IN (1,2,3)")
    con.execute("UPDATE media SET title='the pizza -- can wait', provider_scene_id='sc9' WHERE id=4")
    con.execute("UPDATE media SET identification_state='VERIFIED' WHERE id=3")


@_case
def case_search_rebuild(con):
    """_rebuild_search_indexes: an index out of step with its table is made again."""
    con.execute("DELETE FROM performer_fts")
    con.execute("UPDATE tags SET normalized_name=NULL")
    con.execute("UPDATE studios SET normalized_name='stale'")


@_case
def case_search_names(con):
    """_refresh_normalized_names on indexes that are in step: only the search names change."""
    con.execute("UPDATE performers SET normalized_name='' WHERE id=3")
    con.execute("UPDATE tags SET normalized_name=0 WHERE id=1")
    con.execute("INSERT INTO tags(id,name,normalized_name) VALUES(3,'日本',NULL)")   # no ASCII at all: its search name is empty, as it is stored


@_case
def case_search_triggers(con):
    """_install_search_triggers: missing ones made, old INSERT OR REPLACE ones replaced."""
    drop(con, "TRIGGER", "media_fts_ai", "tag_fts_ad")
    drop(con, "TRIGGER", "performer_fts_au")
    con.execute("CREATE TRIGGER performer_fts_au AFTER UPDATE OF name,aliases ON performers BEGIN INSERT OR REPLACE INTO performer_fts(rowid,name,aliases) VALUES(new.id,new.name,new.aliases); END")


@_case
def case_late_indexes(con):
    """The indexes made after the column pass."""
    drop(con, "INDEX", "idx_media_metadata_source", "idx_media_thumbnail_updated", "idx_tags_name_id", "idx_studios_image_state")


@_case
def case_resource_tables(con):
    """resource_registry: the registry tables, the open-state repairs and the Library views."""
    _drop_dependents(con)
    drop(con, "TABLE", "work_registry", "resource_events")
    drop(con, "INDEX", "idx_resource_state_catalogue_open", "idx_asset_registry_state")
    con.execute("DELETE FROM resource_state WHERE media_id=5")
    con.execute("UPDATE resource_state SET catalogue_state='UNKNOWN' WHERE media_id=3")
    con.execute("UPDATE media SET metadata_source='suggested' WHERE id=4")
    con.execute("UPDATE resource_state SET metadata_state='UNKNOWN' WHERE media_id=4")
    con.execute("UPDATE resource_state SET metadata_state='STALE', provider_state='STALE' WHERE media_id=1")


@_case
def case_library_ready_old_table(con):
    """library_ready.install: a table from before it kept the channel is made again and refilled."""
    for (name,) in con.execute("SELECT name FROM sqlite_master WHERE type='trigger' AND name LIKE 'ax_lr_%'").fetchall():
        drop(con, "TRIGGER", name)   # that version's triggers did not write the channel either
    drop(con, "TABLE", "ax_library_ready")
    con.execute("CREATE TABLE ax_library_ready (media_id INTEGER PRIMARY KEY)")
    con.execute("INSERT INTO ax_library_ready VALUES (4)")


@_case
def case_library_ready_lost_table(con):
    """library_ready.guard: triggers left without their table."""
    drop(con, "TABLE", "ax_library_ready")


@_case
def case_library_ready_unfilled(con):
    """library_ready.install: no marker, so the table is filled from the rule."""
    con.execute("DELETE FROM settings WHERE key='ax_library_ready_v1'")
    con.execute("DELETE FROM ax_library_ready")
    drop(con, "TRIGGER", "ax_lr_resource_state_update_scoped")
    con.execute("CREATE TRIGGER ax_lr_resource_state_update AFTER UPDATE ON resource_state BEGIN SELECT 1; END")


@_case
def case_change_tracking(con):
    """change_tracking: the counters and their triggers, from before V29.4.131."""
    for (name,) in con.execute("SELECT name FROM sqlite_master WHERE type='trigger' AND name LIKE 'axcv_%'").fetchall():
        drop(con, "TRIGGER", name)
    drop(con, "TABLE", "data_versions")


@_case
def case_change_tracking_partial(con):
    """change_tracking: some triggers missing (a table that came later), and a missing scope row."""
    drop(con, "TRIGGER", "axcv_media_insert", "axcv_settings_update", "axcv_channels_delete")
    con.execute("DELETE FROM data_versions WHERE scope='channels'")


@_case
def case_telegram_registry(con):
    """telegram_registry: the registry tables, the stale staging rows (once) and a row for every known video."""
    drop(con, "TABLE", "telegram_move_cleanup")
    con.execute("DELETE FROM settings WHERE key='telegram_registry_stale_rows_removed_v1'")
    con.execute("DELETE FROM telegram_document_locations")
    con.execute("DELETE FROM telegram_document_registry")
    con.execute("INSERT INTO telegram_document_registry(registry_key,created_at,updated_at) VALUES('legacy:local_upload:5','2026','2026')")
    con.execute("INSERT INTO telegram_document_locations(channel_id,message_id,registry_key,last_seen_at) VALUES('local_upload',5,'legacy:local_upload:5','2026')")
    con.execute("INSERT INTO telegram_channel_registry_state(channel_id,updated_at) VALUES('content_automation','2026')")
    con.execute("INSERT INTO media(id,source_channel,source_message_id,filename,created_at,updated_at,thumbnail_message_id) VALUES(9,'local_upload',7,'x.mp4','2026','2026',0)")
    con.execute("UPDATE media SET thumbnail_message_id=55, caption='hello' WHERE id=2")


@_case
def case_job_orchestration(con):
    """_migrate_job_orchestration_schema_locked: the admission columns, the dependency and execution tables, the lanes and leases."""
    drop_columns(con, "jobs", "priority", "next_run_at", "deadline_at", "max_retries", "failure_class")
    drop(con, "TABLE", "job_dependencies", "job_executions", "execution_lane_slots")
    con.execute("INSERT INTO jobs(id,job_type,status,created_at,updated_at,admission_state,admission_updated_at) VALUES('job-2','scan','QUEUED','2026','2026-02','',NULL)")


@_case
def case_resource_leases(con):
    """_migrate_resource_lease_schema_locked: an old lease table gets its lifecycle columns, filled from the old ones."""
    drop(con, "TABLE", "resource_leases")
    con.execute("CREATE TABLE resource_leases (resource_key TEXT PRIMARY KEY, job_id TEXT, owner_launch_id TEXT NOT NULL, acquired_at TEXT NOT NULL, updated_at TEXT NOT NULL)")
    con.execute("INSERT INTO resource_leases VALUES('telegram','job-1','launch-1','2026-01-01','2026-01-02')")


@_case
def case_job_journal(con):
    """_migrate_job_journal_schema_locked: the event columns and their indexes."""
    drop_columns(con, "job_journal", "from_status", "payload", "error_type")
    drop(con, "INDEX", "idx_job_journal_event")


@_case
def case_rekey_marker(con):
    """_repair_legacy_catalogue_ids: no raw channel ids anywhere, so only the channel set's marker is written."""
    con.execute("DELETE FROM settings WHERE key='legacy_channel_rekey_clean_v1'")


@_case
def case_fake_videos(con):
    """_repair_legacy_catalogue_ids: pictures early scans took for videos (*.jpg.mp4) are removed with their links."""
    con.execute("UPDATE media SET filename='cover.JPG.mp4' WHERE id=5")
    con.execute("UPDATE media SET filename='still.webp.mp4' WHERE id=3")


NOW = "2026-01-01T00:00:00+00:00"


def _media(con, media_id: int, channel: str, message_id: int, **fields) -> None:
    row = {"id": media_id, "source_channel": channel, "source_message_id": message_id, "filename": f"Video {media_id}.mp4", "title": f"Video {media_id}",
           "size": 1000, "duration": 60.0, "width": 1920, "height": 1080, "status": "OK", "streamable": 1, "created_at": NOW, "updated_at": NOW,
           "upload_date": NOW, **fields}
    con.execute(f"INSERT INTO media({','.join(row)}) VALUES({','.join('?' * len(row))})", list(row.values()))


def _preview(con, channel: str, message_id: int, folder: str = "") -> None:
    path = f"/old/player_cache/preview_frames/{folder or channel}/{message_id}_v7.frames"
    con.execute("INSERT INTO timeline_preview_cache(source_channel,video_message_id,path,frames_path,status,frame_count,version,updated_at) "
                "VALUES(?,?,?,?,?,?,?,?)", (channel, message_id, path + "/frame_03.jpg", path, "READY", 36, 7, NOW))


def _thumb(con, channel: str, message_id: int) -> None:
    con.execute("INSERT INTO thumbnail_cache(source_channel,video_message_id,data,mime,source,updated_at) VALUES(?,?,?,?,?,?)",
                (channel, message_id, f"thumb {channel} {message_id}".encode(), "image/jpeg", "playback-snapshot", NOW))


def _asset(con, media_id, entity_id: str, path: str = "r.jpg") -> None:
    con.execute("INSERT INTO asset_registry(media_id,entity_type,entity_id,asset_type,path,state,size_bytes,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?,?)",
                (media_id, "telegram_video", entity_id, "PLAYBACK_REPRESENTATIVE", path, "READY", 0 if media_id else 512, NOW, NOW))


@_case
def case_peer_ids(con):
    """repair_legacy_channel_peer_ids: videos, cache rows, assets, frames and delivery history under a raw id move to the channel's id."""
    raw, marked = "1002", "-1001002"
    con.execute("UPDATE media SET source_channel=? WHERE id=5", (raw,))
    _media(con, 6, raw, 104, filename="Video 4 copy.mp4", title="", width=1280, duration=0, metadata_source="tpdb")
    _media(con, 10, raw, 0, filename="No message.mp4")     # no message id: left to the rekey, which moves it without a new time
    con.execute("UPDATE media SET duration=0, metadata_source=NULL WHERE id=4")
    con.execute("INSERT INTO video_tags(video_id,tag_id,confidence) VALUES(6,1,0.8)")
    con.execute("INSERT INTO video_performers(video_id,performer_id,confidence) VALUES(6,3,0.5)")
    con.execute("INSERT INTO local_video_performers(video_id,performer_id,created_at) VALUES(6,1,?)", (NOW,))
    con.execute("INSERT INTO video_studios(video_id,studio_id,confidence) VALUES(6,1,1.0)")
    for mid in (104, 105):
        _thumb(con, raw, mid)
    _thumb(con, marked, 104)
    _preview(con, raw, 105)
    _asset(con, 5, f"{raw}:105")
    _asset(con, 6, f"{raw}:104")
    _asset(con, 4, f"{marked}:104")
    con.execute("INSERT INTO watch_history(media_id,position,duration,play_count,total_watch_seconds,last_played_at,completed,updated_at) "
                "VALUES(6,50,100,3,120,'2026-02-01',0,'2026-02-01'),(4,10,100,1,10,'2025-01-01',1,'2025-01-01')")
    con.execute("INSERT OR REPLACE INTO resource_state(media_id,catalogue_state,snapshot_state,content_revision,updated_at) VALUES(6,'COMPLETE','READY',4,?)", (NOW,))
    con.execute("UPDATE resource_state SET snapshot_state='PENDING', content_revision=2 WHERE media_id=4")
    con.execute("INSERT INTO metadata_suggestions(video_id,provider,confidence,status,created_at,updated_at) VALUES(6,'tpdb',0.7,'PENDING',?,?)", (NOW, NOW))
    for dest, mid in ((raw, 50), (marked, 50), (raw, 51)):
        con.execute("INSERT INTO archive_x_deliveries(source_kind,source_channel,source_message_id,destination_channel,destination_video_message_id,"
                    "destination_thumbnail_message_id,identity_key,filename,file_size,duration,width,height,fps,bitrate,codec,audio_codec,caption,"
                    "action,status,verified_at,error,created_at,updated_at) VALUES('local','',0,?,?,0,?,'f',1,1,1,1,1,1,'','','','copy','VERIFIED',?,'',?,?)",
                    (dest, mid, f"k{dest}{mid}", NOW, NOW, NOW))
        con.execute("INSERT INTO automation_delivery_fingerprints(destination_channel,destination_video_id,item_key,raw_oshash,created_at) VALUES(?,?,?,?,?)",
                    (dest, mid, f"i{dest}{mid}", "h", NOW))
    con.execute("INSERT INTO transfer_locations(source_channel,source_message_id,destination_channel,destination_message_id,action,status,transferred_at) "
                "VALUES('-1001001',101,?,9,'copy','DONE',?)", (raw, NOW))
    con.execute("INSERT INTO automation_items(item_key,source_url,title,retry_count,status,destination_channel,destination_video_id,created_at,updated_at) "
                "VALUES('a1','u','t',0,'DONE',?,50,?,?)", (raw, NOW, NOW))
    FRAME_DIRS[f"{raw}/105_v7.frames"] = "ready"


@_case
def case_peer_ids_short(con):
    """repair_legacy_channel_peer_ids for a group id (-N) beside a channel with the same raw id (the -100N one wins); short frame sets are PENDING."""
    raw, marked = "5005", "-5005"
    con.execute("INSERT INTO channels(telegram_id,title,content_rating,holds,updated_at) VALUES(?,?,?,?,?)", (marked, "Group", "sfw", "both", NOW))
    # a second channel whose raw id is the same: the -100 one wins, whatever the order
    con.execute("INSERT INTO channels(telegram_id,title,content_rating,holds,updated_at) VALUES(?,?,?,?,?)", ("-1005005", "Also 5005", "sfw", "both", NOW))
    _media(con, 9, raw, 2)
    _media(con, 7, raw, 1)
    _preview(con, raw, 2)
    FRAME_DIRS[f"{raw}/2_v7.frames"] = "same"     # 36 frames, all one picture: not ready
    # read in telegram_id order "-0707" comes before "-1000707": the -100 one must still win (and "0707" is 707 in a folder name)
    for tid in ("-0707", "-1000707"):
        con.execute("INSERT INTO channels(telegram_id,title,content_rating,holds,updated_at) VALUES(?,?,?,?,?)", (tid, tid, "sfw", "both", NOW))
    _media(con, 14, "0707", 5)
    _preview(con, "0707", 5)
    FRAME_DIRS["707/5_v7.frames"] = "ready"
    # a group's video twice, under its id and its raw id: the raw copy hands over its links (no rekey follows for a group)
    con.execute("INSERT INTO channels(telegram_id,title,content_rating,holds,updated_at) VALUES(?,?,?,?,?)", ("-6006", "Other group", "sfw", "both", NOW))
    _media(con, 11, "-6006", 3)
    _media(con, 12, "6006", 3)
    con.execute("INSERT INTO video_tags(video_id,tag_id,confidence) VALUES(12,1,0.8)")
    con.execute("INSERT INTO video_studios(video_id,studio_id,confidence) VALUES(12,1,1.0)")
    con.execute("INSERT INTO video_performers(video_id,performer_id,confidence) VALUES(12,1,0.9)")
    con.execute("INSERT INTO local_video_performers(video_id,performer_id,created_at) VALUES(12,3,?)", (NOW,))
    _thumb(con, raw, 1)
    _preview(con, raw, 1)
    _asset(con, 7, f"{raw}:1")
    FRAME_DIRS[f"{raw}/1_v7.frames"] = "partial"


@_case
def case_stranded_frames(con):
    """Cache rows, assets and frame folders left under a raw id by an older repair that moved only the videos; a worse folder is replaced."""
    raw, marked = "1001", "-1001001"
    _preview(con, raw, 101)          # the channel's own row exists: the raw one goes
    _preview(con, raw, 103)          # moved
    _thumb(con, raw, 103)
    _asset(con, None, f"{raw}:777")  # an asset alone: its message id is looked at too
    FRAME_DIRS[f"{raw}/101_v7.frames"] = "ready"
    FRAME_DIRS[f"{marked}/101_v7.frames"] = "partial"
    FRAME_DIRS[f"{marked}/101_v7.frames.legacy-backup"] = "partial"
    FRAME_DIRS[f"{raw}/102_v6.frames"] = "partial"   # found by the folder name alone
    FRAME_DIRS[f"{raw}/notes.txt"] = "file"
    FRAME_DIRS[f"{marked}/notes.txt"] = "file"      # the channel's copy wins


@_case
def case_rekey_rows(con):
    """rekey_legacy_channel_rows: document locations and registry, channel scan state, the inventory high-water mark and the channel row."""
    raw, marked = "1001", "-1001001"
    def loc(ch, mid, key):
        con.execute("INSERT INTO telegram_document_locations(channel_id,message_id,registry_key,location_state,last_seen_at) VALUES(?,?,?,'KNOWN',?)",
                    (ch, mid, key, NOW))
    def reg(key, state, prepared="{}", oshash=""):
        con.execute("INSERT INTO telegram_document_registry(registry_key,identity_kind,size_bytes,duration,width,height,companion_message_ids_json,"
                    "known_state,prepared_state,prepared_at,prepared_json,oshash,created_at,updated_at) VALUES(?,?,1,1,1,1,'[]','KNOWN',?,?,?,?,?,?)",
                    (key, "legacy", state, NOW if state == "PREPARED" else None, prepared, oshash, NOW, NOW))
    loc(raw, 101, f"legacy:{raw}:101")
    reg(f"legacy:{raw}:101", "PREPARED", '{"a":1}', "os1")
    loc(raw, 102, f"legacy:{raw}:102")
    loc(marked, 102, f"legacy:{marked}:102")
    reg(f"legacy:{raw}:102", "PREPARED", '{"b":2}', "os2")
    reg(f"legacy:{marked}:102", "KNOWN")
    reg(f"legacy:{raw}:998", "PREPARED", '{"c":3}')
    reg(f"legacy:{marked}:998", "PREPARED", '{"d":4}')
    reg(f"legacy:{raw}:999", "KNOWN")
    con.execute("INSERT INTO telegram_channel_registry_state(channel_id,high_water_mark,last_scan_at,last_scan_status,last_scan_detail,updated_at) "
                "VALUES(?,500,'2026-03-01','COMPLETE','',?),(?,300,NULL,'FAILED','',?)", (raw, NOW, marked, NOW))
    con.execute("INSERT INTO scan_checkpoints(channel_id,last_message_id,updated_at) VALUES(?,900,?)", (raw, NOW))
    setting(con, f"inventory_highwater_v1_{raw}", 77)
    setting(con, f"inventory_highwater_v1_{marked}", 50)
    setting(con, "inventory_highwater_v1_1002", 12)     # no mark under the channel's id yet: the key is renamed
    con.execute("UPDATE channels SET title='' WHERE telegram_id=?", (marked,))
    con.execute("INSERT INTO channels(telegram_id,title,content_rating,holds,updated_at) VALUES(?,?,?,?,?)", (raw, "Raw main", "nsfw", "both", NOW))


@_case
def case_rekey_merge_media(con):
    """rekey_legacy_channel_rows: a video under the raw id beside the channel's own copy is merged into it, history and readiness kept."""
    raw = "1001"
    _media(con, 8, raw, 101, status="SOURCE_DELETED", title="", oshash="abc", width=0)
    con.execute("UPDATE media SET oshash=NULL WHERE id=1")
    con.execute("INSERT INTO video_tags(video_id,tag_id,confidence) VALUES(8,2,0.6)")
    con.execute("INSERT INTO scene_markers(media_id,position,title,note,tag,created_at,updated_at,source,provider,provider_marker_id) "
                "VALUES(8,5,'m','','',?,?,'provider','tpdb','x1'),(1,5,'m','','',?,?,'provider','tpdb','x1')", (NOW, NOW, NOW, NOW))
    con.execute("INSERT OR REPLACE INTO resource_state(media_id,catalogue_state,snapshot_state,metadata_revision,updated_at) VALUES(8,'COMPLETE','READY',9,?)", (NOW,))
    con.execute("INSERT INTO watch_history(media_id,position,duration,play_count,total_watch_seconds,last_played_at,completed,updated_at) "
                "VALUES(8,50,100,3,120,'2026-02-01',0,'2026-02-01')")
    _asset(con, 8, f"{raw}:101", "dup.jpg")
    _asset(con, 8, f"{raw}:555", "own.jpg")


@_case
def case_rekey_current_marker(con):
    """_repair_legacy_catalogue_ids: the channel set's marker is current, but a video still under a raw id makes the rekey run."""
    import hashlib
    setting(con, "legacy_channel_rekey_clean_v1", hashlib.sha256(b"-1001001,-1001002").hexdigest())
    for raw, marked in (("1001", "-1001001"), ("1002", "-1001002")):
        setting(con, f"cache_paths_rewritten_v1_{raw}_{marked}", "1")
    _media(con, 13, "1001", 101, title="")      # the channel has its own copy: the peer step leaves this one, marked deleted


@_case
def case_raw_frames_shadowed(con):
    """A raw id's folder whose every file the channel already has: the folder goes, and no log line is written."""
    FRAME_DIRS["1001/notes.txt"] = "file"
    FRAME_DIRS["-1001001/notes.txt"] = "file"


@_case
def case_raw_channel_frames(con):
    """A raw id's preview folder with no rows: merged into the channel's folder, the channel's files kept."""
    FRAME_DIRS["1002/9_v7.frames"] = "ready"
    FRAME_DIRS["1002/8_v7.frames"] = "partial"
    FRAME_DIRS["-1001002/8_v7.frames"] = "ready"


@_case
def case_provider_keys(con):
    """_load_persistent_metadata_keys: keys of the old provider-keys file and of old rows move to the sealed secrets file."""
    setting(con, "tmdb_api_key", "tmdb-row")
    setting(con, "anthropic_api_key", "retired")
    PROVIDER_KEYS.update({"omdb_api_key": " omdb-file ", "tmdb_api_key": "tmdb-file"})


@_case
def case_identification_backfill(con):
    """_backfill_identification_state: every video without a state gets one."""
    con.execute("UPDATE media SET identification_state=NULL")
    con.execute("UPDATE media SET metadata_source='suggested' WHERE id=2")
    con.execute("UPDATE media SET metadata_source='none' WHERE id=4")
    con.execute("INSERT INTO metadata_suggestions(video_id,provider,confidence,status,created_at,updated_at) VALUES(1,'tpdb',0.9,'CONFIRMED','2026','2026')")


@_case
def case_delivery_ledger(con):
    """delivery_ledger: the delivery history table and its indexes."""
    drop(con, "TABLE", "archive_x_deliveries")


@_case
def case_v6_indexes(con):
    """_create_v6_indexes: the indexes of the busiest reads."""
    drop(con, "INDEX", "idx_media_upload_date_id", "idx_jobs_created", "idx_jobs_with_execution", "idx_provider_sync_updated")


@_case
def case_secret_settings(con):
    """_migrate_secret_settings: secrets an old version kept in the table move to the sealed file; one already there is kept."""
    setting(con, "telegram_api_id", 12345)
    setting(con, "telegram_api_hash", "hash-row")
    setting(con, "web_username", "")
    setting(con, "tpdb_token", "old-tpdb")
    con.execute("INSERT OR REPLACE INTO settings(key,value) VALUES('telegram_phone','+1 555 not json')")
    SECRETS.update({"telegram_api_hash": "hash-file"})


@_case
def case_placeholders(con):
    """placeholders: the Unknown placeholder triggers, and placeholders next to a real name removed."""
    drop(con, "TRIGGER", "ax_placeholder_video_performers_insert", "ax_placeholder_video_studios_insert", "ax_placeholder_local_video_performers_insert")
    con.executemany("INSERT INTO video_performers(video_id,performer_id,confidence) VALUES(?,?,?)", [(1, 2, 0.1), (4, 2, 0.1)])
    con.execute("INSERT INTO video_studios(video_id,studio_id,confidence) VALUES(1,2,0.1)")


@_case
def case_empty_file(con):
    """A new, empty file: the same database as Python's fresh one."""


PROVIDER_KEYS: dict = {}
SECRETS: dict = {}
FRAME_DIRS: dict = {}   # player_cache/preview_frames/<path> -> "ready" (36 different frames), "same" (36 copies of one), "partial" (3) or "file"
SECRETS_BEFORE: list = [None]
PROVIDER_KEYS_BEFORE: list = [None]


# ---------------------------------------------------------------------------------------------------------------------------------------
# Running and comparing
# ---------------------------------------------------------------------------------------------------------------------------------------

def _paths(data: Path) -> dict:
    auth = data / "auth"
    return {"secrets": auth / "credentials.json", "provider_keys": auth / "provider_keys.json", "player_cache": data / "cache" / "player_cache",
            "key_dir": data}


def _use(data: Path) -> None:
    p = _paths(data)
    config.SECRETS_PATH, config.METADATA_KEYS_PATH, config.PLAYER_CACHE_DIR = p["secrets"], p["provider_keys"], p["player_cache"]
    config.DATA_LOCATION_FILE = data / "data_location.txt"


def _prepare(data: Path) -> None:
    _use(data)
    if PROVIDER_KEYS:
        encrypted_files.write_json(config.METADATA_KEYS_PATH, PROVIDER_KEYS, "archive-x-provider-keys-v1")
    if SECRETS:
        encrypted_files.write_json(config.SECRETS_PATH, SECRETS, "archive-x-credentials-v1")
    for rel, kind in FRAME_DIRS.items():
        target = Path(config.PLAYER_CACHE_DIR) / "preview_frames" / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        if kind == "file":
            target.write_text(f"notes of {rel}")
            continue
        target.mkdir()
        for idx in range(1, 4 if kind == "partial" else 37):
            (target / f"frame_{idx:02d}.jpg").write_bytes(_frame(rel, 1 if kind == "same" else idx))


_FRAMES: dict = {}


def _frame(rel: str, idx: int) -> bytes:
    """A small JPEG, different for every folder and index."""
    key = (rel, idx)
    if key not in _FRAMES:
        import io
        from PIL import Image
        seed = sum(map(ord, rel)) * 37 + idx * 11
        im = Image.new("RGB", (96, 54))
        im.putdata([((x * 7 + seed) % 256, (y * 13 + seed * 3) % 256, (x * y + seed * 5) % 256) for y in range(54) for x in range(96)])
        buf = io.BytesIO()
        im.save(buf, format="JPEG", quality=90)
        _FRAMES[key] = buf.getvalue()
    return _FRAMES[key]


def _tree(root: Path) -> list:
    """Every file and folder under the player cache, with a hash of each file."""
    import hashlib
    if not root.exists():
        return []
    return sorted((p.relative_to(root).as_posix(), hashlib.sha256(p.read_bytes()).hexdigest()[:12] if p.is_file() else "dir") for p in root.rglob("*"))


def run_python(db: Path, data: Path) -> str | None:
    from telegram_archive.core.database import Database
    _use(data)
    try:
        d = Database(db)
        d.flush_event_buffer()      # the opening's log lines (the app writes them a moment later)
        timer = getattr(d, "_event_flush_timer", None)
        if timer is not None:
            timer.cancel()
        d._close_read_connections()
        d.conn.close()
    except Exception as exc:  # noqa: BLE001 - reported as the case's result
        return f"{type(exc).__name__}: {exc}"
    return None


def run_rust(exe: str, db: Path, data: Path) -> dict:
    p = _paths(data)
    request = {"db": str(db), "key_dir": str(p["key_dir"]), "encrypted_user_files": [str(p["secrets"]), str(p["provider_keys"])],
               "secrets_path": str(p["secrets"]), "metadata_keys_path": str(p["provider_keys"]), "player_cache_dir": str(p["player_cache"])}
    proc = subprocess.run([exe, "tool", "db-upgrade"], input=json.dumps(request).encode(), capture_output=True, timeout=300)
    lines = [ln for ln in proc.stdout.decode("utf-8", "replace").splitlines() if ln.startswith("{")]
    return json.loads(lines[-1]) if lines else {"ok": False, "error": proc.stderr.decode("utf-8", "replace")[-400:], "kind": "crash"}


SQL_STAMP = re.compile(r"\d{4}-\d\d-\d\d \d\d:\d\d:\d\d")   # CURRENT_TIMESTAMP


def _norm(value, since: str, data: str):
    if isinstance(value, str):
        value = value.replace(data, "<data>")
        value = STAMP.sub(lambda m: "<now>" if m.group(0) >= since else m.group(0), value)
        return SQL_STAMP.sub(lambda m: "<now>" if m.group(0).replace(" ", "T") + "+00:00" >= since else m.group(0), value)
    return value


def snapshot(db: Path, data: Path, since: str) -> dict:
    con = sqlite3.connect(db)
    try:
        out = {"pragmas": {p: con.execute(f"PRAGMA {p}").fetchone()[0] for p in ("auto_vacuum", "journal_mode", "user_version", "page_size")},
               "schema": [tuple(r) for r in con.execute("SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY rowid")], "rows": {}}
        for (name,) in con.execute("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name").fetchall():
            cols = [r[1] for r in con.execute(f'PRAGMA table_info("{name}")')]
            order = ",".join(str(i + 1) for i in range(len(cols))) or "1"
            try:
                rows = con.execute(f'SELECT * FROM "{name}" ORDER BY {order}').fetchall()
            except sqlite3.OperationalError as exc:   # a virtual table's own tables can refuse a plain read
                rows = [("unreadable", str(exc))]
            out["rows"][name] = [tuple(_norm(v, since, str(data)) for v in r) for r in rows]
    finally:
        con.close()
    _use(data)
    for key, path, purpose in (("secrets", config.SECRETS_PATH, "archive-x-credentials-v1"), ("provider_keys", config.METADATA_KEYS_PATH, "archive-x-provider-keys-v1")):
        out[key] = list(encrypted_files.read_json(path, purpose).items()) if Path(path).exists() else None
    out["player_cache"] = _tree(_paths(data)["player_cache"])
    return out


def _without_markers(snap: dict) -> dict:
    """The snapshot without the "done" markers the channel-id repairs write on every database with channels."""
    rows = dict(snap["rows"])
    rows["settings"] = [r for r in rows.get("settings", []) if not str(r[0]).startswith(("cache_paths_rewritten_v1_", "legacy_channel_rekey_clean_v1"))]
    return {**snap, "rows": rows}


def diff(a: dict, b: dict) -> list[str]:
    out = []
    if a["pragmas"] != b["pragmas"]:
        out.append(f"pragmas: python {a['pragmas']} rust {b['pragmas']}")
    if a["schema"] != b["schema"]:
        sa, sb = a["schema"], b["schema"]
        for i in range(max(len(sa), len(sb))):
            x, y = (sa[i] if i < len(sa) else None), (sb[i] if i < len(sb) else None)
            if x != y:
                out.append(f"schema #{i}: python {x!r}\n    rust {y!r}")
                break
        names_a, names_b = {r[:2] for r in sa}, {r[:2] for r in sb}
        if names_a != names_b:
            out.append(f"objects only in python {sorted(names_a - names_b)}, only in rust {sorted(names_b - names_a)}")
    for table in sorted(set(a["rows"]) | set(b["rows"])):
        ra, rb = a["rows"].get(table), b["rows"].get(table)
        if ra != rb:
            only_a = [r for r in (ra or []) if r not in (rb or [])][:3]
            only_b = [r for r in (rb or []) if r not in (ra or [])][:3]
            out.append(f"rows of {table}: python {len(ra or [])} rust {len(rb or [])}; only python {only_a}; only rust {only_b}")
    for key in ("secrets", "provider_keys", "player_cache"):
        if a[key] != b[key]:
            out.append(f"{key}: python {a[key]} rust {b[key]}")
    return out


def main(argv: list[str]) -> int:
    if not argv:
        print(__doc__)
        return 2
    exe, wanted = str(Path(argv[0]).resolve()), set(argv[1:])
    base = Path(tempfile.mkdtemp(prefix="ax-upgrade-"))
    from telegram_archive.core.database import Database
    _use(base / "fresh-data")
    template = base / "fresh.db"
    d = Database(template)
    with d.lock:
        base_rows(d.conn)
        d.conn.commit()
    d._close_read_connections()
    d.conn.close()
    failed = 0
    for name, what, fn in CASES:
        if wanted and name not in wanted:
            continue
        PROVIDER_KEYS.clear()
        SECRETS.clear()
        FRAME_DIRS.clear()
        case = base / name
        case.mkdir()
        aged = case / "aged.db"
        if name != "empty_file":
            shutil.copy(template, aged)
            con = sqlite3.connect(aged)
            fn(con)
            con.commit()
            con.execute("PRAGMA wal_checkpoint(TRUNCATE)")
            con.close()
        SECRETS_BEFORE[0] = list(SECRETS.items()) if SECRETS else None
        PROVIDER_KEYS_BEFORE[0] = list(PROVIDER_KEYS.items()) if PROVIDER_KEYS else None
        for side in ("python", "rust"):
            (case / side).mkdir()
            if aged.exists():
                shutil.copy(aged, case / side / "archive.db")
            _prepare(case / side / "data")
        since = datetime.now(timezone.utc).isoformat(timespec="seconds")
        py_error = run_python(case / "python" / "archive.db", case / "python" / "data")
        answer = run_rust(exe, case / "rust" / "archive.db", case / "rust" / "data")
        problems = []
        if py_error:
            problems.append(f"python failed: {py_error}")
        if not answer.get("ok"):
            problems.append(f"rust failed ({answer.get('kind')}): {answer.get('error')}")
        if not problems:
            python = snapshot(case / "python" / "archive.db", case / "python" / "data", since)
            problems = diff(python, snapshot(case / "rust" / "archive.db", case / "rust" / "data", since))
            if not problems and name not in ("current", "empty_file"):
                # the case must give Python something to do, or it tests nothing
                shutil.copy(aged, case / "aged-only.db")
                untouched = snapshot(case / "aged-only.db", case / "python" / "data", since)
                untouched["secrets"], untouched["provider_keys"] = SECRETS_BEFORE[0], PROVIDER_KEYS_BEFORE[0]
                if not diff(*(_without_markers(x) for x in (untouched, python))):
                    problems.append("Python changed nothing: the case does not age what it says")
        print(f"{'ok  ' if not problems else 'FAIL'} {name}: {what}")
        for p in problems[:8]:
            print("     " + p)
        failed += bool(problems)
    if not failed:
        shutil.rmtree(base, ignore_errors=True)
    else:
        print(f"the databases are kept in {base}")
    print(f"{failed} of {len([c for c in CASES if not wanted or c[0] in wanted])} cases differ")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
