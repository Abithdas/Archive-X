"""Record the split-upload registry (`store_split_group`, `finalize_split_group`, `load_split_group` of `core/split_files.py`) for
`ax_db::split_groups`.

Each case starts from a copy of a database made by Python's own `Database()` (so the tables are the app's) and runs the operations
in order, each at its own fixed time. What is kept after each one: its answer or error (class and text), and every row of
`split_file_groups` and `split_file_parts`. A store Python refuses at SQLite (another group has the message) leaves its half-written
group in Python's open transaction; the recorder rolls it back, as `ax_db::split_groups` writes nothing then.

`crates/ax-db/tests/split_groups.rs` replays them on the same tables (`schema` below).

    python tools/parity/gen_split_groups_vectors.py            # rewrite the cases
    python tools/parity/gen_split_groups_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import json
import sqlite3
import sys
import tempfile
import threading
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools" / "parity"))

OUT = ROOT / "crates" / "ax-db" / "tests" / "split_groups_cases.json"

import gen_telegram_registry_vectors as registry  # noqa: E402  (the same template database)
from telegram_archive import config  # noqa: E402
from telegram_archive.core import resource_registry  # noqa: E402
from telegram_archive.core import split_files as sf  # noqa: E402

TABLES = ["split_file_groups", "split_file_parts"]
CH = "-1001000000001"
CH2 = "-1001000000002"


class Db:
    def __init__(self, conn):
        self.conn = conn
        self.lock = threading.RLock()


def part(i, message, size, name=None, logical=None):
    p = {"part_index": i, "message_id": message, "size_bytes": size}
    if name is not None:
        p["telegram_filename"] = name
    if logical is not None:
        p["logical_filename"] = logical
    return p


RAW = [part(1, 10, 100, "Movie.mkv.001"), part(2, 11, 50, "Movie.mkv.002")]
PLAY = [part(1, 20, 90, "Movie.part01.mkv"), part(2, 21, 70, "Movie.part02.mkv")]
FACTS = {"mime_type": "video/x-matroska", "duration": 12.5, "width": 1920, "height": 1080, "fps": 29.97, "bitrate": 800,
         "video_codec": "h264", "audio_codec": "aac", "caption": "a caption"}


def store(group="g1", channel=CH, logical="Movie.mkv", primary=10, thumb=None, total=150, parts=RAW, facts=None, identity="", status="PREPARING"):
    return {"op": "store", "group": group, "channel": channel, "logical": logical, "primary": primary, "thumb": thumb, "total": total,
            "parts": parts, "facts": facts or {}, "identity": identity, "status": status}


def fin(group="g1", status="VERIFIED"):
    return {"op": "finalize", "group": group, "status": status}


def load(channel=CH, message=10):
    return {"op": "load", "channel": channel, "message": message}


CASES = [
    {"name": "store, verify and load a raw split", "ops": [
        store(facts=FACTS, identity="id:1", thumb=12), load(), load(message=11), load(message=12), load(channel=CH2), fin(), load(),
        fin(status="failed"), load()]},
    {"name": "a playable split keeps its parts' total", "ops": [
        store(group="p", primary=20, parts=PLAY, total=999), fin(group="p"), load(message=21)]},
    {"name": "stored again replaces the group and its parts", "ops": [
        store(), store(parts=[part(1, 10, 100, "Movie.mkv.001"), part(2, 11, 40), part(3, 13, 10)], total=150, thumb=14,
                       facts={"codec": "hevc", "mime_type": ""}, status="verified"), load(message=13)]},
    {"name": "what a store refuses", "ops": [
        store(group=" "), store(channel=""), store(channel="abc"), store(channel="12-3"), store(channel="--5", logical="x/Movie.mkv"),
        store(group="g2", logical="", parts=RAW), store(group="g3", parts=[]), store(group="g4", status="DONE"),
        store(group="g5", parts=[RAW[0], part(3, 12, 5, "Movie.mkv.003")], total=105),
        store(group="g6", parts=[RAW[0], part(2, 0, 50, "Movie.mkv.002")]), store(group="g7", parts=[RAW[0], part(2, 11, 0)], total=100),
        store(group="g8", parts=[RAW[0], part(2, 11, 50, "Other.mkv.002")]),
        store(group="g9", parts=[RAW[0], part(2, 11, 50, "Movie.mkv.002", logical="Other.mkv")]),
        store(group="g10", total=151), store(group="g11", primary=11), store(group="g12", primary=0),
        store(group="g13", thumb=11, status="VERIFIED"), store(group="g14", thumb=11), store(group="g15", primary=None)]},
    {"name": "a message already in another group is refused and nothing is written", "ops": [
        store(), store(group="other", parts=[part(1, 30, 1, "Movie.mkv.001"), part(2, 11, 1, "Movie.mkv.002")], primary=30, total=2),
        load(message=30)]},
    {"name": "what verifying refuses", "seed": [
        "INSERT INTO split_file_groups(group_id,destination_channel,logical_filename,primary_message_id,thumbnail_message_id,total_size,part_count,created_at,updated_at) VALUES"
        "('gap','%s','A.mkv',1,NULL,20,3,'t','t'),('size','%s','A.mkv',4,NULL,99,1,'t','t'),('empty','%s','A.mkv',5,NULL,0,1,'t','t'),"
        "('name','%s','A.mkv',6,NULL,5,1,'t','t'),('chan','%s','A.mkv',7,NULL,5,1,'t','t'),('prim','%s','A.mkv',99,NULL,5,1,'t','t'),"
        "('sheet','%s','A.mkv',9,9,5,1,'t','t'),('none','%s','A.mkv',NULL,NULL,0,0,'t','t')" % ((CH,) * 8),
        "INSERT INTO split_file_parts(group_id,part_index,destination_channel,message_id,logical_filename,telegram_filename,size_bytes,created_at) VALUES"
        "('gap',1,'%s',1,'A.mkv','A.mkv.001',10,'t'),('gap',3,'%s',3,'A.mkv','A.mkv.003',10,'t'),('size',1,'%s',4,'A.mkv','A.mkv.001',5,'t'),"
        "('empty',1,'%s',5,'A.mkv','A.mkv.001',0,'t'),('name',1,'%s',6,'A.mkv','B.mkv.001',5,'t'),('chan',1,'%s',7,'A.mkv','A.mkv.001',5,'t'),"
        "('prim',1,'%s',8,'A.mkv','A.mkv.001',5,'t'),('sheet',1,'%s',9,'A.mkv','A.part01.mkv',5,'t')" % (CH, CH, CH, CH, CH, CH2, CH, CH)],
     "ops": [fin(group="gap"), fin(group="size"), fin(group="empty"), fin(group="name"), fin(group="chan"), fin(group="prim"),
             fin(group="sheet"), fin(group="none"), fin(group="missing"), fin(group="gap", status="PREPARING"), fin(group="gap", status=""),
             fin(group="gap", status="incomplete"), fin(group="size", status="FAILED"),
             load(message=1), load(message=4), load(message=5), load(message=6), load(channel=CH2, message=7), load(message=8),
             load(message=9), load(message=99)]},
    {"name": "a verified group that no longer holds together is refused when read", "seed": [
        "INSERT INTO split_file_groups(group_id,destination_channel,logical_filename,primary_message_id,thumbnail_message_id,total_size,part_count,status,created_at,updated_at) VALUES"
        "('gap','%s','A.mkv',1,NULL,20,3,'VERIFIED','t','t'),('prim','%s','A.mkv',99,NULL,5,1,'VERIFIED','t','t'),"
        "('name','%s','A.mkv',6,NULL,5,1,'verified','t','t'),('chan','%s','A.mkv',7,NULL,5,1,'VERIFIED','t','t'),"
        "('sheet','%s','A.mkv',9,9,5,1,'VERIFIED','t','t'),('ok','%s','',20,NULL,5,1,'VERIFIED','t','t'),"
        "('tot','%s','A.mkv',30,NULL,99,1,'VERIFIED','t','t'),('emp','%s','',40,NULL,5,1,'VERIFIED','t','t')" % ((CH,) * 8),
        "INSERT INTO split_file_parts(group_id,part_index,destination_channel,message_id,logical_filename,telegram_filename,size_bytes,created_at) VALUES"
        "('gap',1,'%s',1,'A.mkv','A.mkv.001',10,'t'),('gap',2,'%s',2,'A.mkv','A.mkv.002',10,'t'),('prim',1,'%s',8,'A.mkv','A.mkv.001',5,'t'),"
        "('name',1,'%s',6,'A.mkv','A.part1.mkv',5,'t'),('chan',1,'%s',7,'A.mkv','A.mkv.001',5,'t'),('sheet',1,'%s',9,'A.mkv','A.mkv.001',5,'t'),"
        "('ok',1,'%s',20,'','.001',5,'t'),('tot',1,'%s',30,'A.mkv','A.mkv.001',5,'t'),('emp',1,'%s',40,'','.part01.mkv',5,'t')"
        % (CH, CH, CH, CH, CH2, CH, CH, CH, CH)],
     "ops": [load(message=2), load(message=8), load(message=6), load(message=7), load(channel=CH2, message=7), load(message=9),
             load(message=20), load(message=30), load(message=40)]},
]


def dump(conn) -> dict:
    return {t: [dict(r) for r in conn.execute(f"SELECT * FROM {t} ORDER BY rowid")] for t in TABLES}


def run_case(path: Path, case: dict) -> dict:
    conn = sqlite3.connect(path, check_same_thread=False)
    conn.row_factory = sqlite3.Row
    db = Db(conn)
    for sql in case.get("seed", []):
        conn.execute(sql)
    conn.commit()
    results = []
    for index, o in enumerate(case["ops"]):
        now = f"2026-12-25T10:00:{index:02d}+00:00"
        config.now_iso = lambda now=now: now
        try:
            if o["op"] == "store":
                sf.store_split_group(db, group_id=o["group"], destination_channel=o["channel"], logical_filename=o["logical"],
                                     primary_message_id=o["primary"], thumbnail_message_id=o["thumb"], total_size=o["total"],
                                     parts=o["parts"], metadata=o["facts"], identity_key=o["identity"], status=o["status"])
                answer = {"answer": None}
            elif o["op"] == "finalize":
                sf.finalize_split_group(db, o["group"], status=o["status"])
                answer = {"answer": None}
            else:
                answer = {"answer": sf.load_split_group(db, o["channel"], o["message"])}
        except (ValueError, sqlite3.Error) as exc:
            conn.rollback()
            answer = {"error": type(exc).__name__, "text": str(exc)}
        results.append({"now": now, **answer, "state": dump(conn)})
    conn.close()
    return {**case, "results": results}


def build() -> str:
    with tempfile.TemporaryDirectory() as tmp:
        base = Path(tmp)
        path, _ = registry.template(base)
        resource_registry.ensure_resource_tables = lambda db: None   # the template has the tables (Database() made them)
        conn = sqlite3.connect(path)
        schema = [row[0] for row in conn.execute(
            "SELECT sql FROM sqlite_master WHERE sql IS NOT NULL AND type IN ('table','index') AND tbl_name IN ('split_file_groups','split_file_parts') "
            "ORDER BY type='index', name")]
        conn.close()
        cases = []
        for n, case in enumerate(CASES):
            copy = base / f"case{n}.db"   # its own name: a reused one would pick up the last case's -wal file
            copy.write_bytes(path.read_bytes())
            cases.append(run_case(copy, case))
    return json.dumps({"schema": schema, "cases": cases}, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text() != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_split_groups_vectors.py")
        print("up to date")
        return
    OUT.write_text(text)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
