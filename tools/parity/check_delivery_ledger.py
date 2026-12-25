"""The delivery ledger's live writes (`engines/delivery_ledger.py`: `record_verified_delivery`, `mark_verified_transfer_source_hidden`)
made by Python and by the Rust tool (`ax-server tool db-deliveries`) must leave the same database, player cache and thumbnails, and
answer the same.

    python tools/parity/check_delivery_ledger.py target/release/ax-server [case ...]

Each case starts from the library `check_legacy_repairs.py` makes (with its frames and files), both repair markers set, and lists the
calls a sender or uploader makes once Telegram has verified a post: a local upload with its file and the frames already made for it,
a transfer with the facts probed, a destination row that exists, the retiring of a transfer's source, and the refusals. The case is
copied twice: Python opens one copy (`Database()`) and makes the calls; the Rust tool opens the other (`db-upgrade`) and makes them
(`db-deliveries`). Everything `check_legacy_repairs.py` compares is compared, with each call's answer. A case whose calls change nothing
fails as testing nothing.

Prints one line per case and exits 1 when any case differs.
"""
from __future__ import annotations

import json
import shutil
import sqlite3
import subprocess
import sys
import tempfile
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_legacy_repairs as lr  # noqa: E402
from check_legacy_repairs import DATA, FILES, PEERS, RECONCILE, _delivery, _done, _ready_source, up  # noqa: E402
from check_db_upgrade import FRAME_DIRS, NOW, _media, _thumb, _asset, config  # noqa: E402

LOCAL_FRAMES: list = []   # data/<path> of local videos whose 36 frames Archive X already made (under THUMBNAIL_DIR/local/<key>)
CASES: list = []


def _case(fn):
    CASES.append((fn.__name__.removeprefix("case_"), (fn.__doc__ or "").strip().splitlines()[0], fn))
    return fn


def record(**kw) -> dict:
    return {"op": "record", **kw}


def hide(**kw) -> dict:
    return {"op": "hide", **kw}


@_case
def case_local_upload(con):
    """A local upload: its name and size from the file, its frames from Archive X's own copy; recorded twice, once."""
    _done(con, RECONCILE, PEERS)
    FILES["videos/My Clip.mp4"] = b"x" * 4321
    LOCAL_FRAMES.append("videos/My Clip.mp4")
    common = dict(destination_channel="-1001002", destination_video_message_id=900, destination_thumbnail_message_id=901,
                  source_channel="local", file_path=f"{DATA}/videos/My Clip.mp4", duration=12.5, width=1920, height=1080, fps=30.0,
                  bitrate=2_000_000, codec="h264", audio_codec="aac", caption="Uploaded", identity_key=" AbC123 ")
    return [record(**common), record(**common, filename="Other.mp4")]


@_case
def case_local_without_file(con):
    """The file is gone or never was: a given name is kept (stripped), the size stays 0, no frames; an empty name gets Telegram's."""
    _done(con, RECONCILE, PEERS)
    return [record(destination_channel="-1001002", destination_video_message_id=910, source_channel="upload_local",
                   file_path=f"{DATA}/videos/gone.mkv", filename="  Named.mkv  ", height=480),
            record(destination_channel="-1001002", destination_video_message_id=911, source_channel="", height=2160, width=3840),
            record(destination_channel="-1001002", destination_video_message_id=912, source_channel="local_files", height=1440,
                   file_path="", filename="", caption="c", action="UPLOAD")]


@_case
def case_transfer(con):
    """A transfer: the source's row, links, snapshot and frames copied, the probed facts kept; then the source is retired."""
    _done(con, RECONCILE, PEERS)
    _ready_source(con, 1, "-1001001", 101)
    con.execute("UPDATE media SET oshash='hash1', fps=29.97, codec='h264', caption='first', title='A proper title', width=640 WHERE id=1")
    con.execute("UPDATE telegram_document_registry SET document_id='doc-101' WHERE registry_key='legacy:-1001001:101'")
    return [record(destination_channel="-1001002", destination_video_message_id=950, destination_thumbnail_message_id=951,
                   source_channel="-1001001", source_message_id=101, width=1280, height=720, duration=33.0),
            hide(source_channel="-1001001", source_message_id=101, destination_channel="-1001002", destination_message_id=950),
            hide(source_channel="-1001001", source_message_id=101, destination_channel="-1001002", destination_message_id=950)]


@_case
def case_source_found_by_id_or_hash(con):
    """The source found by its Library id, then by its hash alone (giving its own message id), under a raw destination id."""
    _done(con, RECONCILE, PEERS)
    con.execute("UPDATE media SET oshash='hash2' WHERE id=2")
    return [record(destination_channel="-1001002", destination_video_message_id=960, source_channel="-1001001", source_media_id=3),
            record(destination_channel="1002", destination_video_message_id=961, source_channel="-1001001", identity_key="hash2"),
            record(destination_channel="7777", destination_video_message_id=962, source_channel="content_automation", action="POST")]


@_case
def case_existing_destination(con):
    """A destination row exists: its empty cells take the given facts, its own values are kept, a deleted one comes back."""
    _done(con, RECONCILE, PEERS)
    _media(con, 20, "-1001002", 970, filename="", title="", size=0, duration=0, width=0, height=1080, status="SOURCE_DELETED", codec="vp9",
           caption="old caption")
    _media(con, 21, "-1001002", 971, filename="Mine.mp4", title="Mine", caption="kept")
    return [record(destination_channel="-1001002", destination_video_message_id=970, destination_thumbnail_message_id=972, width=640, height=360,
                   codec="h264", file_size=99, duration=7.5, fps=24.0, bitrate=5, audio_codec="opus"),
            record(destination_channel="-1001002", destination_video_message_id=971, caption="new caption", source_channel="-1001001",
                   source_message_id=104)]


@_case
def case_retire_sources(con):
    """Retiring sources: deleted on Telegram already (the clean-up is done), queued for deletion, settled, and the refusals."""
    _done(con, RECONCILE, PEERS)
    con.execute("UPDATE telegram_document_registry SET document_id='doc-102' WHERE registry_key='legacy:-1001001:102'")
    con.execute("INSERT INTO telegram_move_cleanup(source_channel,source_message_id,destination_channel,destination_message_id,document_id,retry_count,"
                "last_error,next_attempt_at,status,created_at,updated_at) VALUES('-1001001',103,'-1001002',981,'d',2,'boom','2026-01-02','PENDING',?,?)",
                (NOW, NOW))
    for mid, dest in ((102, 980), (103, 981)):
        _delivery(con, "-1001001", mid, "-1001002", dest)
    return [hide(source_channel=" -1001001 ", source_message_id=102, destination_channel="-1001002", destination_message_id=980),
            hide(source_channel="-1001001", source_message_id=103, destination_channel="-1001002", destination_message_id=981, source_deleted=True),
            hide(source_channel="-1001001", source_message_id=104, destination_channel="-1001002", destination_message_id=982),
            hide(source_channel="-1001002", source_message_id=980, destination_channel="-1001002", destination_message_id=980),
            hide(source_channel="", source_message_id=102, destination_channel="-1001002", destination_message_id=980),
            hide(source_channel="-1001001", source_message_id=0, destination_channel="-1001002", destination_message_id=980)]


@_case
def case_refused(con):
    """No destination channel or video message: Python's ValueError, and nothing is written but the schema it ensures first."""
    _done(con, RECONCILE, PEERS)
    con.execute("DELETE FROM resource_state WHERE media_id=5")    # the full sweep of the resource tables gives it back
    return [record(destination_channel="", destination_video_message_id=5), record(destination_channel="  ", destination_video_message_id=5),
            record(destination_channel="-1001002", destination_video_message_id=0),
            record(destination_channel="-1001002", destination_video_message_id=990, source_channel="-1001001", source_message_id=105)]


# ---------------------------------------------------------------------------------------------------------------------------------------
# Running and comparing
# ---------------------------------------------------------------------------------------------------------------------------------------

def _local_key(data: Path, rel: str) -> str:
    from telegram_archive.engines.thumbnail_cache import local_playback_snapshot_frames_path
    lr._use(data)
    return local_playback_snapshot_frames_path(data / rel).parent.name


def _prepare(db: Path, data: Path) -> None:
    lr._prepare(db, data)
    for rel in LOCAL_FRAMES:
        folder = lr._thumbs(data) / "local" / _local_key(data, rel) / "frames"
        folder.mkdir(parents=True)
        for i in range(1, 37):
            (folder / f"frame_{i:02d}.jpg").write_bytes(up._frame("local-" + rel, i))


def _side(calls: list, data: Path) -> list:
    out = []
    for c in calls:
        c = {k: (v.replace(DATA, str(data)) if isinstance(v, str) else v) for k, v in c.items()}
        out.append(c)
    return out


def run_python(db: Path, data: Path, calls: list) -> tuple[list, str | None]:
    from telegram_archive.core.database import Database
    from telegram_archive.engines import delivery_ledger as dl
    lr._use(data)
    answers = []
    try:
        d = Database(db)
        for c in _side(calls, data):
            op = c.pop("op")
            fn = dl.record_verified_delivery if op == "record" else dl.mark_verified_transfer_source_hidden
            try:
                answers.append(fn(d, **c))
            except (ValueError, RuntimeError) as exc:
                if d.conn.in_transaction:
                    d.conn.rollback()
                answers.append({"error": f"{type(exc).__name__}: {exc}"})
        d.flush_event_buffer()
        timer = getattr(d, "_event_flush_timer", None)
        if timer is not None:
            timer.cancel()
        d._close_read_connections()
        d.conn.close()
    except Exception as exc:  # noqa: BLE001 - reported as the case's result
        return answers, f"{type(exc).__name__}: {exc}"
    return answers, None


def run_rust(exe: str, db: Path, data: Path, calls: list) -> dict:
    p = up._paths(data)
    request = {"db": str(db), "key_dir": str(p["key_dir"]), "encrypted_user_files": [str(p["secrets"]), str(p["provider_keys"])],
               "secrets_path": str(p["secrets"]), "metadata_keys_path": str(p["provider_keys"]), "player_cache_dir": str(p["player_cache"]),
               "thumbnail_dir": str(lr._thumbs(data))}
    answer = {}
    for tool, extra in (("db-upgrade", {}), ("db-deliveries", {"calls": _side(calls, data)})):
        proc = subprocess.run([exe, "tool", tool], input=json.dumps({**request, **extra}).encode(), capture_output=True, timeout=300)
        lines = [ln for ln in proc.stdout.decode("utf-8", "replace").splitlines() if ln.startswith("{")]
        answer = json.loads(lines[-1]) if lines else {"ok": False, "error": proc.stderr.decode("utf-8", "replace")[-400:], "kind": "crash"}
        if not answer.get("ok"):
            return {**answer, "error": f"{tool}: {answer.get('error')}"}
    return answer


def snapshot(db: Path, data: Path, since: str) -> dict:
    snap = lr.snapshot(db, data, since)
    keys = {_local_key(data, rel): f"<local {rel}>" for rel in LOCAL_FRAMES}
    tree = []
    for path, digest in snap["player_cache"][1]:
        for key, name in keys.items():
            path = path.replace(key, name)
        tree.append((path, digest))
    snap["player_cache"][1] = sorted(tree)
    return snap


def _answers(answers: list, data: Path) -> list:
    return json.loads(json.dumps(answers).replace(json.dumps(str(data))[1:-1], "<data>"))


def main(argv: list[str]) -> int:
    if not argv:
        print(__doc__)
        return 2
    exe, wanted = str(Path(argv[0]).resolve()), set(argv[1:])
    base = Path(tempfile.mkdtemp(prefix="ax-deliveries-"))
    from telegram_archive.core.database import Database
    lr._use(base / "fresh-data")
    template = base / "fresh.db"
    d = Database(template)
    with d.lock:
        up.base_rows(d.conn)
        d.conn.commit()
    d._close_read_connections()
    d.conn.close()
    d = Database(template)
    d._close_read_connections()
    d.conn.close()
    failed = 0
    for name, what, fn in CASES:
        if wanted and name not in wanted:
            continue
        FRAME_DIRS.clear()
        FILES.clear()
        LOCAL_FRAMES.clear()
        up.PROVIDER_KEYS.clear()
        up.SECRETS.clear()
        case = base / name
        case.mkdir()
        aged = case / "aged.db"
        shutil.copy(template, aged)
        con = sqlite3.connect(aged)
        calls = fn(con)
        con.commit()
        con.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        con.close()
        for side in ("python", "rust", "opened"):
            (case / side).mkdir()
            shutil.copy(aged, case / side / "archive.db")
            _prepare(case / side / "archive.db", case / side / "data")
        since = datetime.now(timezone.utc).isoformat(timespec="seconds")
        py_answers, py_error = run_python(case / "python" / "archive.db", case / "python" / "data", calls)
        answer = run_rust(exe, case / "rust" / "archive.db", case / "rust" / "data", calls)
        problems = []
        if py_error:
            problems.append(f"python failed: {py_error}")
        if not answer.get("ok"):
            problems.append(f"rust failed ({answer.get('kind')}): {answer.get('error')}")
        if not problems:
            py_answers = _answers(py_answers, case / "python" / "data")
            rust_answers = _answers(answer["result"], case / "rust" / "data")
            for i, (a, b) in enumerate(zip(py_answers, rust_answers)):
                if a != b:
                    problems.append(f"call {i + 1} answered {b}, Python {a}")
            if len(py_answers) != len(rust_answers):
                problems.append(f"{len(rust_answers)} answers, Python {len(py_answers)}")
            python = snapshot(case / "python" / "archive.db", case / "python" / "data", since)
            problems += up.diff(python, snapshot(case / "rust" / "archive.db", case / "rust" / "data", since))
            if not problems:
                run_python(case / "opened" / "archive.db", case / "opened" / "data", [])
                opened = snapshot(case / "opened" / "archive.db", case / "opened" / "data", since)
                if not up.diff(opened, python):
                    problems.append("the calls changed nothing: the case tests nothing")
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
