"""Record what Python's watch-progress and favourite writes do, for the Rust port in crates/ax-db/src/play.rs to repeat.

    python tools/parity/gen_play_vectors.py          # rewrite crates/ax-db/tests/play_cases.json
    python tools/parity/gen_play_vectors.py --check  # fail if the file is out of date

Each scenario opens a fresh database with `Database()`, adds a few videos, performers, studios and rows, then runs the changes through
`telegram_archive.core.play_writes.write` (the code path of the routes without the front door) and records, after each one, the answer and
every row of `watch_history` and `entity_favorites`.
"""
import json
import os
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-db" / "tests" / "play_cases.json"

VIDEOS = [{"id": 11, "source_channel": "-1001", "source_message_id": 5},
          {"id": 12, "source_channel": "-1001", "source_message_id": 6},
          {"id": 13, "source_channel": "777", "source_message_id": 5}]
PERFORMERS = [{"id": 1, "name": "A"}, {"id": 2, "name": "B"}]
STUDIOS = [{"id": 1, "name": "S"}, {"id": 9, "name": "T"}]


def progress(channel, message, position, duration, delta, now="2026-01-01T00:00:00+00:00"):
    return {"op": "progress", "channel": channel, "message": message, "position": position, "duration": duration, "delta": delta, "now": now}


def favorite(entity_type, table, entity_id, now="2026-01-02T00:00:00+00:00"):
    return {"op": "favorite", "entity_type": entity_type, "table": table, "entity_id": entity_id, "now": now}


SCENARIOS = {
    "a first play, then steady progress": {
        "rows": {},
        "ops": [
            progress("-1001", 5, 0.0, 600.0, 0.0),
            progress("-1001", 5, 4.0, 600.0, 4.0, "2026-01-01T00:00:04+00:00"),
            progress("-1001", 5, 9.5, 600.0, 5.5, "2026-01-01T00:00:09+00:00"),
            progress("-1001", 5, 300.25, 600.0, 20.0),
            progress("-1001", 5, 320.0, 600.0, 20.000001),
            progress("-1001", 5, 589.99, 600.0, 3.0),
            progress("-1001", 5, 590.0, 600.0, 3.0),
            progress("-1001", 5, 700.0, 600.0, 0.5),
        ],
    },
    "a restart counts as a new play": {
        "rows": {"watch_history": [{"media_id": 12, "position": 500.0, "duration": 510.0, "play_count": 3, "total_watch_seconds": 1200.5,
                                    "last_played_at": "2025-01-01T00:00:00+00:00", "completed": 1, "updated_at": "2025-01-01T00:00:00+00:00"}]},
        "ops": [
            progress("-1001", 6, 2.0, 510.0, 2.0),
            progress("-1001", 6, 3.0, 510.0, 0.0),
            progress("-1001", 6, 4.999, 510.0, 1.0),
            progress("-1001", 6, 5.0, 510.0, 1.0),
            progress("-1001", 6, 1.0, 510.0, 50.0),
        ],
    },
    "empty counters in an old row": {
        "rows": {"watch_history": [{"media_id": 13, "position": 1.0, "duration": 0.0, "play_count": 0, "total_watch_seconds": 0.0,
                                    "last_played_at": None, "completed": 0, "updated_at": "2025-01-01T00:00:00+00:00"}]},
        "ops": [
            progress("777", 5, 0.0, 0.0, 1.0),
            progress("777", 5, 8.0, 9.0, 2.0),
            progress("777", 5, 0.0, 0.0, 0.0),
            progress("777", 5, 1e-9, 1e300, 1e-9),
        ],
    },
    "no such video": {
        "rows": {},
        "ops": [
            progress("-1001", 99, 1.0, 10.0, 1.0),
            progress("1001", 5, 1.0, 10.0, 1.0),
            progress("", 5, 1.0, 10.0, 1.0),
            progress("-1001", 5, 0.0, 0.0, 0.0),
        ],
    },
    "favourites": {
        "rows": {"entity_favorites": [{"entity_type": "studio", "entity_id": 9, "created_at": "2024-05-05T00:00:00+00:00"}]},
        "ops": [
            favorite("performer", "performers", 1),
            favorite("performer", "performers", 2),
            favorite("performer", "performers", 1, "2026-01-03T00:00:00+00:00"),
            favorite("performer", "performers", 1, "2026-01-04T00:00:00+00:00"),
            favorite("studio", "studios", 9),
            favorite("studio", "studios", 9),
            favorite("studio", "studios", 1),
            favorite("performer", "performers", 3),
            favorite("studio", "studios", 2),
            favorite("Performer", "performers", 2),
            favorite(" STUDIO ", "studios", 1),
            favorite("performer", "performers", -1),
        ],
    },
    "a favourite left behind by a removed performer": {
        "rows": {"entity_favorites": [{"entity_type": "performer", "entity_id": 40, "created_at": "2024-05-05T00:00:00+00:00"}]},
        "ops": [
            favorite("performer", "performers", 40),
            favorite("performer", "performers", 40),
        ],
    },
}


def state(conn):
    def rows(sql):
        cur = conn.execute(sql)
        names = [d[0] for d in cur.description]
        return [dict(zip(names, r)) for r in cur.fetchall()]
    return {"watch_history": rows("SELECT * FROM watch_history ORDER BY media_id"),
            "entity_favorites": rows("SELECT * FROM entity_favorites ORDER BY entity_type, entity_id")}


def insert(conn, table, row):
    cols = ",".join(row)
    conn.execute(f"INSERT INTO {table}({cols}) VALUES({','.join('?' for _ in row)})", tuple(row.values()))


def run(sc, tmp: Path):
    from telegram_archive.core import play_writes
    from telegram_archive.core.database import Database
    db = Database(tmp / "a.db")
    setup = {"media": VIDEOS, "performers": PERFORMERS, "studios": STUDIOS, **sc["rows"]}
    for table, rows in setup.items():
        for row in rows:
            insert(db.conn, table, row)
    db.conn.commit()
    before = state(db.conn)
    steps = []
    for op in sc["ops"]:
        result = play_writes.write(db, op)
        steps.append({"op": op, "result": result, "state": state(db.conn)})
    db.conn.close()
    return {"setup": setup, "state": before, "steps": steps}


def build():
    os.environ.pop("ARCHIVE_X_PROXY_KEY", None)   # the recording is Python's own write, never the hand-over
    out = {}
    for name, sc in SCENARIOS.items():
        with tempfile.TemporaryDirectory() as tmp:
            out[name] = run(sc, Path(tmp))
    return out


def main():
    text = json.dumps(build(), ensure_ascii=False, indent=1) + "\n"
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT.relative_to(ROOT)} is out of date: run python tools/parity/gen_play_vectors.py")
        print("play vectors are up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT.relative_to(ROOT), f"({len(text) // 1024} KiB)")


if __name__ == "__main__":
    main()
