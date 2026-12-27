"""Python's answers to GET /api/operations/automation/config, which the Rust front door also gives.

`crates/ax-server/src/native_telegram_ops.rs` (`automation_config`) answers this route itself, and hands it to Python whenever Python's own
read would write (it moves old login fields to the secrets file and drops keys it no longer knows) or fail. Its test
(`crates/ax-server/tests/native_settings.rs`) stores each case's setting and secrets and compares the answer with
`automation_config_cases.json`. This test runs Python's `get_config` over the same cases and checks that file still holds Python's answers;
`answer` is null where Python writes or raises, and the Rust test then expects Python to answer.

Run this file directly to write the file again after a deliberate change: python3 tools/tests/test_rust_automation_config.py
"""
from __future__ import annotations

import contextlib
import json
import sqlite3
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CASES = ROOT / "crates" / "ax-server" / "tests" / "automation_config_cases.json"
DOWNLOADS = "/data/automation/downloads"
ENGINE = "/data/automation/torrent_engine"

# (name, the stored setting's text or None for no row, the secrets file)
INPUTS = [
    ("no row", None, {}),
    ("empty object", "{}", {}),
    ("not an object", "[1, 2]", {}),
    ("a number", "5", {}),
    ("not JSON", "plain text", {}),
    ("every field", json.dumps({
        "enabled": 1, "rss_url": "  https://feed/rss  ", "poll_interval": 10, "max_concurrent_torrents": 25,
        "torrent_metadata_timeout_minutes": 0, "torrent_stall_timeout_minutes": 99999, "only_1080p": 0, "rss_must_contain": " 2160p ",
        "rss_must_not_contain": None, "rss_use_regex": "yes", "rss_min_size_mb": 900, "rss_max_size_mb": 300,
        "download_path": "  D:\\Downloads  ", "torrent_engine_metadata": "", "torrent_backend": "embedded", "torrent_listen_port": 70000,
        "torrent_enable_dht_upnp": [], "torrent_allow_incoming_peers": [0], "qbittorrent_url": " http://nas:8080 ",
        "qbittorrent_auto_start": False, "qbittorrent_auto_install": None, "qbittorrent_auto_configure_local_webui": "",
        "destination_channel": "-100123", "remove_torrent_after_delivery": False, "delete_local_after_delivery": 0,
        "split_upload": True, "oversized_file_policy": " SKIP ",
    }), {}),
    ("falsy numbers take defaults", json.dumps({"poll_interval": 0, "max_concurrent_torrents": None, "torrent_listen_port": 0,
                                                  "rss_min_size_mb": False, "rss_max_size_mb": ""}), {}),
    ("timeouts null or a list", json.dumps({"torrent_metadata_timeout_minutes": None, "torrent_stall_timeout_minutes": [5]}), {}),
    ("timeouts negative", json.dumps({"torrent_metadata_timeout_minutes": -5, "torrent_stall_timeout_minutes": {"a": 1}}), {}),
    ("over the top", json.dumps({"poll_interval": 5000, "max_concurrent_torrents": -3, "torrent_listen_port": -5}), {}),
    ("Python's own spaces", json.dumps({"destination_channel": "\x1f-100\x1c", "rss_url": "\u2028u\x85"}), {"qbittorrent_username": "\x1dme\x1e"}),
    ("min only", json.dumps({"rss_min_size_mb": 50000, "rss_max_size_mb": 0}), {}),
    ("min and max kept", json.dumps({"rss_min_size_mb": 10, "rss_max_size_mb": 20}), {}),
    ("legacy split flag", json.dumps({"split_upload": 1}), {}),
    ("legacy split flag with an empty policy", json.dumps({"split_upload": "x", "oversized_file_policy": ""}), {}),
    ("policy beats the flag", json.dumps({"split_upload": True, "oversized_file_policy": "optimize"}), {}),
    ("policy split", json.dumps({"oversized_file_policy": "Split"}), {}),
    ("unicode text", json.dumps({"rss_must_contain": "\u00e9t\u00e9 \u2615", "destination_channel": "\u00a0-100\u2003"}, ensure_ascii=False), {}),
    ("saved login", "{}", {"qbittorrent_username": "  me  ", "qbittorrent_password": "pw", "qbittorrent_api_key": "k"}),
    ("saved blank login", "{}", {"qbittorrent_username": "", "qbittorrent_password": None, "qbittorrent_api_key": ""}),
    ("saved password only", json.dumps({"enabled": True}), {"qbittorrent_password": " secret "}),
    ("saved spaces", "{}", {"qbittorrent_password": "   "}),
    # Python's to answer
    ("an unknown key", json.dumps({"legacy_engine": "x"}), {}),
    ("an old login field", json.dumps({"qbittorrent_password": "old"}), {}),
    ("an empty old login field", json.dumps({"qbittorrent_username": ""}), {}),
    ("a float", json.dumps({"poll_interval": 60.0}), {}),
    ("true as a number", json.dumps({"max_concurrent_torrents": True}), {}),
    ("a number as text", json.dumps({"rss_max_size_mb": "100"}), {}),
    ("timeout as text", json.dumps({"torrent_stall_timeout_minutes": "x"}), {}),
    ("timeout false", json.dumps({"torrent_stall_timeout_minutes": False}), {}),
    ("a number where text goes", json.dumps({"rss_url": 5}), {}),
    ("a refused policy", json.dumps({"oversized_file_policy": "shrink"}), {}),
    ("a policy that is not text", json.dumps({"oversized_file_policy": 1}), {}),
    ("a policy beyond ASCII", json.dumps({"oversized_file_policy": "\u017fplit"}, ensure_ascii=False), {}),
    ("a saved login that is not text", "{}", {"qbittorrent_username": 7}),
]


def _answers() -> list:
    sys.path.insert(0, str(ROOT))
    from starlette.responses import JSONResponse

    from telegram_archive import config
    from telegram_archive.core.database import Database
    from telegram_archive.operations import automation

    out = []
    for name, text, secrets in INPUTS:
        conn = sqlite3.connect(":memory:", check_same_thread=False)
        conn.row_factory = sqlite3.Row
        conn.execute("CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT)")
        if text is not None:
            conn.execute("INSERT INTO settings VALUES (?,?)", (automation.CONFIG_KEY, text))
        writes = []

        class DB:
            import threading
            lock = threading.RLock()
            _PERSISTENT_METADATA_KEYS = Database._PERSISTENT_METADATA_KEYS
            setting = Database.setting
            _setting_one = Database._setting_one
            plain_setting = Database.plain_setting

            def __init__(self):
                self.conn = conn

            def _load_persistent_metadata_keys(self):
                pass

            @contextlib.contextmanager
            def reading(self):
                yield conn

            def set_setting(self, key, value):
                writes.append(("setting", key))

        defaults = dict(automation.DEFAULT_CONFIG, download_path=DOWNLOADS, torrent_engine_metadata=ENGINE)
        saved = (config.get_secret, config.set_secret, automation.DEFAULT_CONFIG)
        config.get_secret = lambda key, default=None: default if secrets.get(key) is None else secrets.get(key)
        config.set_secret = lambda key, value: writes.append(("secret", key))
        automation.DEFAULT_CONFIG = defaults
        try:
            try:
                result = automation.get_config(DB(), masked=True)
                answer = None if writes else JSONResponse(result).body.decode("utf-8")
            except Exception as e:   # noqa: BLE001 - Python answers with its own error
                answer, writes = None, [("raised", type(e).__name__)]
        finally:
            config.get_secret, config.set_secret, automation.DEFAULT_CONFIG = saved
        # from "an unknown key" on, Rust hands the request to Python (which writes, raises, or reads the value its own way)
        rust = [n for n, _, _ in INPUTS].index(name) < [n for n, _, _ in INPUTS].index("an unknown key")
        out.append({"name": name, "setting": text, "secrets": secrets, "answer": answer, "rust": rust})
    return out


def test_the_rust_answers_are_still_pythons():
    assert json.loads(CASES.read_text(encoding="utf-8")) == {"download_path": DOWNLOADS, "torrent_engine_metadata": ENGINE, "cases": _answers()}, \
        "run this file directly to write the new answers"


def test_no_secret_reaches_the_page():
    for case in _answers():
        if case["answer"]:
            page = json.loads(case["answer"])
            assert page["qbittorrent_password"] in ("", "••••••") and page["qbittorrent_api_key"] in ("", "••••••"), case["name"]


if __name__ == "__main__":
    CASES.write_text(json.dumps({"download_path": DOWNLOADS, "torrent_engine_metadata": ENGINE, "cases": _answers()}, indent=1,
                                ensure_ascii=False) + "\n", encoding="utf-8")
    print("wrote", CASES)
