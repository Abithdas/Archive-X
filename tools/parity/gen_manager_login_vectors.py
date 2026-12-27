"""Record the media manager's connection and login (`media_manager/telegram_media_manager.py`: `probe_session`,
`connect_with_retry`, `login_and_get_client`, `resolve_saved_entity`), for `ax_telegram::manager_login`.

The real functions run against scripted Telegram clients: each method of each client made answers from its own list (a value, or an
error to raise), else a default. Session files sit in a temporary folder. What is kept: the result (or the error), and every step in
order: the clients made (session, API id, hash, profile), each client call, what was printed, each sleep and each question asked.
`crates/ax-telegram/tests/manager_login.rs` replays them.

    python tools/parity/gen_manager_login_vectors.py            # rewrite the cases
    python tools/parity/gen_manager_login_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import contextlib
import datetime
import json
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-telegram" / "tests" / "manager_login_cases.json"

from telethon import errors  # noqa: E402
from telethon.tl import types  # noqa: E402

from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

missing = object()
DEFAULTS = {"is_connected": False, "connect": None, "is_user_authorized": True, "disconnect": None, "send_code_request": None,
            "sign_in": None}
ERRORS = {"ConnectionError": ConnectionError, "OSError": OSError, "RuntimeError": RuntimeError, "TimeoutError": TimeoutError,
          "ValueError": ValueError}


@contextlib.contextmanager
def patched(obj, **values):
    keep = {k: obj.__dict__.get(k, missing) for k in values}
    for k, v in values.items():
        setattr(obj, k, v)
    try:
        yield
    finally:
        for k, v in keep.items():
            if v is missing:
                delattr(obj, k)
            else:
                setattr(obj, k, v)


def raise_from(spec):
    cls, text = spec
    if cls == "SessionPasswordNeededError":
        raise errors.SessionPasswordNeededError(None)
    raise ERRORS[cls](text)


class World:
    def __init__(self, spec, root):
        self.spec, self.root, self.events = spec, root, []
        self.clients = [dict((k, list(v)) for k, v in c.items()) for c in spec.get("clients") or []]
        self.makes = list(spec.get("makes") or [])
        self.answers = list(spec.get("answers") or [])
        self.made = 0

    def rel(self, p):
        return str(p).replace(str(self.root), "<root>")

    def make(self, session, api_id, api_hash, **kw):
        self.events.append(["make", self.rel(session), api_id, api_hash, "auto_reconnect" in kw])
        if self.makes:
            out = self.makes.pop(0)
            if out is not None:
                raise_from(out)
        index = self.made
        self.made += 1
        script = self.clients[index] if index < len(self.clients) else {}
        return Client(self, index, script)

    def input(self, prompt=""):
        self.events.append(["input", prompt])
        if not self.answers:
            raise EOFError("EOF when reading a line")
        return self.answers.pop(0)


class Client:
    def __init__(self, world, index, script):
        self.world, self.index, self.script = world, index, script

    def _answer(self, name, *args):
        self.world.events.append([self.index, name, *args])
        outs = self.script.get(name) or []
        if outs:
            out = outs.pop(0)
            if isinstance(out, dict) and "raise" in out:
                raise_from(out["raise"])
            return out
        return DEFAULTS[name]

    def is_connected(self):
        return self._answer("is_connected")

    async def connect(self):
        return self._answer("connect")

    async def is_user_authorized(self):
        return self._answer("is_user_authorized")

    async def disconnect(self):
        return self._answer("disconnect")

    async def send_code_request(self, phone):
        return self._answer("send_code_request", phone)

    async def sign_in(self, phone=None, code=None, password=None):
        return self._answer("sign_in", *([phone, code] if password is None else [password]))


def connect_case(name, clients=None, attempts=8, require=True, label="Telegram connection"):
    return {"name": name, "op": "connect", "clients": clients or [{}], "attempts": attempts, "require": require, "label": label}


def login_case(name, config, *, files=(), clients=None, makes=None, answers=(), provider=False):
    return {"name": name, "op": "login", "config": config, "files": list(files), "clients": clients or [], "makes": makes or [],
            "answers": list(answers), "provider": provider}


def probe_case(name, api_id, clients=None, makes=None):
    return {"name": name, "op": "probe", "api_id": api_id, "clients": clients or [], "makes": makes or []}


R = {"raise": ["ConnectionError", "Connection to Telegram failed"]}
CFG = {"api_id": 12345, "api_hash": "abc"}
CASES = [
    connect_case("already connected", [{"is_connected": [True]}]),
    connect_case("connects and is logged in"),
    connect_case("connects without needing a login", [{"is_user_authorized": [False]}], require=False, label="initial Telegram connection"),
    connect_case("is_connected fails, then connects", [{"is_connected": [{"raise": ["OSError", "bad fd"]}]}]),
    connect_case("fails twice, then connects", [{"connect": [R, {"raise": ["TimeoutError", ""]}]}]),
    connect_case("not logged in every time", [{"is_user_authorized": [False] * 3}], attempts=3),
    connect_case("disconnect fails too", [{"connect": [R, R], "disconnect": [{"raise": ["OSError", "x"]}]}], attempts=2),
    connect_case("twelve tries cap the wait", [{"connect": [R] * 12}], attempts=12),
    connect_case("no tries", attempts=0),
    connect_case("connected after a failure", [{"connect": [R], "is_connected": [False, True]}]),
    probe_case("probe: logged in", 12345),
    probe_case("probe: not logged in", "12345", [{"is_user_authorized": [False]}]),
    probe_case("probe: connect fails", 12345, [{"connect": [R]}]),
    probe_case("probe: disconnect fails", 12345, [{"disconnect": [R, None]}]),
    probe_case("probe: the client cannot be made", 12345, makes=[["ValueError", "bad session"]]),
    probe_case("probe: a bad API id", "abc"),
    probe_case("probe: an API id of a float", 12.9),
    probe_case("probe: an API id of false", False),
    login_case("the app's login", CFG, provider=True),
    login_case("no API id", {"api_hash": "abc"}),
    login_case("no API hash", {"api_id": 1, "api_hash": ""}),
    login_case("no session file: a new login", CFG, clients=[{"is_user_authorized": [False]}], answers=["", " +4412 ", "1234"]),
    login_case("the main session is logged in", CFG, files=["tg_session.session"], clients=[{}, {}]),
    login_case("both sessions are logged in", CFG, files=["tg_session", "telegram_uploader"], clients=[{}, {}]),
    login_case("the main session is not, the old one is", CFG, files=["tg_session", "telegram_uploader.session"],
               clients=[{"is_user_authorized": [False]}, {}, {}]),
    login_case("neither session is logged in", CFG, files=["tg_session.session", "telegram_uploader"],
               clients=[{"is_user_authorized": [False]}, {"connect": [R]}, {"is_user_authorized": [True, False]}],
               answers=["+1", "99"]),
    login_case("a 2-step password", CFG, clients=[{"is_user_authorized": [False], "sign_in": [{"raise": ["SessionPasswordNeededError", ""]}]}],
               answers=["+1", "99", "  ", "secret"]),
    login_case("a wrong code", CFG, clients=[{"is_user_authorized": [False], "sign_in": [{"raise": ["ValueError", "The code is invalid"]}]}],
               answers=["+1", "99"]),
    login_case("no answer to the phone question", CFG, clients=[{"is_user_authorized": [False]}]),
    login_case("the login client cannot be made", CFG, makes=[["OSError", "database is locked"]]),
    login_case("a bad API id at the login", {"api_id": "x1", "api_hash": "abc"}),
    login_case("an API id of a string", {"api_id": " 777 ", "api_hash": "abc"}, files=["telegram_uploader"],
               clients=[{"is_user_authorized": [False]}, {}]),
    login_case("the first connection fails every time", CFG, clients=[{"connect": [R] * 8}]),
    login_case("the code request fails", CFG, clients=[{"is_user_authorized": [False], "send_code_request": [{"raise": ["RuntimeError", "phone banned"]}]}],
               answers=["+1"]),
]

DATE = datetime.datetime(2026, 1, 1)


def entity(e):
    if e is None:
        return None
    kind, eid = e
    if kind == "channel":
        return types.Channel(id=eid, title=f"c{eid}", photo=types.ChatPhotoEmpty(), date=DATE)
    if kind == "chat":
        return types.Chat(id=eid, title=f"g{eid}", photo=types.ChatPhotoEmpty(), participants_count=1, date=DATE, version=1)
    return types.User(id=eid)


def plain(e):
    if e is None:
        return None
    kind = "channel" if isinstance(e, types.Channel) else "chat" if isinstance(e, types.Chat) else "user"
    return [kind, e.id]


RESOLVE = [
    {"name": "found directly", "id": 55, "direct": ["channel", 55], "dialogs": None},
    {"name": "found among the dialogs by the bare id", "id": 55, "direct": None, "dialogs": [["user", 7], None, ["channel", 55]]},
    {"name": "found by the marked id", "id": -1000000000055, "direct": None, "dialogs": [["channel", 55]]},
    {"name": "a group by its marked id", "id": -66, "direct": None, "dialogs": [["user", 66], ["chat", 66]]},
    {"name": "a user by the bare id first", "id": 66, "direct": None, "dialogs": [["chat", 66], ["user", 66]]},
    {"name": "not found", "id": 99, "direct": None, "dialogs": [["channel", 55], None]},
    {"name": "the dialogs fail", "id": 99, "direct": None, "dialogs": "raise"},
]


def run_resolve(spec):
    calls = []

    class C:
        async def get_entity(self, eid):
            calls.append(["get_entity", eid])
            if spec["direct"] is None:
                raise ValueError(f"Could not find the input entity for {eid}")
            return entity(spec["direct"])

        async def get_dialogs(self, limit=None):
            calls.append(["get_dialogs"])
            if spec["dialogs"] == "raise":
                raise ConnectionError("Connection to Telegram failed")
            return [type("D", (), {"entity": entity(e)})() for e in spec["dialogs"]]

    try:
        result = {"ok": plain(asyncio.run(t.resolve_saved_entity(C(), spec["id"])))}
    except Exception as exc:
        result = {"error": [type(exc).__name__, str(exc)]}
    return {**spec, "result": result, "calls": calls}


def run_case(spec):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        for f in spec.get("files") or []:
            (root / f).write_text("")
        w = World(spec, root)

        async def sleep(seconds, *_a, **_k):
            w.events.append(["sleep", seconds])

        def printed(*a, end="\n", flush=False, **k):
            w.events.append(["print", w.rel(" ".join(str(x) for x in a))])

        async def provider(config):
            w.events.append(["provider"])
            return "provided"

        async def go():
            if spec["op"] == "connect":
                client = w.make("s", 1, "h")
                w.events.clear()
                return await t.connect_with_retry(client, label=spec["label"], attempts=spec["attempts"], require_authorized=spec["require"])
            if spec["op"] == "probe":
                return await t.probe_session(root / "tg_session", spec["api_id"], "abc")
            client = await t.login_and_get_client(dict(spec["config"]))
            return client if client == "provided" else client.index

        with patched(t.asyncio, sleep=sleep), patched(t, print=printed, input=w.input, make_telegram_client=w.make,
                                                       configure_telethon_client=lambda c: w.events.append(["configure", c.index]),
                                                       LOGIN_PROVIDER=provider if spec.get("provider") else None,
                                                       SESSION_FILE=root / "tg_session", LEGACY_SESSION_FILE=root / "telegram_uploader"):
            try:
                result = {"ok": asyncio.run(go())}
            except Exception as exc:
                result = {"error": [type(exc).__name__, str(exc)]}
        return {**spec, "result": result, "events": w.events}


def build() -> str:
    names = [c["name"] for c in CASES + RESOLVE]
    assert len(names) == len(set(names)), "case names must be unique"
    data = {"cases": [run_case(json.loads(json.dumps(c))) for c in CASES], "resolve": [run_resolve(c) for c in RESOLVE]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_manager_login_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
