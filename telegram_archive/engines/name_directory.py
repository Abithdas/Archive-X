"""A local directory of performer and studio names learned from metadata providers.

Every scene a provider returns lists its performers and studio. Those names are kept here, on this PC, whether or not the scene was accepted, so
a later file name can be read against full names ("Lory Peach", "Bang Bros") instead of guessing where a name ends. This is search evidence
only: it never creates a performer or studio record (the catalogue and the provider's own confidence rules do that).
"""
from __future__ import annotations

import re
import threading
import time
from typing import Any, Iterable

_LOCK = threading.Lock()
_CACHE: dict[tuple[int, str], tuple[float, dict[tuple[str, ...], str]]] = {}
_READY: set[int] = set()
_TTL = 120.0
KINDS = ("performer", "studio")


def _tokens(text: str) -> tuple[str, ...]:
    spaced = re.sub(r"(?<=[a-z0-9])(?=[A-Z])", " ", str(text or ""))
    return tuple(t for t in re.split(r"[^A-Za-z0-9À-ÿ]+", spaced.casefold()) if t)


def _ensure(db: Any) -> None:
    if id(db) in _READY:
        return
    with db.lock:
        db.conn.execute("""CREATE TABLE IF NOT EXISTS name_directory (
            kind TEXT NOT NULL, key TEXT NOT NULL, name TEXT NOT NULL, source TEXT NOT NULL DEFAULT '',
            seen INTEGER NOT NULL DEFAULT 1, updated_at REAL NOT NULL DEFAULT 0, PRIMARY KEY (kind, key))""")
        # Every name here came from an adult provider (StashDB, ThePornDB): they are marked so, and only adult files read them. Movie cast never goes in.
        cols = {r[1] for r in db.conn.execute("PRAGMA table_info(name_directory)").fetchall()}
        if "rating" not in cols:
            db.conn.execute("ALTER TABLE name_directory ADD COLUMN rating TEXT NOT NULL DEFAULT 'nsfw'")
        db.conn.commit()
    _READY.add(id(db))


def remember(db: Any, kind: str, names: Iterable[str], source: str = "") -> int:
    """Keep names a provider returned. Returns how many were written; never raises (a lookup must not fail over bookkeeping)."""
    if kind not in KINDS:
        return 0
    rows = []
    for name in dict.fromkeys(" ".join(str(n or "").split()) for n in names):
        key = " ".join(_tokens(name))
        # a single short word is too common to be worth keeping as a name on its own
        if name and len(key.replace(" ", "")) >= 4 and name.casefold() not in {"unknown", "unknown performer", "unknown studio"}:
            rows.append((kind, key, name[:120], source[:40], time.time()))
    if not rows:
        return 0
    try:
        _ensure(db)
        with db.lock:
            db.conn.executemany(
                "INSERT INTO name_directory(kind,key,name,source,updated_at,rating) VALUES(?,?,?,?,?,'nsfw') "
                "ON CONFLICT(kind,key) DO UPDATE SET seen=seen+1, updated_at=excluded.updated_at", rows)
            db.conn.commit()
        _CACHE.pop((id(db), kind), None)
        return len(rows)
    except Exception:
        return 0


def remember_scenes(db: Any, scenes: Iterable[dict], source: str) -> None:
    performers: list[str] = []
    studios: list[str] = []
    for scene in scenes or []:
        if not isinstance(scene, dict):
            continue
        performers.extend(str(p) for p in (scene.get("performers") or []) if p)
        studio = scene.get("studio") or scene.get("site")
        if studio:
            studios.append(str(studio))
    remember(db, "performer", performers, source)
    remember(db, "studio", studios, source)


def _names(db: Any, kind: str) -> dict[tuple[str, ...], str]:
    key = (id(db), kind)
    now = time.monotonic()
    with _LOCK:
        hit = _CACHE.get(key)
        if hit and now - hit[0] < _TTL:
            return hit[1]
    try:
        _ensure(db)
        with db.lock:
            rows = db.conn.execute("SELECT key,name FROM name_directory WHERE kind=? AND rating='nsfw'", (kind,)).fetchall()
        table = {tuple(str(r[0]).split()): str(r[1]) for r in rows}
    except Exception:
        table = {}
    with _LOCK:
        _CACHE[key] = (now, table)
    return table


def find_in(db: Any, kind: str, filename: str, *, max_width: int = 4) -> list[str]:
    """Full names from the directory that appear, token for token, in a file name. Longest first; a name inside a longer hit is dropped."""
    if db is None or not hasattr(db, "conn"):
        return []
    table = _names(db, kind)
    if not table:
        return []
    tokens = _tokens(filename)
    hits: list[tuple[int, int, str]] = []
    for start in range(len(tokens)):
        for width in range(min(max_width, len(tokens) - start), 0, -1):
            name = table.get(tokens[start:start + width])
            if name:
                hits.append((start, width, name))
    keep = [h for h in hits if not any(o is not h and o[0] <= h[0] and h[0] + h[1] <= o[0] + o[1] and o[1] > h[1] for o in hits)]
    return list(dict.fromkeys(h[2] for h in sorted(keep)))


def count(db: Any) -> dict[str, int]:
    try:
        _ensure(db)
        with db.lock:
            rows = db.conn.execute("SELECT kind,COUNT(*) FROM name_directory GROUP BY kind").fetchall()
        return {str(k): int(n) for k, n in rows}
    except Exception:
        return {}
