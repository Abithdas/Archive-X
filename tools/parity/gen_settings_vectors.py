"""Record what Python's `Database.setting` and `Database.set_setting` do, for the Rust port in crates/ax-db/src/settings.rs to repeat.

    python tools/parity/gen_settings_vectors.py          # rewrite crates/ax-db/tests/settings_cases.json
    python tools/parity/gen_settings_vectors.py --check  # fail if the file is out of date

A setting is more than a row of the `settings` table: secret keys live in the sealed secrets file (`auth/credentials.json`) and an old row
of one is moved there when read; the ThePornDB token is also found under its old name; reading a provider key that has no row runs the
one-time move of the old provider-keys file (`auth/provider_keys.json`) into the secrets file. Each scenario starts from a fresh database
with the given rows and files, runs `get`/`set` operations, and records after each one the answer (or Python's error text), every row of
`settings`, and the decrypted contents of both files (read without rewriting them, so recording changes nothing).
"""
import json
import os
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-db" / "tests" / "settings_cases.json"

# The rows `Database()` itself writes to a fresh database (markers, defaults) are left out of the recording.
BASELINE = "__baseline__"

SCENARIOS = {
    "plain values": {
        "setup": {},
        "ops": [
            {"op": "set", "key": "theme", "value": "dark"},
            {"op": "set", "key": "count", "value": 3},
            {"op": "set", "key": "ratio", "value": 0.1},
            {"op": "set", "key": "big_float", "value": 1e16},
            {"op": "set", "key": "flag", "value": True},
            {"op": "set", "key": "nothing", "value": None},
            {"op": "set", "key": "list", "value": [1, "two", 3.5, None, False]},
            {"op": "set", "key": "obj", "value": {"b": 1, "a": {"é": "ü😀"}, "c": []}},
            {"op": "set", "key": "unicode", "value": "naïve — 日本 😀\n\t\"q\""},
            {"op": "get", "key": "theme"},
            {"op": "get", "key": "count"},
            {"op": "get", "key": "ratio"},
            {"op": "get", "key": "big_float"},
            {"op": "get", "key": "flag"},
            {"op": "get", "key": "nothing", "default": "fallback"},
            {"op": "get", "key": "list"},
            {"op": "get", "key": "obj"},
            {"op": "get", "key": "unicode"},
            {"op": "get", "key": "missing"},
            {"op": "get", "key": "missing", "default": {"d": 1}},
            {"op": "set", "key": "theme", "value": "light"},
            {"op": "get", "key": "theme", "default": "x"},
            {"op": "set", "key": "", "value": "empty key"},
            {"op": "get", "key": ""},
        ],
    },
    "rows that are not JSON": {
        "setup": {"rows": {"word": "hello", "empty": "", "space": "  ", "half": "{\"a\": ", "nested": "{\"a\": [1, {\"b\": null}]}", "num": "42", "neg": "-0.0", "exp": "1E5", "str": "\"\\u00e9\""}},
        "ops": [
            {"op": "get", "key": "word"},
            {"op": "get", "key": "empty", "default": "d"},
            {"op": "get", "key": "space"},
            {"op": "get", "key": "half"},
            {"op": "get", "key": "nested"},
            {"op": "get", "key": "num"},
            {"op": "get", "key": "neg"},
            {"op": "get", "key": "exp"},
            {"op": "get", "key": "str"},
        ],
    },
    "secrets": {
        "setup": {"secrets": {"telegram_api_hash": "h", "qbittorrent_username": 0}},
        "ops": [
            {"op": "get", "key": "telegram_api_hash"},
            {"op": "get", "key": "qbittorrent_username", "default": "d"},
            {"op": "set", "key": "telegram_api_id", "value": 12345},
            {"op": "get", "key": "telegram_api_id"},
            {"op": "set", "key": "telegram_phone", "value": "+1 555"},
            {"op": "set", "key": "telegram_phone", "value": ""},
            {"op": "get", "key": "telegram_phone", "default": "none"},
            {"op": "set", "key": "web_password_hash", "value": None},
            {"op": "set", "key": "telegram_proxy_settings", "value": {"host": "h", "port": 1080}},
            {"op": "get", "key": "telegram_proxy_settings"},
            {"op": "set", "key": "qbittorrent_password", "value": False},
            {"op": "get", "key": "qbittorrent_password", "default": "d"},
        ],
    },
    "secret rows left by an old version": {
        "setup": {"rows": {"telegram_api_hash": "\"old-hash\"", "web_username": "\"\"", "telegram_api_id": "not json", "qbittorrent_api_key": "null", "stream_token_secret": "\"s\""},
                  "secrets": {"stream_token_secret": "kept"}},
        "ops": [
            {"op": "get", "key": "telegram_api_hash"},
            {"op": "get", "key": "web_username", "default": "anon"},
            {"op": "get", "key": "telegram_api_id"},
            {"op": "get", "key": "qbittorrent_api_key", "default": "d"},
            {"op": "get", "key": "stream_token_secret"},
            {"op": "set", "key": "web_username", "value": "admin"},
            {"op": "get", "key": "web_username"},
        ],
    },
    "ThePornDB token under its old name": {
        "setup": {"secrets": {"tpdb_token": "legacy"}},
        "ops": [
            {"op": "get", "key": "tpdb_api_token"},
            {"op": "get", "key": "tpdb_api_token", "default": "d"},
            {"op": "get", "key": "tpdb_token"},
            {"op": "set", "key": "tpdb_api_token", "value": "new"},
            {"op": "get", "key": "tpdb_api_token"},
            {"op": "set", "key": "tpdb_api_token", "value": "d"},
            {"op": "get", "key": "tpdb_api_token", "default": "d"},
            {"op": "set", "key": "tpdb_api_token", "value": False},
            {"op": "get", "key": "tpdb_api_token", "default": 0},
            {"op": "get", "key": "tpdb_api_token", "default": 1},
            {"op": "set", "key": "tpdb_token", "value": ""},
            {"op": "set", "key": "tpdb_api_token", "value": ""},
            {"op": "get", "key": "tpdb_api_token", "default": "none"},
        ],
    },
    "old provider-keys file moved on first read": {
        "setup": {"rows": {"anthropic_api_key": "\"gone\"", "opensubtitles_api_key": "\"os-row\"", "omdb_api_key": "\"\""},
                  "secrets": {"stashdb_api_key": "already"},
                  "provider_keys": {"tmdb_api_key": "  tm  ", "omdb_api_key": "om", "stashdb_api_key": "file", "tpdb_api_token": "tp", "tpdb_token": "", "opensubtitles_api_key": "os-file", "other": "x"}},
        "ops": [
            {"op": "get", "key": "tmdb_api_key", "default": "d"},
            {"op": "get", "key": "tmdb_api_key"},
            {"op": "get", "key": "omdb_api_key", "default": "d"},
            {"op": "get", "key": "opensubtitles_api_key"},
            {"op": "get", "key": "tpdb_api_token"},
            {"op": "set", "key": "tmdb_api_key", "value": "set-later"},
            {"op": "get", "key": "tmdb_api_key"},
            {"op": "set", "key": "omdb_api_key", "value": ""},
            {"op": "set", "key": "opensubtitles_api_key", "value": 0},
            {"op": "get", "key": "opensubtitles_api_key"},
        ],
    },
    "provider-keys file not encrypted yet": {
        "setup": {"provider_keys_plain": "{\"tmdb_api_key\": 123, \"omdb_api_key\": null}"},
        "ops": [
            {"op": "get", "key": "omdb_api_key", "default": "d"},
            {"op": "get", "key": "tmdb_api_key", "default": "d"},
        ],
    },
    "secrets file not encrypted yet": {
        "setup": {"secrets_plain": "{\"telegram_api_hash\": \"plain\", \"web_username\": \"\"}", "rows": {"web_username": "\"old\""}},
        "ops": [
            {"op": "get", "key": "theme", "default": "d"},
            {"op": "get", "key": "telegram_api_hash"},
            {"op": "get", "key": "web_username"},
            {"op": "get", "key": "telegram_api_hash"},
        ],
    },
    "no provider-keys file": {
        "setup": {"rows": {"anthropic_api_key": "\"gone\""}},
        "ops": [
            {"op": "get", "key": "tmdb_api_key", "default": "d"},
            {"op": "get", "key": "theme", "default": "d"},
        ],
    },
    "broken provider-keys file": {
        "setup": {"rows": {"anthropic_api_key": "\"gone\""}, "provider_keys_plain": "[1, 2]"},
        "ops": [
            {"op": "get", "key": "omdb_api_key", "default": "d"},
            {"op": "set", "key": "omdb_api_key", "value": "after"},
            {"op": "get", "key": "omdb_api_key"},
        ],
    },
}


def peek(path: Path, purpose: str):
    """The decrypted object in a sealed file, without the rewrite `read_json` does to a clear file. None when there is no file."""
    from telegram_archive.core import encrypted_files as ef
    if not path.exists():
        return None
    raw = path.read_bytes()
    clear = ef.unseal(raw, purpose) if raw.startswith(ef.MAGIC) else raw
    try:
        return {"sealed": raw.startswith(ef.MAGIC), "value": json.loads(clear)}
    except ValueError:
        return {"sealed": raw.startswith(ef.MAGIC), "text": clear.decode("utf-8", "replace")}


def run(setup, ops, tmp: Path):
    from telegram_archive import config
    from telegram_archive.core import encrypted_files as ef
    auth = tmp / "auth"
    auth.mkdir(parents=True)
    config.SECRETS_PATH = auth / "credentials.json"
    config.METADATA_KEYS_PATH = auth / "provider_keys.json"
    from telegram_archive.core.database import Database
    db = Database(tmp / "a.db")
    baseline = {k for (k,) in db.conn.execute("SELECT key FROM settings").fetchall()}
    for key, raw in (setup.get("rows") or {}).items():
        db.conn.execute("INSERT INTO settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value", (key, raw))
    db.conn.commit()
    if setup.get("secrets"):
        ef.write_json(config.SECRETS_PATH, setup["secrets"], "archive-x-credentials-v1")
    if "secrets_plain" in setup:
        config.SECRETS_PATH.write_text(setup["secrets_plain"], encoding="utf-8")
    if "provider_keys" in setup:
        ef.write_json(config.METADATA_KEYS_PATH, setup["provider_keys"], "archive-x-provider-keys-v1")
    if "provider_keys_plain" in setup:
        config.METADATA_KEYS_PATH.write_text(setup["provider_keys_plain"], encoding="utf-8")

    def state():
        rows = {k: v for (k, v) in db.conn.execute("SELECT key, value FROM settings ORDER BY key").fetchall() if k not in baseline or k in (setup.get("rows") or {})}
        return {"rows": rows, "secrets": peek(config.SECRETS_PATH, "archive-x-credentials-v1"), "provider_keys": peek(config.METADATA_KEYS_PATH, "archive-x-provider-keys-v1")}

    steps = []
    for op in ops:
        result, error = None, None
        try:
            if op["op"] == "get":
                result = db.setting(op["key"], op["default"]) if "default" in op else db.setting(op["key"])
            else:
                db.set_setting(op["key"], op["value"])
        except Exception as exc:  # recorded: Rust has to fail on the same input with the same words
            error = f"{type(exc).__name__}: {exc}"
        steps.append({"op": op, "result": result, "error": error, "state": state()})
    db.conn.close()
    return {"setup": setup, "baseline": sorted(baseline), "steps": steps}


def build():
    os.environ["ARCHIVE_X_ENCRYPTION_KEY"] = "settings-vectors-test-key-0123456789abcdef"
    out = {}
    for name, sc in SCENARIOS.items():
        with tempfile.TemporaryDirectory() as tmp:
            out[name] = run(sc["setup"], sc["ops"], Path(tmp))
    return out


def main():
    text = json.dumps(build(), ensure_ascii=False, indent=1) + "\n"
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT.relative_to(ROOT)} is out of date: run python tools/parity/gen_settings_vectors.py")
        print("settings vectors are up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT.relative_to(ROOT), f"({len(text) // 1024} KiB)")


if __name__ == "__main__":
    main()
