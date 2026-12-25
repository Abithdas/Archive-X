"""Record the Telegram caption and the Send to Telegram settings (`engines/telegram_sender.py`: `render_caption`, `_fmt_duration`,
`_strip_tags`, `_remove_hashtag_placeholders`, `_sanitize_send_template`, `settings`, `save_settings`, `already_sent`,
`_video_fields`; `core/local_first.py`: `caption_requires_remote_metadata`; `html.unescape`) for `ax_telegram::caption` and
`ax_telegram::send_settings`.

The pure functions are recorded on chosen inputs, `html.unescape` on every one of Python's 2,231 named references too. The database
cases each start from a copy of a database made by Python's own `Database()`, run their steps in order (settings saved and read, a
video's caption fields with its performers, studios, tags and mapping locks), and keep each answer and the settings rows after it.

`crates/ax-telegram/tests/send_caption.rs` replays them on the same tables (`schema` below).

    python tools/parity/gen_send_caption_vectors.py            # rewrite the cases
    python tools/parity/gen_send_caption_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import html
import html.entities
import json
import shutil
import sqlite3
import sys
import tempfile
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "send_caption_cases.json"

from telegram_archive import config  # noqa: E402
from telegram_archive.core import local_first  # noqa: E402
from telegram_archive.engines import telegram_sender as ts  # noqa: E402

SCHEMA_TABLES = ["settings", "media", "performers", "video_performers", "local_video_performers", "studios", "video_studios", "tags",
                 "video_tags", "metadata_mapping_locks", "sent_log"]

UNESCAPE = ["", "plain", "&", "&&", "&amp;&lt;&gt &notit; &#65;&#x42;&#0;&#128;&#1;&#xD800;&#99999999999; &# &zz;", "&#x;", "&#;",
            "&#X41;&#x1F600;&#13;&#x9F;&#x80;&#xFFFE;&#x10FFFF;&#x110000;&#55296;&#65279;", "&copy2023 &AMP &ampx &lt3 &gt;&gt;",
            "&" + "a" * 40 + ";", "&ThisIsNotAnEntityButVeryLong;", "a&b c&d;e", "&nbsp&nbsp;&NewLine;&Tab;&semi;", "&a\tb&c\nd&e f",
            "&acE;&bne;&NotEqualTilde;", "&#00065;&#x00041", "&\u00e9t\u00e9;", "&quot&apos;&QUOT", "&#xFDD0;&#xFDEF;&#xFDCF;&#xFDF0;"]

TAGS = ["", "<b>x</b>", "<<b>>", "a < b > c", "<a href='x'>link</a> <", "<<<<>", "x<y", ">", "<>", "<b>\n</b>"]

DURATIONS = [0, 0.4, 1, 59.9, 60, 61, 3599, 3600, 3661.7, 86400 * 2 + 5, -5, -3600.5, 1e7]

TEMPLATES = ["", "{title}", ts.DEFAULT_TEMPLATE, "{title}\n{hashtags}\n{tags}\n🏷️ x\n  \n{studio_tag} {performer_tags}\n{date}  ",
             "\n\n  {hashtags}  \n\n", "line1\r\nline2\rline3\u2028line4\x0bline5\x85end", "a\x1cb\x1dc\x1ed\x0ce\u2029f", "  keep  \n\t{tag_tags}\t\n", "🏷️", "{tags}",
             "a {tags} b\nc", "  {title} - {filename}  "]

FIELDS = {"title": "A & B <Title>", "filename": "a&b.mp4", "studio": "Studio \"S\"", "performers": ["Ann", "Bo's"], "tags": ["t1", "t2"],
          "date": "2024-01-02", "duration": 3725.0, "height": 1080}

RENDER = [
    (ts.DEFAULT_TEMPLATE, FIELDS, 1024),
    ("", FIELDS, 1024),
    ("{title}\n🏢 {studio}\n{performers}\n{duration} {resolution}\n{unknown} {Title} {title2}\n{tags}\n{hashtags} only", FIELDS, 1024),
    ("{title}\n{studio}\n{date}", dict(FIELDS, studio="", date=""), 1024),
    ("{studio} {date}\nkept {nope}\n{studio}{hashtags}", dict(FIELDS, studio="", date=""), 1024),
    ("{resolution}", dict(FIELDS, height=2160), 1024), ("{resolution}", dict(FIELDS, height=0), 1024),
    ("{resolution}|{duration}", dict(FIELDS, height=-7, duration=-61), 1024),
    ("<b>{title}</b>", dict(FIELDS, title="x" * 50), 20),
    ("<b>{title}</b>", dict(FIELDS, title="x" * 19), 20), ("<b>{title}</b>", dict(FIELDS, title="x" * 20), 20),
    ("{title} &amp; &copy; {filename}", dict(FIELDS, title="é" * 30, filename="'\"<>&"), 25),
    ("{title}", dict(FIELDS, title="ab"), 0), ("{title}", dict(FIELDS, title="abc"), 1), ("{title}", dict(FIELDS, title="abc"), -2),
    ("{{title}} {title {title}} {ti tle} {tïtle}", FIELDS, 1024),
    ("{title}\n\n{studio}\n", dict(FIELDS, title="   "), 1024),
    ("&notit; {title}", dict(FIELDS, title="y" * 10), 12),
    ("{performers}\n{tags}", dict(FIELDS, performers=[], tags=[]), 1024),
    ("{title}", dict(FIELDS, title="\"quoted\" and 'single' & <more> text"), 12),
    ("{title}", dict(FIELDS, title="a&b<c"), 5), ("{title}", dict(FIELDS, title="a&b<c"), 4),
]

REMOTE = [
    ("", {}), ("{title}", {"title": "x"}), ("{title}", {"title": ""}), ("{TITLE}", {"title": "x"}), ("{studio}", {"studio": None}),
    ("{duration}", {"duration": 0}), ("{duration}", {"duration": 0.0}), ("{performers}", {"performers": []}), ("{hashtags}{studio_tag}", {}),
    ("{filename} {resolution}", {"filename": "a", "duration": 1.0, "height": 2, "resolution": "1x2"}), ("{date}", {"Date": "2024"}),
    ("{studio_name}", {"studio": "x"}), ("{t\u00eftle}", {"title": "x"}), ("{title_}", {"title": "x"}),
]


def pure() -> dict:
    return {
        "entities": {name: html.unescape("&" + name) for name in html.entities.html5},
        "unescape": [[s, html.unescape(s)] for s in UNESCAPE],
        "strip_tags": [[s, ts._strip_tags(s)] for s in TAGS],
        "durations": [[d, ts._fmt_duration(d)] for d in DURATIONS],
        "remove_hashtags": [[t, ts._remove_hashtag_placeholders(t)] for t in TEMPLATES],
        "sanitize": [[t, ts._sanitize_send_template(t)] for t in TEMPLATES],
        "render": [{"template": t, "fields": f, "limit": lim, "caption": ts.render_caption(t, f, lim)} for t, f, lim in RENDER],
        "remote": [{"template": t, "fields": [[k, v not in (None, "", [], ())] for k, v in f.items()],
                    "needs": local_first.caption_requires_remote_metadata(t, f)} for t, f in REMOTE],
    }


# ---------------------------------------------------------------------------------------------------------------------------------------
# Database cases
# ---------------------------------------------------------------------------------------------------------------------------------------

CH = "-1001000000001"

LIBRARY = [
    "INSERT INTO media(id,source_channel,source_message_id,filename,title,duration,height,site_name,release_date,upload_date,status) VALUES"
    "(1,'%s',10,'Movie One.mp4','  Proper Title  ',125.0,1080,' Site Name ','2023-05-06','2024-01-01T00:00:00+00:00','INDEXED'),"
    "(2,'%s',11,'',NULL,NULL,'720',NULL,NULL,'2024-02-03T04:05:06+00:00','INDEXED'),"
    "(3,'%s',12,'dir/Clip.Name.mkv','',0,0,'Only Site','',NULL,'INDEXED'),"
    "(4,'%s',13,'x.mp4','T',10,360,'',NULL,NULL,'INDEXED')" % ((CH,) * 4),
    "INSERT INTO performers(id,name) VALUES(1,'Ann'),(2,'Bo'),(3,' Cy'),(4,'Dee, Jr'),(5,'   ')",
    "INSERT INTO studios(id,name) VALUES(1,'Big Studio'),(2,'Other')",
    "INSERT INTO tags(id,name) VALUES(1,'tag1'),(2,'tag2')",
    "INSERT INTO video_performers(video_id,performer_id) VALUES(1,1),(1,2),(3,4),(3,5),(4,1)",
    "INSERT INTO local_video_performers(video_id,performer_id,created_at) VALUES(1,3,'t'),(1,1,'t'),(4,2,'t')",
    "INSERT INTO video_studios(video_id,studio_id) VALUES(1,1),(4,2)",
    "INSERT INTO video_tags(video_id,tag_id) VALUES(1,1),(1,2)",
    "INSERT INTO metadata_mapping_locks(video_id,field,locked,updated_at) VALUES(4,' Performer ',1,'t'),(4,'SITE',1,'t'),(4,'title',0,'t'),(3,'site',0,'t')",
]

MSG = {"file_name": "From Telegram.mp4", "duration": 42.5, "date": "2022-07-08T09:10:11+00:00"}

DB_CASES = [
    {"name": "settings on a new library", "steps": [{"op": "settings"}]},
    {"name": "the old automation template is taken over", "rows": [
        "INSERT INTO settings(key,value) VALUES('content_automation_caption_template','\"{title}\\n{tags}\\n#{hashtags}\"')"],
     "steps": [{"op": "settings"}, {"op": "settings"}]},
    {"name": "saving the target, the fixed flag and the template", "steps": [
        {"op": "save", "data": {"target": " -100123 ", "fixed": 1, "template": "  {title}\n🏷️ {tags}\n{studio}  "}},
        {"op": "save", "data": {"fixed": False, "template": ""}}, {"op": "save", "data": {"target": None, "template": "{hashtags}"}},
        {"op": "save", "data": {"cover_mode": "first"}}, {"op": "settings"}]},
    {"name": "a stored template that is all tags", "rows": [
        "INSERT INTO settings(key,value) VALUES('send_caption_template','\"{tags}\"'),('send_target_fixed','\"yes\"'),"
        "('send_target_channel','12345')"], "steps": [{"op": "settings"}]},
    {"name": "already sent", "steps": [
        {"op": "sent", "channel": CH, "message": 10, "target": "-1002"},
        {"op": "sql", "sql": "INSERT INTO sent_log(source_channel,message_id,target_channel,sent_at) VALUES('%s',10,'-1002','t')" % CH},
        {"op": "sent", "channel": CH, "message": 10, "target": "-1002"}, {"op": "sent", "channel": CH, "message": 10, "target": "-1003"}]},
    {"name": "caption fields", "rows": LIBRARY, "steps": [
        {"op": "fields", "channel": CH, "message": m, "msg": msg} for m in (10, 11, 12, 13, 99) for msg in (None, MSG)]
        + [{"op": "fields", "channel": CH, "message": 99, "msg": {"file_name": "", "duration": 0, "date": None}}]},
]


def template(base: Path, tables: list[str] = SCHEMA_TABLES) -> tuple[Path, list]:
    from telegram_archive.core.database import Database
    data = base / "data"
    config.SECRETS_PATH, config.METADATA_KEYS_PATH = data / "auth" / "credentials.json", data / "auth" / "provider_keys.json"
    config.PLAYER_CACHE_DIR, config.DATA_LOCATION_FILE = data / "cache", data / "data_location.txt"
    path = base / "template.db"
    d = Database(path)
    ts._ensure_tables(d)
    d.flush_event_buffer()
    timer = getattr(d, "_event_flush_timer", None)
    if timer is not None:
        timer.cancel()
    d._close_read_connections()
    d.conn.close()
    conn = sqlite3.connect(path)
    schema = [row[0] for row in conn.execute(
        "SELECT sql FROM sqlite_master WHERE sql IS NOT NULL AND type IN ('table','index') AND tbl_name IN (%s) ORDER BY type='index', name"
        % ",".join("?" * len(tables)), tables)]
    for table in tables:
        conn.execute(f"DELETE FROM {table}")
    conn.commit()
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    conn.close()
    return path, schema


def fields_json(v: dict) -> dict:
    out = {k: v[k] for k in ("title", "filename", "studio", "performers", "tags", "date", "duration", "height", "mapping_locks")}
    out["row"] = {k: v["row"][k] for k in ("id", "filename", "title")} if v["row"] else {}
    return out


def run_case(base: Path, tpl: Path, n: int, case: dict) -> dict:
    from telegram_archive.core.database import Database
    db_path = base / f"case{n}.db"
    shutil.copy(tpl, db_path)
    conn = sqlite3.connect(db_path)
    for sql in case.get("rows", []):
        conn.execute(sql)
    conn.commit()
    conn.close()
    d = Database(db_path)
    results = []
    for step in case["steps"]:
        op = step["op"]
        if op == "settings":
            answer = ts.settings(d)
        elif op == "save":
            answer = ts.save_settings(d, step["data"])
        elif op == "sent":
            answer = ts.already_sent(d, step["channel"], step["message"], step["target"])
        elif op == "sql":
            with d.lock:
                d.conn.execute(step["sql"])
                d.conn.commit()
            answer = None
        else:
            m = step["msg"]
            message = None
            if m is not None:
                date = datetime.fromisoformat(m["date"]) if m["date"] else None
                message = SimpleNamespace(file=SimpleNamespace(name=m["file_name"] or None, duration=m["duration"]), date=date)
            answer = fields_json(ts._video_fields(d, step["channel"], step["message"], message))
        if isinstance(answer, dict) and "placeholders" in answer:
            answer = dict(answer, placeholders=list(answer["placeholders"]))
        with d.lock:
            rows = [list(r) for r in d.conn.execute("SELECT key,value FROM settings WHERE key LIKE 'send_%' OR key LIKE 'content_automation_%' ORDER BY key")]
        results.append({"answer": answer, "settings": rows})
    d._close_read_connections()
    d.conn.close()
    return {**case, "results": results}


def build() -> str:
    base = Path(tempfile.mkdtemp(prefix="ax-send-caption-"))
    try:
        tpl, schema = template(base)
        cases = {"pure": pure(), "schema": schema, "db": [run_case(base, tpl, n, c) for n, c in enumerate(DB_CASES)]}
    finally:
        shutil.rmtree(base, ignore_errors=True)
    return json.dumps(cases, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_send_caption_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
