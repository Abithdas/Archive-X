"""Record the transfer's destination duplicate index from saved data (`media_manager/mm_vertical_mover.py`: `_transfer_saved_oshashes`,
`_transfer_duplicate_index_from_record`, `_transfer_saved_destination_index`, `transfer_destination_duplicate_ids`) for
`ax_telegram::transfer_dedupe`.

Each scenario is a database built from Archive X's own schema and a few rows; the Rust test builds the same one and runs the same reads.

`crates/ax-telegram/tests/transfer_dedupe.rs` replays them.

    python tools/parity/gen_transfer_dedupe_vectors.py            # rewrite the cases
    python tools/parity/gen_transfer_dedupe_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import contextlib
import json
import sqlite3
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(Path(__file__).resolve().parent))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "transfer_dedupe_cases.json"

import gen_send_caption_vectors as caption_vectors  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

TABLES = ["media", "telegram_document_locations", "telegram_document_registry", "telegram_channel_registry_state"]
CH = "-1002"
H1, H2, H3 = "0123456789abcdef", "fedcba9876543210", "00000000000000aa"


def loc(mid, key, state="PRESENT", channel=CH):
    return f"INSERT INTO telegram_document_locations(channel_id,message_id,registry_key,location_state,last_seen_at) VALUES('{channel}',{mid},'{key}','{state}','T')"


def reg(key, document_id="NULL", oshash="NULL", filename="NULL", size=0, duration=0, width=0, height=0):
    return ("INSERT INTO telegram_document_registry(registry_key,document_id,oshash,filename,size_bytes,duration,width,height,created_at,updated_at) "
            f"VALUES('{key}',{document_id},{oshash},{filename},{size},{duration},{width},{height},'T','T')")


def media(mid, channel=CH, filename="'clip.mp4'", size=1000, duration=60.0, width=1920, height=1080, oshash="NULL", uploaded="NULL",
          status="NULL"):
    return ("INSERT INTO media(source_channel,source_message_id,filename,size,duration,width,height,oshash,uploaded_oshash,status) "
            f"VALUES('{channel}',{mid},{filename},{size},{duration},{width},{height},{oshash},{uploaded},{status})")


def state(status, channel=CH):
    return f"INSERT INTO telegram_channel_registry_state(channel_id,last_scan_status,updated_at) VALUES('{channel}','{status}','T')"


BASE = [
    loc(10, "doc:111"), reg("doc:111", "'111'", f"'{H1}'", "'Movie.One.mkv'", 5000, 90.456, 1280, 720),
    loc(11, "doc:222"), reg("doc:222", "NULL", "NULL", "''", 0, 0, 0, 0), media(11, filename="'From Media.mp4'", oshash=f"' {H2.upper()} '"),
    loc(12, "msg:12"), reg("msg:12", "'0'", "'nothex'", "'Same.mp4'", 700, 10.005, 0, 0),
    loc(13, "doc:333", state="DELETED"), reg("doc:333", "'333'", f"'{H3}'"),
    loc(14, "doc:111"),
    loc(15, "doc:444", channel="-1009"), reg("doc:444", "'444'"),
    media(20, filename="'Lone.mp4'", uploaded=f"'{H3}'"), media(21, filename="'Gone.mp4'", status="'SOURCE_DELETED'"),
    media(22, filename="NULL", size="NULL", duration="NULL", width="NULL", height="NULL"),
    media(23, channel="-1009"), media("NULL"), media("'abc'"), media(-4),
]

SCENARIOS = [
    {"label": "complete inventory", "rows": BASE + [state("complete")]},
    {"label": "never scanned", "rows": BASE + [state("NEVER")]},
    {"label": "no state", "rows": BASE},
    {"label": "empty status", "rows": BASE + [state("")]},
    {"label": "empty complete", "rows": [state("COMPLETE")]},
    {"label": "width not a number", "rows": [state("COMPLETE"), loc(30, "doc:9"), reg("doc:9"), media(30, width="'wide'")]},
    {"label": "duration not a number", "rows": [state("COMPLETE"), media(31, duration="'long'")]},
    {"label": "size as text", "rows": [state("COMPLETE"), media(32, size="'77'"), media(33, size="'7.5'")]},
    {"label": "location id not a number", "rows": [state("COMPLETE"), media(40, oshash=f"'{H1}'"), loc("'x'", "doc:9"),
                                                   loc(41, "doc:10"), reg("doc:10", oshash=f"'{H2}'")]},
    {"label": "hash only in media", "rows": [loc(50, "doc:5"), reg("doc:5"), media(50, uploaded=f"'{H2}'", oshash=f"'{H1}'"),
                                             media(51, oshash="'short'")]},
    {"label": "registry hash before media's", "rows": [state("COMPLETE"), loc(60, "doc:60"), reg("doc:60", oshash=f"'{H1}'"),
                                                      media(60, oshash=f"'{H2}'"), media(61, oshash=f"'{H3}'")]},
    {"label": "no tables", "rows": None},
    {"label": "no database", "rows": "none"},
]


class Db:
    def __init__(self, conn):
        self.conn, self.logs = conn, []

    @contextlib.contextmanager
    def reading(self):
        yield self.conn

    def log(self, message, level="INFO"):
        self.logs.append([message, level])


def keys_json(keys):
    return [[k, list(v) if isinstance(v, tuple) else v] for k, v in keys]


def index_json(index):
    return [[[k, list(v) if isinstance(v, tuple) else v], ids] for (k, v), ids in index.items()]


def run(schema, scenario):
    if scenario["rows"] == "none":
        db = None
    else:
        conn = sqlite3.connect(":memory:")
        conn.row_factory = sqlite3.Row
        if scenario["rows"] is not None:
            for sql in schema + scenario["rows"]:
                conn.execute(sql)
        db = Db(conn)
    out = {"label": scenario["label"], "rows": scenario["rows"]}
    hashes = t._transfer_saved_oshashes(db, CH)
    out["oshashes"] = {str(k): v for k, v in sorted(hashes.items())}
    out["oshash_logs"] = list(db.logs) if db else []
    if db:
        db.logs.clear()
    found = t._transfer_saved_destination_index(db, CH)
    out["index"] = None if found is None else {"entries": index_json(found[0]), "count": found[1]}
    out["index_logs"] = list(db.logs) if db else []
    return out


RECORDS = [
    {}, {"registry_key": "doc:5"}, {"registry_key": "doc:", "document_id": " "}, {"registry_key": "doc:0"}, {"document_id": " 77 "}, {"document_id": "7", "registry_key": "doc:9"},
    {"document_id": 0}, {"document_id": 12}, {"registry_key": 5}, {"oshash": f" {H1.upper()} "}, {"oshash": "abc"},
    {"filename": " A/B.Movie.mp4 ", "size_bytes": 10, "width": 2, "height": 3, "duration": 1.005},
    {"media_filename": "x.mkv", "media_size": "12", "media_width": 4.9, "media_height": True, "media_duration": "2.675"},
    {"filename": "", "media_filename": "m.mp4", "size_bytes": 0, "media_size": 5}, {"size_bytes": "1.5"}, {"duration": "x"},
    {"duration": [1]}, {"width": None, "media_width": None}, {"duration": 2.5}, {"duration": 0.125}, {"duration": -0.001},
    {"filename": 5}, {"size_bytes": 1e15},
]


def build() -> str:
    with tempfile.TemporaryDirectory() as base:
        _tpl, schema = caption_vectors.template(Path(base), TABLES)
    keep = getattr(t, "_swallowed_note", None)
    t._swallowed_note = lambda *a, **k: None
    try:
        scenarios = [run(schema, s) for s in SCENARIOS]
    finally:
        t._swallowed_note = keep
    records = []
    for r in RECORDS:
        try:
            records.append([r, {"ok": keys_json(t._transfer_duplicate_index_from_record(r))}])
        except Exception as exc:  # noqa: BLE001 - every failure is recorded
            records.append([r, {"error": [type(exc).__name__, str(exc)]}])
    index = {("oshash", H1): [5, "7", 5], ("document_id", "9"): [7, 8, "x", None], ("signature", ("k", 1, 2, 3, 4.0)): [9, 5]}
    lookups = []
    for doc, oshash, sig in [("", "", "S"), ("9", "", "S"), ("9", H1, ("k", 1, 2, 3, 4.0)), ("", H1, ("k", 1, 2, 3, 4.0)), ("1", "x", "S")]:
        keep_sig, keep_doc = t._transfer_duplicate_signature, t._transfer_document_id
        t._transfer_duplicate_signature = lambda m, s=sig: s
        t._transfer_document_id = lambda m, d=doc: d
        try:
            keys = t._transfer_duplicate_keys(object(), oshash)
            ids = t.transfer_destination_duplicate_ids(index, SimpleNamespace(), oshash)
        finally:
            t._transfer_duplicate_signature, t._transfer_document_id = keep_sig, keep_doc
        lookups.append({"keys": keys_json(keys), "ids": ids})
    data = {"schema": schema, "channel": CH, "scenarios": scenarios, "records": records, "lookup_index": index_json(index),
            "lookups": lookups}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_transfer_dedupe_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
