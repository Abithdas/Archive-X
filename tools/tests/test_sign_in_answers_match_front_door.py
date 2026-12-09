"""Sign-in and sign-out as Python answers them, for the cases crates/ax-server/tests/native_login.rs holds the front door to
(crates/ax-server/src/native_login.rs): the same statuses, texts and cookies, so both sides are held to one answer."""

import json
from pathlib import Path

# The account the Rust tests use, recorded by tools/parity/gen_login_vectors.py.
_ACCOUNT = json.loads((Path(__file__).resolve().parents[2] / "crates" / "ax-server" / "tests" / "login_cases.json").read_text(encoding="utf-8"))["account"]
PASSWORD, HASH, WRONG = _ACCOUNT["password"], _ACCOUNT["stored_hash"], _ACCOUNT["wrong_passwords"]


def test_sign_in_answers_match_the_front_door_test(monkeypatch, tmp_path):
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
        _check(db, config, create_app, TestClient)
    finally:
        # the shared test database: leave its settings as they were for the other tests
        with db.lock:
            db.conn.execute("DELETE FROM settings")
            db.conn.executemany("INSERT INTO settings(key, value) VALUES(?, ?)", [tuple(r) for r in saved])
            db.conn.commit()


def _check(db, config, create_app, TestClient):
    from telegram_archive.core.auth import verify_password
    assert verify_password(PASSWORD, HASH), "the stored hash of the Rust test"
    db.set_setting("web_username", "me")
    db.set_setting("web_password_hash", HASH)
    db.set_setting("web_login_setup_complete_v28_9", "2026-01-01T00:00:00+00:00")
    db.set_setting("app_login_required", "1")
    app = create_app(db=db)
    c = TestClient(app, base_url="http://archive.test", client=("127.0.0.1", 5000))

    r = c.post("/login", json={"username": "  me \t", "password": PASSWORD})
    assert (r.status_code, r.text) == (200, '{"ok":true}')
    token = r.cookies.get(config.SESSION_COOKIE)
    assert r.headers["set-cookie"] == f"session={token}; HttpOnly; Max-Age=2592000; Path=/; SameSite=strict"
    assert app.state.sessions.get(token)["username"] == "me"

    out = c.post("/logout", headers={"Cookie": f"session={token}"})
    assert (out.status_code, out.text) == (200, '{"ok":true}')
    cleared = out.headers["set-cookie"]
    assert cleared.startswith('session=""; expires=') and cleared.endswith(" GMT; HttpOnly; Max-Age=0; Path=/; SameSite=strict"), cleared
    assert app.state.sessions.get(token) is None
    assert c.post("/logout").text == '{"ok":true}'

    assert c.post("/api/auth/open").json() == {"detail": "Sign in with your username and password"}
    assert c.post("/login", json={"username": "me", "password": PASSWORD}, headers={"Origin": "https://evil.example"}).json() == \
        {"detail": "Cross-origin mutation rejected"}

    wrong = [{"username": "you", "password": PASSWORD}, {"username": "ME", "password": PASSWORD}, {}] + \
        [{"username": "me", "password": w} for w in WRONG[:5]]
    c2 = TestClient(create_app(db=db), base_url="http://archive.test", client=("127.0.0.1", 5001))
    for body in wrong:
        r = c2.post("/login", json=body)
        assert (r.status_code, r.text) == (401, '{"detail":"Invalid username or password"}'), body
    r = c2.post("/login", json={"username": "me", "password": PASSWORD})
    assert r.status_code == 429 and r.text.startswith('{"detail":"Too many login attempts. Try again in 29'), r.text
    assert c2.post("/login", content=b"not json").status_code == 429, "the limit comes before the body is read"

    db.set_setting("app_login_required", "0")
    r = c.post("/api/auth/open")
    assert (r.status_code, r.text) == (200, '{"ok":true}')
    assert app.state.sessions.get(r.cookies.get(config.SESSION_COOKIE))["username"] == "me"

    db.set_setting("web_login_setup_complete_v28_9", "")
    assert c.post("/api/auth/open").status_code == 403
    r = c.post("/login", json={"username": "me", "password": PASSWORD})
    assert (r.status_code, r.text) == (428, '{"detail":"Administrator credential setup is required"}')


def test_internal_log_is_for_the_front_door_only(monkeypatch):
    monkeypatch.setenv("ARCHIVE_X_PROXY_KEY", "0123456789abcdef0123456789abcdef")
    from fastapi.testclient import TestClient
    from telegram_archive.app import create_app
    from telegram_archive.core.database import Database
    db = Database()
    key = {"x-archive-x-internal": "0123456789abcdef0123456789abcdef"}
    local = TestClient(create_app(db=db), base_url="http://testserver", client=("127.0.0.1", 5000))
    remote = TestClient(create_app(db=db), base_url="http://testserver", client=("203.0.113.9", 5000))
    # the front door's spelling (proxy.rs internal_log: every non-alphanumeric character percent-encoded)
    path = "/internal/log?level=WARN&message=Failed%20web%20login%20attempt%20from%20127%2E0%2E0%2E1"
    assert local.post(path).status_code == 404
    assert local.post(path, headers={"x-archive-x-internal": "wrong"}).status_code == 404
    assert remote.post(path, headers=key).status_code == 404
    assert local.post("/internal/log?level=DEBUG&message=x", headers=key).status_code == 400
    assert local.post("/internal/log?level=INFO&message=", headers=key).status_code == 400
    assert local.post(path, headers=key).json() == {"ok": True}
    newest = db.recent_events(5)
    assert any(e["message"] == "Failed web login attempt from 127.0.0.1" and e["level"] == "WARN" for e in newest), newest
