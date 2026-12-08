"""Backups through the Rust tool (`ax-server tool backup`), as the desktop app runs them.

    python tools/parity/check_backup_tool.py target/release/ax-server [--local-key]

Makes a data folder (a database, a sealed credentials file, a 3 MiB file so the encryption crosses its 1 MiB blocks), then runs Python's
`create_backup`, `inspect_backup`, `list_backups` and `stage_restore` with ARCHIVE_X_RUST_TOOL set, for a plain and an encrypted backup, and
checks that the Rust tool did the work (no fallback event), that Python's own code reads what it made, and that a wrong password is the
same refusal. Then a broken tool must fall back to Python with a warning event.

`--local-key` uses the per-user key file instead of ARCHIVE_X_ENCRYPTION_KEY: on Windows that key is DPAPI-wrapped by Python, which is the
part of the Rust vault that has not been run elsewhere.
Prints one JSON line with what happened; exit code 0 when every check passed.
"""
import hashlib
import json
import os
import sqlite3
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))


def main(exe: str, local_key: bool) -> int:
    base = Path(tempfile.mkdtemp(prefix="axbk-tool-"))
    data, repo = base / "data", base / "repo"
    data.mkdir()
    os.environ["ARCHIVE_X_DATA_DIR"] = str(data)
    if local_key:
        os.environ.pop("ARCHIVE_X_ENCRYPTION_KEY", None)
        os.environ.pop("SESSION_SECRET", None)
        # keep the per-user key away from the real profile
        os.environ["LOCALAPPDATA"] = str(base / "localappdata")
        os.environ["XDG_CONFIG_HOME"] = str(base / "xdg")
    else:
        os.environ["ARCHIVE_X_ENCRYPTION_KEY"] = "k" * 40
    os.environ["ARCHIVE_X_RUST_TOOL"] = str(Path(exe).resolve())
    from telegram_archive import config
    from telegram_archive.core import encrypted_files
    from telegram_archive.core.backup import manager as bm

    events = []
    import telegram_archive.core.diagnostics as diag
    real_record = diag.record_event
    diag.record_event = lambda **kw: events.append(kw) or None

    (data / "database").mkdir(exist_ok=True)
    con = sqlite3.connect(data / "database" / "archive.db")
    con.execute("CREATE TABLE IF NOT EXISTS t (x)")
    con.executemany("INSERT INTO t VALUES (?)", [(i,) for i in range(5000)])
    con.commit()
    con.close()
    encrypted_files.write_encrypted(Path(config.SECRETS_PATH), json.dumps({"api_id": 1}).encode(), "archive-x-credentials-v1")
    (data / "assets").mkdir(exist_ok=True)
    (data / "assets" / "big.bin").write_bytes(os.urandom(3 * 1024 * 1024 + 17))

    class Db:
        def __init__(self):
            self.settings = {"backup_repository": str(repo)}

        def setting(self, key, default=None):
            return self.settings.get(key, default)

        def set_setting(self, key, value):
            self.settings[key] = value

    db = Db()
    checks, failed = {}, []

    def check(name, ok, detail=""):
        checks[name] = bool(ok)
        if not ok:
            failed.append(f"{name}: {detail}")

    made = {}
    import time
    for label, password in (("plain", None), ("encrypted", "correct horse battery")):
        time.sleep(1.1)   # the file name has the time to the second, as in Python
        before = len(events)
        out = bm.create_backup(db, backup_type="full_application", password=password, repository_path=str(repo))
        made[label] = out["path"]
        check(f"{label}: created by Rust", len(events) == before, events[before:])
        check(f"{label}: verified", out.get("verified") is True and out["manifest"].get("verified_at"), out)
        check(f"{label}: settings noted", db.settings.get("backup_last_success") and db.settings.get("backup_last_error") == "")
        info = bm.inspect_backup(out["path"], password)
        check(f"{label}: inspect", info["encrypted"] == bool(password) and len(info["manifest"]["files"]) >= 3, info)
        stage = Path(bm.stage_restore(db, out["path"], password)["staging_path"])
        same = all(hashlib.sha256((stage / f["path"]).read_bytes()).hexdigest() == f["sha256"] for f in info["manifest"]["files"])
        check(f"{label}: staged files match", same)
        check(f"{label}: big file kept", (stage / "assets" / "big.bin").read_bytes() == (data / "assets" / "big.bin").read_bytes())
        # Python's own code reads what Rust wrote
        os.environ["ARCHIVE_X_RUST_BACKUP"] = "0"
        try:
            py = bm.inspect_backup(out["path"], password)
            check(f"{label}: Python reads it", py["manifest"]["files"] == info["manifest"]["files"])
        finally:
            os.environ.pop("ARCHIVE_X_RUST_BACKUP", None)
        check(f"{label}: no fallback", len(events) == before, events[before:])

    for who in ("rust", "python"):
        if who == "python":
            os.environ["ARCHIVE_X_RUST_BACKUP"] = "0"
        try:
            bm.inspect_backup(made["encrypted"], "wrong password!")
            check(f"wrong password refused ({who})", False, "no error")
        except ValueError as exc:
            checks.setdefault("wrong password texts", [])
            checks["wrong password texts"].append(str(exc))
        try:
            bm.inspect_backup(made["encrypted"], None)
        except ValueError as exc:
            checks.setdefault("no password texts", [])
            checks["no password texts"].append(str(exc))
        os.environ.pop("ARCHIVE_X_RUST_BACKUP", None)
    check("wrong password: same text", len(set(checks["wrong password texts"])) == 1, checks["wrong password texts"])
    check("no password: same text", len(set(checks["no password texts"])) == 1, checks["no password texts"])

    listed = bm.list_backups(db)
    check("list", sorted(x["path"] for x in listed) == sorted(made.values()) and all(x.get("verified") in (True, None) for x in listed), listed)

    # A tool that answers nothing useful: Python does the work and says so.
    broken = base / ("broken.cmd" if os.name == "nt" else "broken.sh")
    broken.write_text("@echo not json\r\n" if os.name == "nt" else "#!/bin/sh\necho not json\n")
    broken.chmod(0o755)
    os.environ["ARCHIVE_X_RUST_TOOL"] = str(broken)
    before = len(events)
    if os.name != "nt":   # a .cmd cannot be started without a shell; the Linux run covers the fallback
        time.sleep(1.1)
        out = bm.create_backup(db, backup_type="configuration", password=None, repository_path=str(repo))
        check("fallback: Python made it", out.get("verified") is True)
        check("fallback: warning event", any(e.get("event") == "backup.rust_fallback" for e in events[before:]), events[before:])
    diag.record_event = real_record
    print(json.dumps({"ok": not failed, "failed": failed, "checks": checks}))
    return 0 if not failed else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1], "--local-key" in sys.argv[2:]))
