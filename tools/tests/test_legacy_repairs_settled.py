"""The start-up repair of verified transfers (`run_legacy_repairs` → `transfer_source_rows`) runs at every launch. It is a safety net: the move itself
retires the source (`mm_vertical_mover`), and the repair catches rows an older build or an interrupted move left visible. It must cost
next to nothing on a library where every transfer is already settled: no row written, no change counter moved (each write is flushed to
disk, and a moved counter makes every open page reload). It used to rewrite thousands of rows at every start."""
from pathlib import Path

from telegram_archive.core import telegram_registry as tr
from telegram_archive.core.database import Database
from telegram_archive.engines import delivery_ledger as dl

NOW = "2026-01-01T00:00:00+00:00"
SRC, DST, OTHER = "-1001", "-1002", "-1003"


def _insert(c, table, rows):
    """Insert rows, filling any NOT NULL column without a default that the row leaves out."""
    info = {r[1]: r for r in c.execute(f"PRAGMA table_info({table})")}
    rows = [{k: v for k, v in row.items() if k in info} for row in rows]
    keys = list(rows[0])
    keys += [n for n, r in info.items() if r[3] and r[4] is None and not r[5] and n not in keys]
    fill = lambda n: 0 if any(t in (info[n][2] or "").upper() for t in ("INT", "REAL")) else ""
    c.executemany(f"INSERT INTO {table}({','.join(keys)}) VALUES({','.join('?' * len(keys))})",
                  [tuple(row.get(k, fill(k)) for k in keys) for row in rows])


def _seed(db, moves: int, others: int, unsettled: int = 0):
    """`moves` verified transfers whose source is retired and whose destination is published and prepared, plus `others` ordinary videos.
    The first `unsettled` transfers still show their source, as an older build left them."""
    dl.ensure_delivery_ledger_schema(db)
    tr.ensure_telegram_registry(db)
    t = {k: [] for k in ("media", "resource_state", "timeline_preview_cache", "thumbnail_cache", "asset_registry",
                         "telegram_document_registry", "telegram_document_locations", "archive_x_deliveries", "telegram_move_cleanup")}
    ids = iter(range(1, 10**9))

    def video(ch, msg, status="SCANNED", published=True):
        mid = next(ids)
        t["media"].append({"id": mid, "source_channel": ch, "source_message_id": msg, "status": status, "streamable": 1, "oshash": f"h{mid}",
                           "video_phash": f"p{mid}", "filename": f"v{mid}.mp4", "created_at": NOW, "updated_at": NOW})
        t["resource_state"].append({"media_id": mid, "catalogue_state": "COMPLETE", "metadata_state": "COMPLETE", "entity_state": "COMPLETE",
                                    "snapshot_state": "READY", "updated_at": NOW})
        if published:
            t["timeline_preview_cache"].append({"source_channel": ch, "video_message_id": msg, "status": "READY", "frame_count": 36, "created_at": NOW, "updated_at": NOW})
            t["thumbnail_cache"].append({"source_channel": ch, "video_message_id": msg, "source": "playback-snapshot", "data": b"\0", "created_at": NOW})
            t["asset_registry"].append({"entity_type": "telegram_video", "entity_id": f"{ch}:{msg}", "asset_type": "PLAYBACK_REPRESENTATIVE",
                                        "state": "READY", "media_id": mid, "created_at": NOW, "updated_at": NOW})
        return mid

    def location(ch, msg, key, state, media_id, prepared_json="{\"a\": 1}", oshash="", phash=""):
        t["telegram_document_registry"].append({"registry_key": key, "document_id": key[4:], "prepared_state": "PREPARED", "prepared_json": prepared_json,
                                                "oshash": oshash, "phash": phash, "media_id": media_id, "created_at": NOW, "updated_at": NOW})
        t["telegram_document_locations"].append({"channel_id": ch, "message_id": msg, "registry_key": key, "location_state": state, "last_seen_at": NOW})

    for i in range(1, moves + 1):
        old = i <= unsettled
        s = video(SRC, i, status="SCANNED" if old else "SOURCE_DELETED", published=old)
        d = video(DST, i)
        location(SRC, i, f"doc:s{i}", "PRESENT" if old else "MOVED_PENDING_DELETE", s)
        location(DST, i, f"doc:d{i}", "PRESENT", d, oshash=f"h{d}", phash=f"p{d}")
        t["archive_x_deliveries"].append({"source_kind": "telegram_transfer", "source_channel": SRC, "source_message_id": i, "source_media_id": s,
                                          "destination_channel": DST, "destination_video_message_id": i, "status": "VERIFIED", "verified_at": NOW,
                                          "library_media_id": d, "created_at": NOW, "updated_at": NOW})
        if not old:
            t["telegram_move_cleanup"].append({"source_channel": SRC, "source_message_id": i, "destination_channel": DST, "destination_message_id": i,
                                               "document_id": f"s{i}", "status": "PENDING", "created_at": NOW, "updated_at": NOW})
    for i in range(1, others + 1):
        location(OTHER, i, f"doc:o{i}", "PRESENT", video(OTHER, i))
    for table, rows in t.items():
        if rows:
            _insert(db.conn, table, rows)
    db.conn.commit()


def _versions(db):
    return dict(db.conn.execute("SELECT scope, version FROM data_versions").fetchall())


def test_a_settled_library_is_repaired_without_writing_anything(tmp_path: Path):
    db = Database(tmp_path / "archive.db")
    _seed(db, moves=300, others=300)
    published = db.conn.execute("SELECT COUNT(*) FROM archive_x_published_media").fetchone()[0]
    assert published == 600, "the seeded destinations and other videos pass the Library's readiness rule"
    changes, versions = db.conn.total_changes, _versions(db)

    result = dl.repair_verified_transfer_source_library_rows(db)
    db._telegram_registry_ready = None    # what transfer_source_rows does next: the registry pass runs again
    tr.ensure_telegram_registry(db)

    assert result == {"checked": 300, "source_rows_hidden": 0, "locations_retired": 0, "cleanup_queued": 0, "destinations_marked_prepared": 0}
    assert db.conn.total_changes == changes, "a settled library must not be written to at start"
    assert _versions(db) == versions, "no change counter may move, or every open page reloads"


def test_the_safety_net_still_retires_a_source_an_older_build_left_visible(tmp_path: Path):
    db = Database(tmp_path / "archive.db")
    _seed(db, moves=5, others=0, unsettled=2)
    visible = "SELECT COUNT(*) FROM media WHERE source_channel=? AND COALESCE(status,'')<>'SOURCE_DELETED'"
    assert db.conn.execute(visible, (SRC,)).fetchone()[0] == 2

    result = dl.repair_verified_transfer_source_library_rows(db)

    assert result["source_rows_hidden"] == 2 and result["locations_retired"] == 2
    assert db.conn.execute(visible, (SRC,)).fetchone()[0] == 0
    states = [s for (s,) in db.conn.execute("SELECT location_state FROM telegram_document_locations WHERE channel_id=? ORDER BY message_id", (SRC,))]
    assert states == ["MOVED_PENDING_DELETE"] * 5
    # and the next start finds nothing left to do
    assert dl.repair_verified_transfer_source_library_rows(db)["source_rows_hidden"] == 0
