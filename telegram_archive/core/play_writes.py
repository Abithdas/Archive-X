"""Writes to `watch_history`, `entity_favorites` and `scene_markers` (watch progress, favourites and timeline markers), and to the
`favorite` column of `media` (the heart of a video).

Rust owns these three tables and that column (rule 5, crates/ax-db/OWNERSHIP.md): while the front door runs, every write goes through
`ax-server tool play` (`ax_db::play::Change`). This process writes them itself only without the front door, or when the tool
cannot be run, so a heart or a watch position is never lost; that fallback is logged (`play.rust_fallback`). The SQL below is
the same as the Rust port's and `tools/parity/gen_play_vectors.py` records it for `crates/ax-db/tests/play.rs` to replay.
"""
from __future__ import annotations

import os
from typing import Any

# The table a favourite points at, by the text of the route (performer or studio).
ENTITY_TABLES = {"performer": "performers", "studio": "studios"}


def _progress(conn, channel: str, message: int, position: float, duration: float, delta: float, now: str) -> dict:
    row = conn.execute("SELECT id FROM media WHERE source_channel=? AND source_message_id=?", (channel, message)).fetchone()
    if not row:
        return {"stored": False}
    media_id = int(row[0])
    existing = conn.execute("SELECT play_count,total_watch_seconds FROM watch_history WHERE media_id=?", (media_id,)).fetchone()
    play_count = int(existing[0] or 0) if existing else 0
    total = float(existing[1] or 0) if existing else 0.0
    # A small delta is supplied every few seconds; large jumps are ignored to avoid inflating watch time during seeks.
    total += delta if delta <= 20 else 0
    completed = int(bool(duration and position >= max(0.0, duration - 10)))
    if existing is None:
        play_count = 1
    elif position < 5 and delta > 0:
        play_count += 1
    conn.execute(
        "INSERT INTO watch_history(media_id,position,duration,play_count,total_watch_seconds,last_played_at,completed,updated_at) "
        "VALUES(?,?,?,?,?,?,?,?) "
        "ON CONFLICT(media_id) DO UPDATE SET position=excluded.position,duration=excluded.duration,play_count=excluded.play_count,"
        "total_watch_seconds=excluded.total_watch_seconds,last_played_at=excluded.last_played_at,completed=excluded.completed,updated_at=excluded.updated_at",
        (media_id, position, duration, play_count, total, now, completed, now),
    )
    return {"stored": True, "completed": bool(completed)}


def _favorite(conn, entity_type: str, table: str, entity_id: int, now: str) -> dict:
    if table not in ENTITY_TABLES.values():
        raise ValueError(f"not an entity table: {table}")
    if conn.execute("SELECT 1 FROM entity_favorites WHERE entity_type=? AND entity_id=?", (entity_type, entity_id)).fetchone():
        conn.execute("DELETE FROM entity_favorites WHERE entity_type=? AND entity_id=?", (entity_type, entity_id))
        return {"found": True, "favorite": False}
    if not conn.execute(f"SELECT 1 FROM {table} WHERE id=?", (entity_id,)).fetchone():
        return {"found": False}
    conn.execute("INSERT INTO entity_favorites(entity_type,entity_id,created_at) VALUES(?,?,?)", (entity_type, entity_id, now))
    return {"found": True, "favorite": True}


# The marker-sync rows of `provider_sync_state` (`scene_markers:<media id>`) are kept under this provider name.
MARKER_SYNC_PROVIDER = "theporndb"
EMPTY_SYNC = ("NO_MARKERS", "NO_TPDB_SCENE")


def _marker_add(conn, media_id: int, position: float, title: str, note: str, tag: str, now: str) -> dict:
    if not conn.execute("SELECT 1 FROM media WHERE id=?", (media_id,)).fetchone():
        return {"found": False}
    cur = conn.execute("INSERT INTO scene_markers(media_id,position,title,note,tag,created_at,updated_at) VALUES(?,?,?,?,?,?,?)",
                       (media_id, position, title, note, tag, now, now))
    return {"found": True, "id": int(cur.lastrowid)}


def _marker_remove(conn, media_id: int, marker_id: int, now: str) -> dict:
    marker = conn.execute("SELECT source FROM scene_markers WHERE id=? AND media_id=?", (marker_id, media_id)).fetchone()
    conn.execute("DELETE FROM scene_markers WHERE id=? AND media_id=?", (marker_id, media_id))
    # Keep deliberate provider-marker deletions from being undone by the automatic empty-list repair. The user can still choose Refresh.
    if marker and str(marker[0] or "local").casefold() == "provider":
        conn.execute(
            "INSERT INTO provider_sync_state(provider,entity_type,last_sync_at,status,error,request_count,updated_at) VALUES(?,?,?,?,?,?,?) "
            "ON CONFLICT(provider,entity_type) DO UPDATE SET status=excluded.status,error=excluded.error,updated_at=excluded.updated_at",
            (MARKER_SYNC_PROVIDER, f"scene_markers:{media_id}", now, "USER_MODIFIED",
             "Provider markers were manually removed; use explicit refresh to re-import them.", 0, now),
        )
    return {"done": True}


def _sync_noted(conn, media_id: int, status: str, now: str) -> None:
    conn.execute(
        "INSERT INTO provider_sync_state(provider,entity_type,last_sync_at,status,error,request_count,updated_at) VALUES(?,?,?,?,?,?,?) "
        "ON CONFLICT(provider,entity_type) DO UPDATE SET last_sync_at=excluded.last_sync_at,status=excluded.status,error=excluded.error,request_count=provider_sync_state.request_count+1,updated_at=excluded.updated_at",
        (MARKER_SYNC_PROVIDER, f"scene_markers:{media_id}", now, status, "", 1, now),
    )


def _provider_markers(conn, media_id: int, provider: str, markers: list, now: str) -> dict:
    # Provider refresh is additive and idempotent. It never overwrites or deletes user-created local markers.
    for m in markers:
        conn.execute(
            "INSERT OR IGNORE INTO scene_markers(media_id,position,title,note,tag,source,provider,provider_marker_id,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?,?,?)",
            (media_id, m["position"], m["title"], m["note"], m["tag"], "provider", provider, m["provider_marker_id"], now, now),
        )
    _sync_noted(conn, media_id, "SYNCED", now)
    return {"done": True}


def _video_favorite(conn, media_id: int) -> dict:
    row = conn.execute("UPDATE media SET favorite = CASE WHEN favorite THEN 0 ELSE 1 END WHERE id=? RETURNING favorite", (media_id,)).fetchone()
    if not row:
        return {"found": False}
    return {"found": True, "favorite": bool(row[0])}


def _video_favorites(conn, media_ids: list, favorite: bool, now: str) -> dict:
    if not media_ids:
        return {"media_ids": []}
    marks = ",".join("?" for _ in media_ids)
    valid_ids = [int(row[0]) for row in conn.execute(f"SELECT id FROM media WHERE id IN ({marks})", media_ids).fetchall()]
    if valid_ids:
        valid_marks = ",".join("?" for _ in valid_ids)
        conn.execute(f"UPDATE media SET favorite=?, updated_at=? WHERE id IN ({valid_marks})", [1 if favorite else 0, now, *valid_ids])
    return {"media_ids": valid_ids}


def provider_marker(m: dict) -> dict:
    """One provider marker in the shape the change carries (the types the Rust side reads)."""
    return {"position": float(m["position"]), "title": str(m["title"]), "note": str(m["note"]), "tag": str(m["tag"]),
            "provider_marker_id": str(m["provider_marker_id"])}


def apply_here(conn, change: dict) -> dict:
    """Apply one change on this process's connection (the caller holds the lock and commits)."""
    op = change["op"]
    if op == "progress":
        return _progress(conn, change["channel"], change["message"], change["position"], change["duration"], change["delta"], change["now"])
    if op == "favorite":
        return _favorite(conn, change["entity_type"], change["table"], change["entity_id"], change["now"])
    if op == "video_favorite":
        return _video_favorite(conn, change["media_id"])
    if op == "video_favorites":
        return _video_favorites(conn, change["media_ids"], change["favorite"], change["now"])
    if op == "marker_add":
        return _marker_add(conn, change["media_id"], change["position"], change["title"], change["note"], change["tag"], change["now"])
    if op == "marker_remove":
        return _marker_remove(conn, change["media_id"], change["marker_id"], change["now"])
    if op == "provider_markers":
        return _provider_markers(conn, change["media_id"], change["provider"], change["markers"], change["now"])
    if op == "provider_markers_none":
        if change["status"] not in EMPTY_SYNC:
            raise ValueError(f"not an empty-sync status: {change['status']}")
        _sync_noted(conn, change["media_id"], change["status"], change["now"])
        return {"done": True}
    raise ValueError(f"unknown play change: {op}")


def _front_door_tool() -> str | None:
    if not os.getenv("ARCHIVE_X_PROXY_KEY", "").strip():
        return None
    from .rust_shadow import rust_tool
    return rust_tool()


def write(db: Any, change: dict) -> dict:
    """One write: through `ax-server tool play` while the front door runs, here otherwise (or when the tool fails, logged)."""
    if _front_door_tool():
        try:
            from .rust_shadow import run_tool
            answer = run_tool("play", {"db": str(db.path), **change})
            if isinstance(answer, dict) and answer.get("ok") and isinstance(answer.get("result"), dict):
                return answer["result"]
            why = f"{(answer or {}).get('kind')}: {(answer or {}).get('error')}" if answer else "no answer"
        except Exception as exc:
            why = f"{type(exc).__name__}: {exc}"
        try:
            from .diagnostics import record_event
            record_event(event="play.rust_fallback", level="WARN", message=f"The {change.get('op')} write was made by the Python code instead: {why}"[:600])
        except Exception:
            pass
    with db.lock:
        out = apply_here(db.conn, change)
        db.conn.commit()
    return out
