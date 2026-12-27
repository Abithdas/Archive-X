"""Record what Python's runtime writes of the `settings` table do, for the Rust port in crates/ax-db/src/settings_rows.rs to repeat.

    python tools/parity/gen_settings_rows_vectors.py          # rewrite crates/ax-db/tests/settings_rows_cases.json
    python tools/parity/gen_settings_rows_vectors.py --check  # fail if the file is out of date

Each scenario opens a fresh database with `Database()`, adds a few rows, then calls the real entry points (`set_setting` and the others)
without the front door, and records after each one the change it made (caught on its way to the table) and every row of `settings` and
`data_versions` (the triggers count a settings change, except a job's state).
"""
import json
import os
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-db" / "tests" / "settings_rows_cases.json"

SCENARIOS = {
    "values of every kind": {
        "rows": {"theme": "\"dark\""},
        "ops": [("set", "theme", "light"), ("set", "count", 3), ("set", "ratio", 0.1), ("set", "big", 1e16), ("set", "flag", True),
                ("set", "none", None), ("set", "list", [1, "two", 3.5, None, False]), ("set", "obj", {"b": 1, "a": {"é": "ü😀"}}),
                ("set", "unicode", "naïve — 日本 😀\n\t\"q\""), ("set", "", "empty key"), ("set", "count", -0.0)],
    },
    "secret keys keep no row": {
        "rows": {"telegram_api_hash": "\"left by an old version\"", "tpdb_api_token": "\"old\""},
        "ops": [("set", "telegram_api_hash", "abc"), ("set", "tpdb_api_token", ""), ("set", "stashdb_api_key", "k")],
    },
    "job state is not counted as a change": {
        "rows": {"job_state:j1": "{}", "job_state:j2": "{}"},
        "ops": [("set", "job_state:j1", {"done": 3}), ("set", "job_state:j3", {"done": 0}), ("remove", "job_state:j1", "job_state:j2", "job_state:gone")],
    },
    "removals": {
        "rows": {"a": "1", "b": "2", "c": "3"},
        "ops": [("remove", "a"), ("remove", "a"), ("remove", "b", "c", "b"), ("remove",)],
    },
    "many keys at once": {
        "rows": {f"k{i:03d}": str(i) for i in range(450)},
        "ops": [("remove", *[f"k{i:03d}" for i in range(0, 450, 1)])],
    },
}


def rows(conn, sql):
    cur = conn.execute(sql)
    names = [d[0] for d in cur.description]
    return [dict(zip(names, r)) for r in cur.fetchall()]


def run(sc, tmp: Path):
    from telegram_archive import config
    from telegram_archive.core import settings_writes
    auth = tmp / "auth"
    auth.mkdir(parents=True)
    config.SECRETS_PATH = auth / "credentials.json"
    config.METADATA_KEYS_PATH = auth / "provider_keys.json"
    from telegram_archive.core.database import Database
    db = Database(tmp / "a.db")
    baseline = {k for (k,) in db.conn.execute("SELECT key FROM settings").fetchall()}
    for key, text in sc["rows"].items():
        db.conn.execute("INSERT INTO settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value", (key, text))
    db.conn.commit()
    # The rows the opening wrote are left out; their values hold times and versions.
    db.conn.execute("DELETE FROM settings WHERE key IN (%s)" % ",".join("?" for _ in baseline), sorted(baseline))
    db.conn.execute("UPDATE data_versions SET version=0")
    db.conn.commit()

    def state():
        return {"settings": rows(db.conn, "SELECT key, value FROM settings ORDER BY key"),
                "data_versions": rows(db.conn, "SELECT scope, version FROM data_versions WHERE scope='settings'")}

    seen = []
    real = settings_writes.apply_here

    def catch(conn, change):
        seen.append(dict(change))
        return real(conn, change)

    settings_writes.apply_here = catch
    try:
        start = state()
        steps = []
        for op in sc["ops"]:
            seen.clear()
            if op[0] == "set":
                db.set_setting(op[1], op[2])
            else:
                settings_writes.remove(db, *op[1:])
            steps.append({"call": list(op), "changes": list(seen), "state": state()})
    finally:
        settings_writes.apply_here = real
    db.conn.close()
    return {"rows": sc["rows"], "state": start, "steps": steps}


def build():
    os.environ.pop("ARCHIVE_X_PROXY_KEY", None)
    os.environ["ARCHIVE_X_ENCRYPTION_KEY"] = "settings-rows-vectors-key-0123456789abcdef"
    out = {}
    for name, sc in SCENARIOS.items():
        with tempfile.TemporaryDirectory() as tmp:
            out[name] = run(sc, Path(tmp))
    return out


def main():
    text = json.dumps(build(), ensure_ascii=False, indent=1) + "\n"
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT.relative_to(ROOT)} is out of date: run python tools/parity/gen_settings_rows_vectors.py")
        print("settings rows vectors are up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT.relative_to(ROOT), f"({len(text) // 1024} KiB)")


if __name__ == "__main__":
    main()
