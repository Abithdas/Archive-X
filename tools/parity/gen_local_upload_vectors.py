"""Record a video's readiness record and a folder video's identity carried to its Telegram copy (`core/resource_registry.py`:
`sync_media_state`, `sync_message_state`; `engines/local_upload_bridge.py`: `required_width`, `carry_identity`) for
`ax_db::resource_state` and `ax_telegram::local_upload`.

Each case starts from a copy of a database made by Python's own `Database()`, with its rows written before Python opens it (Python's
opening then adds their readiness rows). The whole schema, triggers included, and the rows as Python's opening left them are kept, so
the replay starts where Python started. The steps run in order, and after each the answer and the rows of the tables they write are kept.

`crates/ax-telegram/tests/local_upload.rs` replays them.

    python tools/parity/gen_local_upload_vectors.py            # rewrite the cases
    python tools/parity/gen_local_upload_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import json
import os
import re
import shutil
import sqlite3
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(Path(__file__).resolve().parent))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "local_upload_cases.json"

from gen_send_caption_vectors import template  # noqa: E402

from telegram_archive import config  # noqa: E402
from telegram_archive.core import resource_registry as rr  # noqa: E402
from telegram_archive.core import telegram_registry as tr  # noqa: E402
from telegram_archive.engines import local_upload_bridge as lub  # noqa: E402

NOW = "2026-12-25T11:00:00+00:00"
CLOCK = re.compile(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\+00:00")
LOCAL = "-9000000000001"
TG = "-1001234567890"

# the tables the steps write, and the columns kept of each
KEPT = {
    "media": "id,source_channel,source_message_id,title,release_date,identification_state,updated_at",
    "local_video_files": "channel_id,message_id,path",
    "media_screen": "media_id,title_id,season,episode,state,confidence,source,chosen,candidates,parser,updated_at",
    "video_performers": "video_id,performer_id",
    "video_studios": "video_id,studio_id",
    "video_tags": "video_id,tag_id",
    "resource_state": "*",
    "resource_events": "*",
    "telegram_document_registry": "registry_key,prepared_state,prepared_at,prepared_json,oshash,phash,updated_at",
    "telegram_document_locations": "*",
    "asset_registry": "*",
    "performers": "id,name",
    "studios": "id,name",
    "tags": "id,name",
}

# the order the replay writes the starting rows in: names before their links
START_ORDER = ["performers", "studios", "tags", "media", "local_video_files", "media_screen", "video_performers", "video_studios", "video_tags",
               "resource_state", "resource_events", "asset_registry", "telegram_document_registry", "telegram_document_locations"]

LIBRARY = [
    # local folder videos
    "INSERT INTO media(id,source_channel,source_message_id,filename,title,release_date,identification_state,status) VALUES"
    f"(1,'{LOCAL}',1,'a.mp4','Matched Movie','2021-03-04','MATCHED','SCANNED'),"
    f"(2,'{LOCAL}',2,'b.mp4','b','', 'NEW','SCANNED'),"
    f"(3,'{LOCAL}',3,'c.mp4','Verified Show','2020-01-01','VERIFIED','SCANNED'),"
    f"(4,'{LOCAL}',4,'d.mp4',NULL,NULL,NULL,'SCANNED')",
    # their copies in a channel
    "INSERT INTO media(id,source_channel,source_message_id,filename,title,release_date,identification_state,status,oshash,video_phash) VALUES"
    f"(11,'{TG}',101,'a.mp4','a',NULL,'NEW','INDEXED','0123456789abcdef','ph1'),"
    f"(12,'{TG}',102,'b.mp4','b',NULL,'NEW','INDEXED',NULL,NULL),"
    f"(13,'{TG}',103,'c.mp4','old title','1999-09-09','PENDING','INDEXED','',''),"
    "(14,'not-a-number',104,'x.mp4','x',NULL,'NEW','INDEXED',NULL,NULL)",
    "INSERT INTO local_video_files(channel_id,message_id,path,size,mtime) VALUES"
    f"('{LOCAL}',1,'<folder>/a.mp4',10,'t'),('{LOCAL}',2,'<folder>/b.mp4',10,'t'),('{LOCAL}',3,'<folder>/sub/c.mp4',10,'t'),"
    f"('{LOCAL}',4,'<folder>/d.mp4',10,'t')",
    "INSERT INTO performers(id,name) VALUES(1,'Ann'),(2,'Bo'),(3,'Unknown Performer')",
    "INSERT INTO studios(id,name) VALUES(1,'Big'),(2,'Unknown Studio')",
    "INSERT INTO tags(id,name) VALUES(1,'drama'),(2,'comedy')",
    "INSERT INTO video_performers(video_id,performer_id) VALUES(1,1),(1,2),(3,2),(11,2),(13,3)",
    "INSERT INTO video_studios(video_id,studio_id) VALUES(1,1),(3,1),(13,2)",
    "INSERT INTO video_tags(video_id,tag_id) VALUES(1,1),(1,2),(2,2)",
    "INSERT INTO media_screen(media_id,title_id,season,episode,state,confidence,source,chosen,candidates,parser,updated_at) VALUES"
    "(1,77,NULL,NULL,'MATCHED',0.93,'tmdb',1,'[1,2]',1,'t0'),(3,88,2,5,'VERIFIED',1.0,'user',1,'[]',0,'t0'),"
    "(13,5,1,1,'GUESSED',0.1,'parser',0,'[9]',1,'t0')",
    "INSERT INTO asset_registry(media_id,entity_type,entity_id,asset_type,path,state,created_at,updated_at) VALUES"
    "(11,'media','11','PLAYBACK_REPRESENTATIVE','p','READY','t','t'),(14,'media','14','PLAYBACK_REPRESENTATIVE','p','READY','t','t'),(13,'media','13','PLAYBACK_REPRESENTATIVE','p','MISSING','t','t')",
]


def register(d) -> None:
    """The channel copies' registry rows, written by Python's own registry."""
    for ch, mid, msg in ((TG, 11, 101), (TG, 12, 102), (TG, 13, 103)):
        tr.register_known_message(d, channel_id=ch, message_id=msg, media_id=mid,
                                  record={"document_id": 5000 + msg, "access_hash": 9, "file_size": 10, "file_name": f"m{msg}.mp4"})


CASES = [
    {"name": "identities carried to the channel copies", "steps": [
        {"op": "sql", "sql": "UPDATE resource_state SET snapshot_state='READY' WHERE media_id IN (11,13)"},
        {"op": "carry", "path": "<folder>/a.mp4", "dest": 11},
        {"op": "carry", "path": "<folder>/b.mp4", "dest": 12},
        {"op": "carry", "path": "<folder>/./sub/../sub/c.mp4", "dest": 13},
        {"op": "carry", "path": "<folder>/d.mp4", "dest": 14},
        {"op": "carry", "path": "<folder>/a.mp4", "dest": 11},
        {"op": "carry", "path": "<folder>/nothing.mp4", "dest": 12},
        {"op": "carry", "path": "<folder>/a.mp4", "dest": 0},
        {"op": "carry", "path": "<folder>/a.mp4", "dest": -3},
        {"op": "carry", "path": "<folder>/b.mp4", "dest": 999},
    ]},
    {"name": "readiness states", "steps": [
        {"op": "sync", "media": 11, "states": {"metadata": "COMPLETE", "entity": "COMPLETE", "snapshot": "PENDING"}},
        {"op": "sync", "media": 11, "states": {"snapshot": "READY"}},
        {"op": "sync", "media": 12, "states": {"catalogue": "COMPLETE", "snapshot": "READY"}},
        {"op": "sync", "media": 12, "states": {"metadata": "COMPLETE", "entity": "COMPLETE", "reason": "WHY", "external_access": "NONE"}},
        {"op": "sync", "media": 12, "states": {"fingerprint": "FAILED", "provider": "STALE", "reason": "", "bump_revision": True}},
        {"op": "sync", "media": 12, "states": {"bump_revision": True, "external_access": "TELEGRAM"}},
        {"op": "sql", "sql": "INSERT INTO asset_registry(media_id,entity_type,entity_id,asset_type,path,state,created_at,updated_at) VALUES"
                             "(12,'media','12','PLAYBACK_REPRESENTATIVE','p','READY','t','t')"},
        {"op": "sync", "media": 12, "states": {"reason": "READY_NOW"}},
        {"op": "sql", "sql": "UPDATE telegram_document_locations SET channel_id='not-a-number',message_id=104 "
                             f"WHERE channel_id='{LOCAL}' AND message_id=4"},
        {"op": "sync", "media": 14, "states": {"metadata": "COMPLETE", "entity": "COMPLETE", "snapshot": "READY"}},
        {"op": "sync", "media": 999, "states": {"catalogue": "COMPLETE", "reason": "NO_SUCH_VIDEO"}},
        {"op": "message", "channel": TG, "message": 103, "states": {"snapshot": "MISSING", "reason": "BY_MESSAGE"}},
        {"op": "message", "channel": TG, "message": 999, "states": {"snapshot": "MISSING", "reason": "NOT_THERE"}},
    ]},
]

WIDTHS = [-5, 0, 1, 320, 959, 960, 961, 3840]


def schema(path: Path) -> list[str]:
    conn = sqlite3.connect(path)
    vtabs = [r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table' AND sql LIKE 'CREATE VIRTUAL TABLE%'")]
    out = []
    for kind in ("table", "index", "trigger", "view"):
        for name, sql in conn.execute("SELECT name,sql FROM sqlite_master WHERE type=? AND sql IS NOT NULL ORDER BY rowid", (kind,)):
            if name.startswith("sqlite_") or any(name.startswith(v + "_") and name[len(v) + 1:] in
                                                  ("data", "idx", "content", "docsize", "config", "segments", "segdir", "stat")
                                                  for v in vtabs):
                continue
            out.append(sql)
    conn.close()
    return out


def dump(conn) -> dict:
    out = {}
    for table, cols in KEPT.items():
        cur = conn.execute(f"SELECT {cols} FROM {table} ORDER BY 1,2")
        out[table] = {"columns": [c[0] for c in cur.description], "rows": [list(r) for r in cur]}
    return out


def run_case(base: Path, tpl: Path, n: int, case: dict) -> dict:
    from telegram_archive.core.database import Database
    folder = base / f"folder{n}"
    (folder / "sub").mkdir(parents=True)
    real = os.path.realpath(folder)
    db_path = base / f"case{n}.db"
    shutil.copy(tpl, db_path)
    conn = sqlite3.connect(db_path)
    for sql in LIBRARY:
        conn.execute(sql.replace("<folder>", real))
    conn.commit()
    conn.close()
    d = Database(db_path)
    register(d)
    with d.lock:
        # the opening's own clock, so the recording is the same each time
        d.conn.execute("UPDATE resource_state SET updated_at=?", (NOW,))
        d.conn.commit()
        start = [[t, [c[0] for c in cur.description], [list(r) for r in cur]]
                 for t in START_ORDER for cur in [d.conn.execute(f"SELECT * FROM {t} ORDER BY rowid")]]
    results = []
    for step in case["steps"]:
        op = step["op"]
        if op == "sql":
            with d.lock:
                d.conn.executescript(step["sql"])
                d.conn.commit()
            answer = None
        elif op == "carry":
            answer = lub.carry_identity(d, step["path"].replace("<folder>", real), step["dest"])
        elif op == "sync":
            answer = rr.sync_media_state(d, step["media"], **step["states"])
        else:
            answer = rr.sync_message_state(d, step["channel"], step["message"], **step["states"])
        with d.lock:
            results.append({"answer": answer, "tables": dump(d.conn)})
    d._close_read_connections()
    d.conn.close()

    def local(v):
        # the folder, and the opening's own clock (every time the fixtures give is NOW or not a time), so the recording is the same each time
        return CLOCK.sub(NOW, v.replace(real, "<folder>")) if isinstance(v, str) else v
    start = [[t, cols, [[local(v) for v in r] for r in rows]] for t, cols, rows in start]
    for r in results:
        for t in r["tables"].values():
            t["rows"] = [[local(v) for v in row] for row in t["rows"]]
    return {**case, "start": start, "results": results}


def build() -> str:
    base = Path(tempfile.mkdtemp(prefix="ax-local-upload-"))
    try:
        tpl, _ = template(base, ["media"])
        config.now_iso = lambda: NOW
        cases = {"schema": schema(tpl), "now": NOW, "widths": [[w, lub.required_width(w)] for w in WIDTHS],
                 "cases": [run_case(base, tpl, n, c) for n, c in enumerate(CASES)]}
    finally:
        shutil.rmtree(base, ignore_errors=True)
    return json.dumps(cases, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_local_upload_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
