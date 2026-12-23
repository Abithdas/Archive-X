"""Writes to the `settings` table while the application runs.

Rust owns the table's rows (rule 5, crates/ax-db/OWNERSHIP.md): while the front door runs, `Database.set_setting` and the other runtime
writes of the table go to `ax-server tool settings` (`ax_db::settings_rows::Change`); without it, or when the tool cannot answer, they
are written here and the fallback is logged (`settings.rust_fallback`). A change carries the stored text (`json.dumps` of the value),
so the stored bytes are the ones this code would have written. The opening of the database writes the table itself, before the front
door runs.
"""
from __future__ import annotations

from typing import Any


def apply_here(conn, change: dict) -> int:
    """Apply one change on this process's connection (the caller holds the lock and commits). Returns the rows changed."""
    op = change["op"]
    if op == "put":
        return conn.execute("INSERT INTO settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                            (str(change["key"]), str(change["text"]))).rowcount
    if op == "remove":
        keys = [str(k) for k in change["keys"]]
        n = 0
        for start in range(0, len(keys), 200):
            chunk = keys[start:start + 200]
            n += conn.execute(f"DELETE FROM settings WHERE key IN ({','.join('?' for _ in chunk)})", chunk).rowcount
        return n
    raise ValueError(f"unknown settings change: {op}")


def write(db: Any, change: dict) -> int:
    """One write: through `ax-server tool settings` while the front door runs, here otherwise (or when the tool fails, logged).

    Whatever this connection has written and not committed is committed first, as `set_setting` always did: the tool's own
    connection would otherwise wait for this one's lock."""
    from .rust_writer import front_door_tool, write as write_through_rust
    if front_door_tool():
        with db.lock:
            if db.conn.in_transaction:
                db.conn.commit()
    return int(write_through_rust(db, "settings", change, apply_here, "settings.rust_fallback") or 0)


def put(db: Any, key: str, text: str) -> int:
    return write(db, {"op": "put", "key": str(key), "text": str(text)})


def remove(db: Any, *keys: str) -> int:
    keys = [str(k) for k in keys]
    return write(db, {"op": "remove", "keys": keys}) if keys else 0
