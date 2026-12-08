"""The settings pages the Rust front door also answers (crates/ax-server/src/native_settings.rs): Python's exact text for the same
settings as crates/ax-server/tests/native_settings.rs, so both sides are held to one answer."""


def test_settings_pages_text_matches_the_front_door_test(monkeypatch, tmp_path):
    from fastapi.testclient import TestClient
    from telegram_archive import config
    from telegram_archive.app import create_app
    from telegram_archive.core.database import Database

    monkeypatch.setattr(config, "SECRETS_PATH", tmp_path / "secrets.json")
    monkeypatch.setattr(config, "METADATA_KEYS_PATH", tmp_path / "provider_keys.json")
    db = Database()
    with db.lock:
        saved = db.conn.execute("SELECT key, value FROM settings").fetchall()
    try:
        _check_pages(db, config, create_app, TestClient)
    finally:
        # the shared test database: leave its settings as they were for the other tests
        with db.lock:
            db.conn.execute("DELETE FROM settings")
            db.conn.executemany("INSERT INTO settings(key, value) VALUES(?, ?)", [tuple(r) for r in saved])
            db.conn.commit()


def _check_pages(db, config, create_app, TestClient):
    app = create_app(db=db)
    c = TestClient(app, base_url="https://testserver")
    # a session made directly: the shared test database's login belongs to the other tests
    c.cookies.set(config.SESSION_COOKIE, app.state.sessions.create("admin"))
    for key, value in [("metadata_scan_window_enabled", "1"), ("metadata_scan_window_start", ""), ("metadata_scan_window_end", "06:15"),
                       ("ax_folder_pref_transfer_source", "D:\\Incoming"), ("web_username", "me"),
                       ("web_login_setup_complete_v28_9", "2026-01-01T00:00:00+00:00"), ("app_login_required", "0"),
                       ("stashdb_api_key", ""), ("tpdb_api_token", ""), ("tpdb_token", "")]:
        db.set_setting(key, value)
    pages = {
        "/api/settings/scan-schedule": '{"enabled":true,"start":"01:00","end":"06:15"}',
        "/api/settings/metadata": '{"stashdb_api_key":"","stashdb_configured":false,"tpdb_token":"","tpdb_configured":false}',
        "/api/settings/folder-preference?key=transfer_source": '{"ok":true,"key":"transfer_source","path":"D:\\\\Incoming"}',
        "/api/settings/weblogin": '{"username":"me","default_login":false,"login_required":false}',
    }
    for path, text in pages.items():
        r = c.get(path)
        assert (r.status_code, r.text) == (200, text), path
    db.set_setting("stashdb_api_key", "stash-0123456789")
    db.set_setting("tpdb_api_token", "12345678")
    assert c.get("/api/settings/metadata").text == \
        '{"stashdb_api_key":"stas…6789","stashdb_configured":true,"tpdb_token":"set","tpdb_configured":true}'
