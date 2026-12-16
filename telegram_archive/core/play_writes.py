"""Writes to `watch_history` and `entity_favorites` (watch progress and favourites).

Rust owns these two tables (rule 5, crates/ax-db/OWNERSHIP.md): while the front door runs, every write goes through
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


def apply_here(conn, change: dict) -> dict:
    """Apply one change on this process's connection (the caller holds the lock and commits)."""
    op = change["op"]
    if op == "progress":
        return _progress(conn, change["channel"], change["message"], change["position"], change["duration"], change["delta"], change["now"])
    if op == "favorite":
        return _favorite(conn, change["entity_type"], change["table"], change["entity_id"], change["now"])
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
