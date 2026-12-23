"""The repairs of older data (`Database.run_legacy_repairs`) run by Python and by the Rust tool (`ax-server tool db-legacy-repairs`) must
leave the same database, player cache and thumbnails.

    python tools/parity/check_legacy_repairs.py target/release/ax-server [case ...]

Each case writes the delivery history an older version left (verified transfers, Content Automation posts, raw channel ids, sources still
visible after a move) into a library Python made, with the preview frames and snapshot files it points at. The case is copied twice:
Python opens one copy (`Database()`) and runs the repairs; the Rust tool opens the other (`db-upgrade`) and runs them
(`db-legacy-repairs`), each with its own data folder. Everything `check_db_upgrade.py` compares is compared, and the thumbnails folder
too. The closing log line's timings are compared as `<s>`. A case the repairs change nothing in (beyond that line) fails as testing nothing.

Prints one line per case and exits 1 when any case differs.
"""
from __future__ import annotations

import json
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_db_upgrade as up  # noqa: E402
from check_db_upgrade import NOW, FRAME_DIRS, _asset, _media, _preview, _thumb, config  # noqa: E402

RECONCILE, PEERS = "archive_x_delivery_reconcile_v168", "archive_x_peer_identity_snapshots_v197"
FILES: dict = {}   # data/<path> -> bytes, written into each side's data folder
DATA = "<data>"    # in a case's rows: the side's data folder


def _done(con, *markers) -> None:
    for key in markers:
        con.execute("INSERT OR REPLACE INTO settings(key,value) VALUES(?,'1')", (key,))


def _transfer(con, src_ch, src_mid, dest_ch, dest_mid, thumb=0, status="VERIFIED", identity="", action="TRANSFER") -> None:
    con.execute("INSERT INTO transfer_locations(identity_key,source_channel,source_message_id,destination_channel,destination_message_id,"
                "destination_thumbnail_id,action,status,transferred_at) VALUES(?,?,?,?,?,?,?,?,?)",
                (identity, src_ch, src_mid, dest_ch, dest_mid, thumb or None, action, status, NOW))


def _delivery(con, src_ch, src_mid, dest_ch, dest_mid, kind="telegram_transfer", library_media_id=None, source_media_id=None) -> None:
    con.execute("INSERT INTO archive_x_deliveries(source_kind,source_channel,source_message_id,source_media_id,destination_channel,destination_video_message_id,"
                "identity_key,filename,action,status,verified_at,library_media_id,error,created_at,updated_at) "
                "VALUES(?,?,?,?,?,?,'','f.mp4','TRANSFER','VERIFIED',?,?,'',?,?)",
                (kind, src_ch, src_mid, source_media_id, dest_ch, dest_mid, NOW, library_media_id, NOW, NOW))


def _ready_source(con, media_id: int, channel: str, mid: int) -> None:
    """A source the Library would show: 36 frames on disk, its preview and snapshot rows, its representative asset."""
    con.execute("UPDATE resource_state SET catalogue_state='COMPLETE',metadata_state='COMPLETE',entity_state='COMPLETE',snapshot_state='READY',"
                "provider_state='COMPLETE',last_reason='OLD' WHERE media_id=?", (media_id,))
    folder = f"{DATA}/cache/player_cache/preview_frames/{int(channel)}/{mid}_v7.frames"
    con.execute("INSERT OR REPLACE INTO timeline_preview_cache(source_channel,video_message_id,path,frames_path,status,frame_count,version,updated_at) "
                "VALUES(?,?,?,?,?,?,?,?)", (channel, mid, folder + "/frame_03.jpg", folder, "READY", 36, 7, NOW))
    FRAME_DIRS[f"{int(channel)}/{mid}_v7.frames"] = "ready"


# ---------------------------------------------------------------------------------------------------------------------------------------
# Cases
# ---------------------------------------------------------------------------------------------------------------------------------------

CASES: list = []


def _case(fn):
    CASES.append((fn.__name__.removeprefix("case_"), (fn.__doc__ or "").strip().splitlines()[0], fn))
    return fn


@_case
def case_done(con):
    """Both markers set and nothing to repair: only the registry pass and the closing line."""
    _done(con, RECONCILE, PEERS)


@_case
def case_fresh(con):
    """No delivery history yet: the two reconciles find nothing and set their markers."""


@_case
def case_transfer(con):
    """A verified transfer with no Library row: the destination copies the source's row, links, snapshot, frames and state; the source is hidden."""
    _ready_source(con, 1, "-1001001", 101)
    con.execute("UPDATE media SET oshash='hash1', fps=29.97, codec='h264', caption='first', title='A proper title' WHERE id=1")
    _transfer(con, "-1001001", 101, "-1001002", 500, thumb=501, identity="hash1")
    # no source message id: the source is found by its hash and gives its own
    con.execute("UPDATE media SET oshash='hash2' WHERE id=2")
    _transfer(con, "-1001001", 0, "-1001002", 502, identity="hash2")
    con.execute("UPDATE telegram_document_registry SET document_id='doc-101' WHERE registry_key='legacy:-1001001:101'")


@_case
def case_transfer_raw_destination(con):
    """A transfer recorded under the destination's raw id lands under the channel's -100 id; one to an unknown raw id stays raw."""
    _ready_source(con, 2, "-1001001", 102)
    _transfer(con, "-1001001", 102, "1002", 510)
    _transfer(con, "-1001001", 103, "7777", 511)


@_case
def case_existing_destination(con):
    """A destination row exists: its empty cells are filled, a deleted one comes back, its own values are kept."""
    _ready_source(con, 1, "-1001001", 101)
    _media(con, 20, "-1001002", 520, filename="", title="", size=0, duration=0, width=0, height=0, status="SOURCE_DELETED", codec="vp9")
    _transfer(con, "-1001001", 101, "-1001002", 520, thumb=521)
    _media(con, 21, "-1001002", 530, filename="Mine.mp4", title="Mine", caption="kept")
    _transfer(con, "", 0, "-1001002", 530)


@_case
def case_already_published(con):
    """A delivery already recorded and in the Library: frames copied if missing, nothing else; one not yet in the Library is recorded again."""
    _ready_source(con, 1, "-1001001", 101)
    _ready_source(con, 4, "-1001002", 104)
    _thumb(con, "-1001002", 104)
    _asset(con, 4, "-1001002:104")
    _transfer(con, "-1001001", 101, "-1001002", 104)
    _delivery(con, "-1001001", 101, "-1001002", 104, library_media_id=4)
    _transfer(con, "-1001001", 102, "-1001002", 115)
    _media(con, 22, "-1001002", 115)
    _delivery(con, "-1001001", 102, "-1001002", 115, library_media_id=22)
    _transfer(con, "-1001001", 199, "-1001002", 116)    # the source is gone: the delivery keeps the source id it had
    _media(con, 27, "-1001002", 116)
    _delivery(con, "-1001001", 199, "-1001002", 116, library_media_id=27, source_media_id=3)


@_case
def case_snapshot_from_file(con):
    """The source has no cached snapshot but its asset file exists: the file is copied as the destination's (png and jpeg)."""
    con.execute("DELETE FROM thumbnail_cache WHERE source_channel='-1001001' AND video_message_id=102")
    con.execute("UPDATE asset_registry SET path=?, size_bytes=4 WHERE media_id=2", (f"{DATA}/old_assets/rep2.PNG",))
    FILES["old_assets/rep2.PNG"] = b"\x89PNG fake snapshot"
    _transfer(con, "-1001001", 102, "-1001002", 540)
    _media(con, 23, "-1001001", 140)
    _asset(con, 23, "-1001001:140", path=f"{DATA}/old_assets/missing.jpg")
    _transfer(con, "-1001001", 140, "-1001002", 541)
    _media(con, 28, "-1001001", 141)     # an empty snapshot file: its path is kept, with the size the asset row gives
    _asset(con, 28, "-1001001:141", path=f"{DATA}/old_assets/empty.jpg")
    con.execute("UPDATE asset_registry SET size_bytes=77 WHERE media_id=28")
    FILES["old_assets/empty.jpg"] = b""
    _transfer(con, "-1001001", 141, "-1001002", 542)


@_case
def case_local_snapshot_frames(con):
    """Frames found through the local upload's snapshot row (by its hash), and through a preview row with a moved folder."""
    con.execute("UPDATE media SET oshash='abcd' WHERE id=3")
    folder = f"{DATA}/local_frames/abcd.frames"
    con.execute("INSERT INTO local_playback_snapshots(canonical_path,source_oshash,snapshot_path,frames_path,updated_at) VALUES(?,?,?,?,?)",
                ("/videos/x.mp4", "ABCD", "/s.jpg", folder, NOW))
    FILES.update({f"local_frames/abcd.frames/frame_{i:02d}.jpg": up._frame("local", i) for i in range(1, 37)})
    _transfer(con, "-1001001", 103, "-1001002", 550, identity="ABCD ")
    con.execute("UPDATE timeline_preview_cache SET frames_path=? WHERE source_channel='-1001001' AND video_message_id=102",
                (f"{DATA}/moved/102.frames",))
    FRAME_DIRS["../../../moved/102.frames"] = "ready"
    _transfer(con, "-1001001", 102, "-1001002", 551)


@_case
def case_replace_target_frames(con):
    """A partial frame folder and a stale build folder at the destination are replaced by the source's frames."""
    _ready_source(con, 1, "-1001001", 101)
    FRAME_DIRS["-1001002/560_v7.frames"] = "partial"
    FRAME_DIRS["-1001002/560_v7.frames.building"] = "same"
    FRAME_DIRS["-1001002/561_v7.frames"] = "ready"
    _transfer(con, "-1001001", 101, "-1001002", 560)
    _transfer(con, "-1001001", 102, "-1001002", 561)
    FRAME_DIRS["-1001001/103_v7.frames"] = "ready"     # the source's own folder, with no preview row pointing at it
    _transfer(con, "-1001001", 103, "-1001002", 562)


@_case
def case_automation(con):
    """Content Automation posts from their own ledger: found by hash, by name only, or not at all; one also in the transfer ledger."""
    con.execute("UPDATE media SET oshash='ca1' WHERE id=5")
    rows = [("-1001002", 600, "item-1", "ca1", "Clip one.mp4"), ("-1001002", 601, "item-2", "", "Clip two.mkv"), ("-1001002", 602, "item-3", "", None),
            ("-1001002", 603, "item-4", "", "dup.mp4")]
    for dest, mid, item, oshash, name in rows:
        con.execute("INSERT INTO automation_delivery_fingerprints(destination_channel,destination_video_id,item_key,raw_oshash,original_filename,created_at) "
                    "VALUES(?,?,?,?,?,?)", (dest, mid, item, oshash, name, f"2026-01-0{mid - 599}T00:00:00+00:00"))
    con.execute("INSERT INTO automation_items(item_key,source_url,title,retry_count,status,destination_channel,destination_video_id,destination_thumbnail_id,"
                "raw_oshash,created_at,updated_at) VALUES('item-2','u','t',0,'DONE','-1001002',601,77,'ca2',?,?)", (NOW, NOW))
    _transfer(con, "content_automation", 5, "-1001002", 603)
    # a transfer with no known source: its name and hash come from the automation ledger's row for the same post
    con.execute("INSERT INTO automation_delivery_fingerprints(destination_channel,destination_video_id,item_key,raw_oshash,original_filename,created_at) "
                "VALUES('-1001002',604,'item-5','fp4','From fp.mp4',?)", (NOW,))
    _transfer(con, "-1001001", 198, "-1001002", 604)


@_case
def case_uncatalogued(con):
    """A delivery to a staging name the catalogue never shows: counted as an error, logged, and the marker is not set."""
    _transfer(con, "-1001001", 101, "staging", 700)
    _transfer(con, "-1001001", 102, "-1001002", 701)


@_case
def case_peer_repair(con):
    """Reconciled before, peer repair not yet: videos under a raw id move, then the reconcile runs again for what moved."""
    _done(con, RECONCILE)
    con.execute("UPDATE media SET source_channel='1002' WHERE id=5")
    _media(con, 24, "1002", 104, filename="dup.mp4")
    _transfer(con, "-1001001", 101, "1002", 800)
    # a group's duplicate under its raw id: the opening marks it deleted but leaves it there, so the repair counts it again
    con.execute("INSERT INTO channels(telegram_id,title,content_rating,holds,updated_at) VALUES('-5005','Group','nsfw','both',?)", (NOW,))
    _media(con, 25, "5005", 900)
    _media(con, 26, "-5005", 900)


@_case
def case_transfer_sources(con):
    """Both markers set: sources of verified transfers are hidden, their locations retired, clean-ups queued, ready destinations marked prepared."""
    _done(con, RECONCILE, PEERS)
    # 101 -> 104: the source is visible, its location has a document: hidden, retired, clean-up queued; 104 is ready: prepared
    _ready_source(con, 4, "-1001002", 104)
    _thumb(con, "-1001002", 104)
    _asset(con, 4, "-1001002:104")
    con.execute("UPDATE media SET oshash='h4', video_phash='p4' WHERE id=4")
    con.execute("UPDATE telegram_document_registry SET document_id='doc-101' WHERE registry_key='legacy:-1001001:101'")
    _delivery(con, "-1001001", 101, "-1001002", 104)
    # 102 -> 105: the source was deleted on Telegram already; its clean-up is marked done
    con.execute("UPDATE telegram_document_locations SET location_state='MOVED_BY_ARCHIVE_X' WHERE channel_id='-1001001' AND message_id=102")
    con.execute("INSERT INTO telegram_move_cleanup(source_channel,source_message_id,destination_channel,destination_message_id,document_id,retry_count,"
                "last_error,next_attempt_at,status,created_at,updated_at) VALUES('-1001001',102,'-1001002',105,'d',2,'boom','2026-01-02','PENDING',?,?)", (NOW, NOW))
    _delivery(con, "-1001001", 102, "-1001002", 105)
    _delivery(con, " -1001001 ", 102, "-1001002", 109)     # Python strips the ids, so this one's delivery is not found
    # 103 -> 106: settled before (hidden, retired, clean-up queued): left as it is
    con.execute("UPDATE media SET status='SOURCE_DELETED' WHERE id=3")
    con.execute("UPDATE telegram_document_locations SET location_state='MOVED_PENDING_DELETE' WHERE channel_id='-1001001' AND message_id=103")
    con.execute("UPDATE telegram_document_registry SET document_id='doc-103' WHERE registry_key='legacy:-1001001:103'")
    con.execute("INSERT INTO telegram_move_cleanup(source_channel,source_message_id,destination_channel,destination_message_id,document_id,retry_count,"
                "last_error,next_attempt_at,status,created_at,updated_at) VALUES('-1001001',103,'-1001002',106,'d3',1,'','2026-01-02','PENDING',?,?)", (NOW, NOW))
    _delivery(con, "-1001001", 103, "-1001002", 106)
    # 105 -> 104 again, and kinds the repair skips: not a transfer, the same message, an unverified one
    _delivery(con, "-1001002", 105, "-1001002", 107, kind="local_upload")
    _delivery(con, "-1001002", 108, "-1001002", 108)


@_case
def case_already_prepared(con):
    """A ready destination whose registry row is prepared with the same hashes is left alone; one with other hashes is updated."""
    _done(con, RECONCILE, PEERS)
    for mid, media_id in ((104, 4), (105, 5)):
        _ready_source(con, media_id, "-1001002", mid)
        _thumb(con, "-1001002", mid)
        _asset(con, media_id, f"-1001002:{mid}")
        con.execute("UPDATE media SET oshash=? WHERE id=?", (f"h{media_id}", media_id))
        con.execute("UPDATE telegram_document_registry SET prepared_state='PREPARED',prepared_json='{\"a\":1}',oshash=?,prepared_at=? WHERE registry_key=?",
                    ("h4" if mid == 104 else "old", NOW, f"legacy:-1001002:{mid}"))
    _delivery(con, "-1001001", 101, "-1001002", 104)
    _delivery(con, "-1001001", 102, "-1001002", 105)
    # their sources were retired before, so the only change (and the only count in the log line) is the prepared mark
    con.execute("UPDATE media SET status='SOURCE_DELETED' WHERE id IN (1,2)")
    for mid, dest in ((101, 104), (102, 105)):
        con.execute("UPDATE telegram_document_locations SET location_state='MOVED_PENDING_DELETE' WHERE channel_id='-1001001' AND message_id=?", (mid,))
        con.execute("INSERT INTO telegram_move_cleanup(source_channel,source_message_id,destination_channel,destination_message_id,document_id,retry_count,"
                    "last_error,next_attempt_at,status,created_at,updated_at) VALUES('-1001001',?,'-1001002',?,'d',0,'','2026-01-02','PENDING',?,?)",
                    (mid, dest, NOW, NOW))


# ---------------------------------------------------------------------------------------------------------------------------------------
# Running and comparing
# ---------------------------------------------------------------------------------------------------------------------------------------

def _thumbs(data: Path) -> Path:
    return data / "assets" / "thumbnails" / "playback"


def _use(data: Path) -> None:
    up._use(data)
    config.THUMBNAIL_DIR = _thumbs(data)


def _prepare(db: Path, data: Path) -> None:
    up._prepare(data)
    for rel, blob in FILES.items():
        target = data / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(blob)
    con = sqlite3.connect(db)
    for table, col in (("asset_registry", "path"), ("timeline_preview_cache", "path"), ("timeline_preview_cache", "frames_path"),
                       ("local_playback_snapshots", "frames_path")):
        con.execute(f"UPDATE {table} SET {col}=replace({col},?,?) WHERE {col} LIKE ?", (DATA, str(data), DATA + "%"))
    con.commit()
    con.close()


def run_python(db: Path, data: Path, repairs: bool = True) -> str | None:
    from telegram_archive.core.database import Database
    _use(data)
    try:
        d = Database(db)
        if repairs:
            d.run_legacy_repairs()
        d.flush_event_buffer()
        timer = getattr(d, "_event_flush_timer", None)
        if timer is not None:
            timer.cancel()
        d._close_read_connections()
        d.conn.close()
    except Exception as exc:  # noqa: BLE001 - reported as the case's result
        return f"{type(exc).__name__}: {exc}"
    return None


def run_rust(exe: str, db: Path, data: Path) -> dict:
    p = up._paths(data)
    request = {"db": str(db), "key_dir": str(p["key_dir"]), "encrypted_user_files": [str(p["secrets"]), str(p["provider_keys"])],
               "secrets_path": str(p["secrets"]), "metadata_keys_path": str(p["provider_keys"]), "player_cache_dir": str(p["player_cache"]),
               "thumbnail_dir": str(_thumbs(data))}
    for tool in ("db-upgrade", "db-legacy-repairs"):
        proc = subprocess.run([exe, "tool", tool], input=json.dumps(request).encode(), capture_output=True, timeout=300)
        lines = [ln for ln in proc.stdout.decode("utf-8", "replace").splitlines() if ln.startswith("{")]
        answer = json.loads(lines[-1]) if lines else {"ok": False, "error": proc.stderr.decode("utf-8", "replace")[-400:], "kind": "crash"}
        if not answer.get("ok"):
            return {**answer, "error": f"{tool}: {answer.get('error')}"}
    return {"ok": True}


TIMES = re.compile(r"(Repairs of older data finished in )\S+ s \((.*)\)")
FINISHED = "Repairs of older data finished in <s>"


def _times(message):
    if not isinstance(message, str):
        return message
    return TIMES.sub(lambda m: m.group(1) + "<s> s (" + re.sub(r"(\w+) [0-9.e-]+s", r"\1 <s>", m.group(2)) + ")", message)


def snapshot(db: Path, data: Path, since: str) -> dict:
    out = up.snapshot(db, data, since)
    out["rows"]["events"] = [tuple(_times(v) for v in r) for r in out["rows"].get("events", [])]
    root = data / "assets"
    out["player_cache"] = [out["player_cache"], up._tree(root), sorted(p.relative_to(data).as_posix() for p in data.rglob("*") if ".ax-upgrade-removed-" in p.name)]
    return out


def _without_closing_line(snap: dict) -> dict:
    rows = dict(snap["rows"])
    rows["events"] = [r for r in rows.get("events", []) if not any(isinstance(v, str) and v.startswith(FINISHED) for v in r)]
    return {**snap, "rows": rows}


def main(argv: list[str]) -> int:
    if not argv:
        print(__doc__)
        return 2
    exe, wanted = str(Path(argv[0]).resolve()), set(argv[1:])
    base = Path(tempfile.mkdtemp(prefix="ax-repairs-"))
    from telegram_archive.core.database import Database
    _use(base / "fresh-data")
    template = base / "fresh.db"
    d = Database(template)
    with d.lock:
        up.base_rows(d.conn)
        d.conn.commit()
    d._close_read_connections()
    d.conn.close()
    # the registry rows the opening makes for the library's videos (the cases point their Telegram documents at them)
    d = Database(template)
    d._close_read_connections()
    d.conn.close()
    failed = 0
    for name, what, fn in CASES:
        if wanted and name not in wanted:
            continue
        FRAME_DIRS.clear()
        FILES.clear()
        up.PROVIDER_KEYS.clear()
        up.SECRETS.clear()
        case = base / name
        case.mkdir()
        aged = case / "aged.db"
        shutil.copy(template, aged)
        con = sqlite3.connect(aged)
        fn(con)
        con.commit()
        con.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        con.close()
        for side in ("python", "rust", "opened"):
            (case / side).mkdir()
            shutil.copy(aged, case / side / "archive.db")
            _prepare(case / side / "archive.db", case / side / "data")
        since = datetime.now(timezone.utc).isoformat(timespec="seconds")
        py_error = run_python(case / "python" / "archive.db", case / "python" / "data")
        answer = run_rust(exe, case / "rust" / "archive.db", case / "rust" / "data")
        problems = []
        if py_error:
            problems.append(f"python failed: {py_error}")
        if not answer.get("ok"):
            problems.append(f"rust failed ({answer.get('kind')}): {answer.get('error')}")
        if not problems:
            python = snapshot(case / "python" / "archive.db", case / "python" / "data", since)
            problems = up.diff(python, snapshot(case / "rust" / "archive.db", case / "rust" / "data", since))
            if not problems and name != "done":
                # the repairs must do something in the case, or it tests nothing
                run_python(case / "opened" / "archive.db", case / "opened" / "data", repairs=False)
                opened = snapshot(case / "opened" / "archive.db", case / "opened" / "data", since)
                python["player_cache"][2] = opened["player_cache"][2] = []
                if not up.diff(*(_without_closing_line(x) for x in (opened, python))):
                    problems.append("the repairs changed nothing: the case does not age what it says")
        print(f"{'ok  ' if not problems else 'FAIL'} {name}: {what}")
        for p in problems[:8]:
            print("     " + p)
        failed += bool(problems)
    if not failed:
        shutil.rmtree(base, ignore_errors=True)
    else:
        print(f"the databases are kept in {base}")
    print(f"{failed} of {len([c for c in CASES if not wanted or c[0] in wanted])} cases differ")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
