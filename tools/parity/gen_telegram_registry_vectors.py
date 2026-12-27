"""Record the Telegram document registry (`core/telegram_registry.py`) for `ax_db::telegram_registry` and
`ax_telegram::move_cleanup`.

Each case copies one database made by Python's own `Database()` (so the tables are the app's), adds the rows the case starts from,
and runs the registry's functions on it in order: registering a message, marking it prepared, the lookups, a channel's scan
records, the thumbnail links, moving a location, the high-water mark, and retrying the deletion of moved sources against the fake
Telegram (`tools/tests/fake_telegram.py`). Each operation runs at its own fixed time. What is kept after each one: its answer (or
the error), and every row of the four registry tables and of the high-water settings. A retry's next attempt is set by SQLite's
clock; it is kept as how many minutes on (`"<in 16 minutes>"`), and its error text as whether there is one.

`crates/ax-db/tests/telegram_registry.rs` and `crates/ax-telegram/tests/move_cleanup.rs` replay them, on the same tables
(`schema` below, from the same database).

    python tools/parity/gen_telegram_registry_vectors.py            # rewrite the cases
    python tools/parity/gen_telegram_registry_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import contextlib
import json
import shutil
import sqlite3
import sys
import tempfile
import threading
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools" / "tests"))

OUT = ROOT / "crates" / "ax-db" / "tests" / "telegram_registry_cases.json"

import fake_telegram as fake  # noqa: E402
from telegram_archive import config  # noqa: E402
from telegram_archive.core import telegram_registry as reg  # noqa: E402

TABLES = ["telegram_document_registry", "telegram_document_locations", "telegram_channel_registry_state", "telegram_move_cleanup"]
SCHEMA_TABLES = TABLES + ["media", "thumbnail_cache", "settings"]
CH = "-1001000000001"
CH2 = "-1001000000002"
SEEDED = {"2000-01-01 00:00:00", "2999-01-01 00:00:00"}


class Db:
    """What the registry uses of `Database`: the connection, its lock, the settings, a reading connection."""

    def __init__(self, conn):
        self.conn = conn
        self.lock = threading.RLock()
        self._telegram_registry_ready = conn      # the tables are made by Database() already

    def setting(self, key, default=None):
        row = self.conn.execute("SELECT value FROM settings WHERE key=?", (key,)).fetchone()
        return json.loads(row[0]) if row else default

    def set_setting(self, key, value):
        self.conn.execute("INSERT INTO settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                          (key, json.dumps(value)))
        self.conn.commit()

    @contextlib.contextmanager
    def reading(self):
        yield self.conn


def template(base: Path) -> tuple[Path, list]:
    from telegram_archive.core.database import Database
    data = base / "data"
    config.SECRETS_PATH, config.METADATA_KEYS_PATH = data / "auth" / "credentials.json", data / "auth" / "provider_keys.json"
    config.PLAYER_CACHE_DIR, config.DATA_LOCATION_FILE = data / "cache", data / "data_location.txt"
    path = base / "template.db"
    d = Database(path)
    d.flush_event_buffer()
    timer = getattr(d, "_event_flush_timer", None)
    if timer is not None:
        timer.cancel()
    d._close_read_connections()
    d.conn.close()
    conn = sqlite3.connect(path)
    schema = [row[0] for row in conn.execute(
        "SELECT sql FROM sqlite_master WHERE sql IS NOT NULL AND type IN ('table','index') AND tbl_name IN (%s) "
        "ORDER BY type='index', name" %
        ",".join("?" * len(SCHEMA_TABLES)), SCHEMA_TABLES)]
    for table in TABLES + ["media", "thumbnail_cache"]:
        conn.execute(f"DELETE FROM {table}")
    conn.execute("DELETE FROM settings")
    conn.commit()
    conn.close()
    return path, schema


def dump(conn) -> dict:
    out = {}
    for table in TABLES:
        rows = []
        for row in conn.execute(f"SELECT * FROM {table} ORDER BY rowid"):
            item = dict(row)
            if table == "telegram_move_cleanup":
                if item["next_attempt_at"] is not None and item["next_attempt_at"] not in SEEDED:
                    minutes = conn.execute("SELECT CAST(ROUND((julianday(?)-julianday('now'))*1440) AS INTEGER)",
                                           (item["next_attempt_at"],)).fetchone()[0]
                    item["next_attempt_at"] = f"<in {minutes} minutes>"
                if item["last_error"]:
                    item["last_error"] = "<error>" if item["status"] == "PENDING" else item["last_error"]
            rows.append(item)
        out[table] = rows
    out["settings"] = [dict(r) for r in conn.execute(
        "SELECT key,value FROM settings WHERE key LIKE 'inventory_highwater_v1_%' ORDER BY key")]
    return out


def doc(n, **more):
    return {"document_id": n, "access_hash": "77", "file_reference_b64": "cmVm", "name": f"clip{n}.mp4", "size": 1000 + n,
            "duration": 12.5, "width": 1280, "height": 720, "mime": "video/mp4", "caption": f"caption {n}", "date": "2026-01-02T03:04:05",
            **more}


def op(name, **args):
    return {"op": name, **args}


CASES = [
    {"name": "register: a document, refreshed without it, seen again elsewhere", "seed": [], "ops": [
        op("register", channel=CH, message=10, record=doc(501), media_id=7, thumbnail_message_id=11),
        op("register", channel=CH, message=10, record={"caption": "", "size": 0, "name": "", "companion_message_ids": [12]}),
        op("register", channel=CH2, message=40, record=doc(501, caption="", size_bytes=5, size=None, mime=None, mime_type="video/x")),
        op("register", channel=CH, message=10, record={"document_id": "0", "oshash": "abc", "video_phash": "ph"}, thumbnail_message_id=11),
        op("document", channel=CH, message=10), op("document", channel=CH2, message=40), op("document", channel=CH, message=99),
    ]},
    {"name": "register: a legacy message upgraded to its document", "seed": [], "ops": [
        op("register", channel=CH, message=20, record={"name": "old.mp4", "size": "300", "duration": "4.5", "companion_message_ids": ["21", "x"]},
           thumbnail_message_id=21),
        op("register", channel=CH, message=20, record=doc(777, width=-4, height="2")),
        op("register", channel=CH, message=21, record={"grouped_id": 99, "date": "", "message_date": "2026-02-02"}),
    ]},
    {"name": "register: what is refused", "seed": [], "ops": [
        op("register", channel="abc", message=1, record={}), op("register", channel=CH, message=0, record={}),
        op("register", channel="", message=3, record={}), op("register", channel="12-3", message=3, record={}),
        op("register", channel="-5", message=3, record={}),
    ]},
    {"name": "prepared once", "seed": [], "ops": [
        op("prepared", channel=CH, message=10, prepared={"a": 1}),
        op("register", channel=CH, message=10, record=doc(600)),
        op("prepared", channel=CH, message=10, prepared={"a": 1}, oshash="os1"),
        op("prepared", channel=CH, message=10, prepared={"b": 2}, phash="ph2"),
        op("prepared", channel=CH, message=10),
        op("register", channel=CH, message=10, record=doc(600, caption="new")),
        op("document", channel=CH, message=10),
    ]},
    {"name": "channel scans and their diagnostics", "seed": [], "ops": [
        op("diagnostics", limit=12),
        op("scan", channel=CH, high_water=50, status="COMPLETE", detail={"messages": 120, "new_videos_found": 3, "floodwaits": 1, "full_history": True}),
        op("scan", channel=CH, high_water=20, status="PARTIAL", detail=None),
        op("scan", channel=CH2, high_water=-4, status="", detail={"messages": "7", "full_history": 0}),
        op("diagnostics", limit=12), op("diagnostics", limit=1), op("diagnostics", limit=0), op("diagnostics", limit=500),
        op("high_water", channel=CH, message=10, status="MOVE_REGISTERED"),
        op("high_water", channel=CH, message=80, status="UPLOAD_REGISTERED"),
        op("high_water", channel="-1001000000003", message=-5, status="MOVE_REGISTERED"),
        op("diagnostics", limit=12),
    ], "seed_settings": {"inventory_highwater_v1_-1001000000001": 60}},
    {"name": "thumbnail links", "seed": [
        "INSERT INTO thumbnail_cache(source_channel,video_message_id,thumbnail_message_id,mime,data,updated_at) VALUES('-1001000000001',30,32,'image/jpeg',x'00','2026-01-03')",
        "INSERT INTO thumbnail_cache(source_channel,video_message_id,thumbnail_message_id,mime,data,updated_at) VALUES('-1001000000001',40,40,'image/jpeg',x'00','2026-01-03')",
    ], "ops": [
        op("resolve", channel=CH, video=30, media_thumb=35, location={"thumbnail_message_id": 36}),
        op("resolve", channel=CH, video=30, media_thumb=30, location={"thumbnail_message_id": 36}),
        op("resolve", channel=CH, video=30, media_thumb=None, location={"thumbnail_message_id": "x"}),
        op("resolve", channel=CH, video=30, media_thumb=-3, location=None),
        op("resolve", channel=CH, video=40, media_thumb=None, location=None),
        op("resolve", channel=CH2, video=30, media_thumb=None, location=None),
    ]},
    {"name": "a thumbnail shared or not", "seed": [
        "INSERT INTO media(source_channel,source_message_id,thumbnail_message_id,status,title) VALUES('-1001000000001',50,51,'READY','a')",
        "INSERT INTO media(source_channel,source_message_id,thumbnail_message_id,status,title) VALUES('-1001000000001',60,51,'SOURCE_DELETED','b')",
        "INSERT INTO media(source_channel,source_message_id,thumbnail_message_id,status,title) VALUES('-1001000000001',70,71,'READY','c')",
        "INSERT INTO media(source_channel,source_message_id,thumbnail_message_id,status,title) VALUES('-1001000000001',72,71,'ready','d')",
        "INSERT INTO media(source_channel,source_message_id,thumbnail_message_id,status,title) VALUES('-1001000000001',81,0,'READY','e')",
        "INSERT INTO thumbnail_cache(source_channel,video_message_id,thumbnail_message_id,mime,data,updated_at) VALUES('-1001000000001',90,91,'image/jpeg',x'00','2026-01-01')",
        "INSERT INTO thumbnail_cache(source_channel,video_message_id,thumbnail_message_id,mime,data,updated_at) VALUES('-1001000000001',92,93,'image/jpeg',x'00','2026-01-01')",
        "INSERT INTO media(source_channel,source_message_id,thumbnail_message_id,status,title) VALUES('-1001000000001',92,0,'DELETED_BY_ARCHIVE_X','f')",
        "INSERT INTO telegram_document_locations(channel_id,message_id,registry_key,thumbnail_message_id,location_state,last_seen_at) "
        "VALUES('-1001000000001',100,'k',101,'PRESENT','t')",
        "INSERT INTO telegram_document_locations(channel_id,message_id,registry_key,thumbnail_message_id,location_state,last_seen_at) "
        "VALUES('-1001000000001',102,'k',103,'deleted_by_archive_x','t')",
    ], "ops": [
        op("unshared", channel=CH, video=50, thumb=51), op("unshared", channel=CH, video=60, thumb=51),
        op("unshared", channel=CH, video=70, thumb=71), op("unshared", channel=CH, video=80, thumb=81),
        op("unshared", channel=CH, video=1, thumb=91), op("unshared", channel=CH, video=90, thumb=91),
        op("unshared", channel=CH, video=1, thumb=93), op("unshared", channel=CH, video=1, thumb=101),
        op("unshared", channel=CH, video=100, thumb=101), op("unshared", channel=CH, video=1, thumb=103),
        op("unshared", channel=CH, video=5, thumb=5), op("unshared", channel=CH, video=0, thumb=5),
        op("unshared", channel="", video=5, thumb=6), op("unshared", channel=CH2, video=50, thumb=51),
    ]},
    {"name": "a location moved", "seed": [], "ops": [
        op("rekey", old_channel=CH, old_message=10, new_channel=CH2, new_message=40),
        op("register", channel=CH, message=10, record=doc(800), thumbnail_message_id=11),
        op("prepared", channel=CH, message=10, prepared={"ready": True}),
        op("rekey", old_channel=CH, old_message=10, new_channel=CH2, new_message=40, thumbnail=None,
           destination={"file_reference_b64": "bmV3", "date": "2026-03-03", "caption": ""}),
        op("document", channel=CH2, message=40), op("document", channel=CH, message=10),
        op("register", channel=CH, message=12, record=doc(801)),
        op("register", channel=CH2, message=41, record=doc(802, caption="kept")),
        op("rekey", old_channel=CH, old_message=12, new_channel=CH2, new_message=41, thumbnail=45),
        op("rekey", old_channel=CH, old_message=12, new_channel=CH2, new_message=42, thumbnail=0),
    ]},
]

CLEANUP_WORLD = {"channels": [{"id": int(CH), "title": "Source", "messages": [
    {"id": 10, "document": {"id": 501, "name": "a.mp4", "size": 100}},
    {"id": 11, "document": {"id": 502, "name": "b.mp4", "size": 100}},
    {"id": 12, "document": {"id": 503, "name": "c.mp4", "size": 100}},
    {"id": 13, "document": {"id": 504, "name": "d.mp4", "size": 100}},
    {"id": 14, "text": "no document"},
    {"id": 20, "text": "not a photo either"},
]}]}


def cleanup_row(message, document_id, *, retry=0, next_at=None, created="2026-01-0%d", status="PENDING"):
    return ("INSERT INTO telegram_move_cleanup(source_channel,source_message_id,destination_channel,destination_message_id,document_id,"
            "retry_count,next_attempt_at,status,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?,?,?)",
            [CH, message, CH2, message + 100, document_id, retry, next_at, status, created % (message % 9 + 1), "t"])


CLEANUP_CASES = [
    {"name": "the moved sources are deleted when they are still the same", "limit": 10, "faults": [], "rows": [
        cleanup_row(10, "501"), cleanup_row(11, "999"), cleanup_row(12, ""), cleanup_row(13, "504", next_at="2000-01-01 00:00:00"),
        cleanup_row(15, "505"), cleanup_row(14, "photo:abc"), cleanup_row(16, "photo:7"), cleanup_row(17, "photo:-3"),
        cleanup_row(18, "506", next_at="2999-01-01 00:00:00"), cleanup_row(19, "507", status="DONE"),
        cleanup_row(20, "photo:9"),
    ], "locations": [(10,), (13,), (15,)]},
    {"name": "a deletion that fails is tried later", "limit": 10, "faults": [
        {"method": "delete_messages", "call": 1, "error": "connection"}], "rows": [cleanup_row(10, "501", retry=3)], "locations": []},
    {"name": "a lookup that fails is tried later, at most 6 hours on", "limit": 10, "faults": [
        {"method": "get_messages", "call": 1, "error": "channel_private"}], "rows": [cleanup_row(10, "501", retry=12)], "locations": []},
    {"name": "the limit", "limit": 2, "faults": [], "rows": [cleanup_row(10, "501"), cleanup_row(11, "502"), cleanup_row(12, "503")],
     "locations": []},
    {"name": "the limit is at least one", "limit": 0, "faults": [], "rows": [cleanup_row(10, "501"), cleanup_row(11, "502")],
     "locations": []},
]


def py_answer(value):
    return json.loads(json.dumps(value, default=str))


def run_case(path: Path, case: dict) -> dict:
    conn = sqlite3.connect(path, check_same_thread=False)
    conn.row_factory = sqlite3.Row
    db = Db(conn)
    for sql in case["seed"]:
        conn.execute(sql)
    for key, value in case.get("seed_settings", {}).items():
        db.set_setting(key, value)
    conn.commit()
    results = []
    for index, o in enumerate(case["ops"]):
        o = json.loads(json.dumps(o, sort_keys=True))   # the order the cases file keeps (a detail is saved in its keys' order)
        now = f"2026-12-24T10:00:{index:02d}+00:00"
        reg._now = lambda now=now: now
        kind = o["op"]
        try:
            if kind == "register":
                answer = reg.register_known_message(db, channel_id=o["channel"], message_id=o["message"], record=o["record"],
                                                    media_id=o.get("media_id"), thumbnail_message_id=o.get("thumbnail_message_id"))
            elif kind == "prepared":
                answer = reg.mark_prepared(db, channel_id=o["channel"], message_id=o["message"], prepared=o.get("prepared"),
                                           oshash=o.get("oshash", ""), phash=o.get("phash", ""))
            elif kind == "document":
                answer = reg.document_for_location(db, o["channel"], o["message"])
            elif kind == "scan":
                reg.record_channel_scan(db, o["channel"], high_water_mark=o["high_water"], status=o["status"], detail=o["detail"])
                answer = None
            elif kind == "diagnostics":
                answer = reg.recent_channel_scan_diagnostics(db, o["limit"])
            elif kind == "resolve":
                answer = reg.resolve_linked_thumbnail_message_id(db, channel_id=o["channel"], video_message_id=o["video"],
                                                                 media_thumbnail_message_id=o["media_thumb"], location=o["location"])
            elif kind == "unshared":
                answer = reg.thumbnail_message_is_unshared(db, channel_id=o["channel"], video_message_id=o["video"],
                                                           thumbnail_message_id=o["thumb"])
            elif kind == "rekey":
                reg.rekey_location(db, old_channel=o["old_channel"], old_message=o["old_message"], new_channel=o["new_channel"],
                                   new_message=o["new_message"], thumbnail_message_id=o.get("thumbnail"),
                                   destination_record=o.get("destination"))
                answer = None
            elif kind == "high_water":
                answer = reg.advance_channel_high_water(db, o["channel"], o["message"], status=o["status"])
            else:
                raise AssertionError(kind)
            answer = {"answer": py_answer(answer)}
        except ValueError as exc:
            answer = {"error": str(exc)}
        results.append({"now": now, **answer, "state": dump(conn)})
    conn.close()
    return {**case, "results": results}


def run_cleanup(path: Path, case: dict) -> dict:
    conn = sqlite3.connect(path, check_same_thread=False)
    conn.row_factory = sqlite3.Row
    db = Db(conn)
    seed = []
    for sql, args in case["rows"]:
        conn.execute(sql, args)
        seed.append([sql, args])
    for (message,) in case["locations"]:
        conn.execute("INSERT INTO telegram_document_locations(channel_id,message_id,registry_key,location_state,last_seen_at) "
                     "VALUES(?,?,?,'PRESENT','t')", (CH, message, f"doc:{message}"))
    conn.commit()
    world = json.loads(json.dumps(CLEANUP_WORLD))
    world["faults"] = case["faults"]
    tg = fake.FakeTelegram(world)
    now = "2026-12-24T11:00:00+00:00"
    reg._now = lambda: now
    answer = asyncio.run(reg.retry_pending_move_deletions(db, tg, limit=case["limit"]))
    state = dump(conn)
    retries = [[r["source_message_id"], r["retry_count"], r["status"]] for r in conn.execute(
        "SELECT * FROM telegram_move_cleanup ORDER BY rowid")]
    conn.close()
    return {"name": case["name"], "limit": case["limit"], "faults": case["faults"], "world": world, "seed": seed,
            "locations": case["locations"], "now": now, "answer": answer, "calls": dict(sorted(tg.calls.items())),
            "state": state, "retries": retries}


def build() -> str:
    base = Path(tempfile.mkdtemp(prefix="ax-registry-"))
    saved_now = reg._now
    try:
        path, schema = template(base)
        cases, cleanups = [], []
        for i, case in enumerate(CASES):
            copy = base / f"case{i}.db"
            shutil.copy(path, copy)
            cases.append(run_case(copy, case))
        for i, case in enumerate(CLEANUP_CASES):
            copy = base / f"cleanup{i}.db"
            shutil.copy(path, copy)
            cleanups.append(run_cleanup(copy, case))
    finally:
        reg._now = saved_now
        shutil.rmtree(base, ignore_errors=True)
    return json.dumps({"schema": schema, "cases": cases, "cleanups": cleanups}, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text() != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_telegram_registry_vectors.py")
        print("up to date")
        return
    OUT.write_text(text)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
