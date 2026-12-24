"""Record three small Telegram helpers for `ax_telegram`: peer ids (`core/telegram_identity.py`), the channel index's freshness
(`core/channel_index_state.py`) and the checks of a channel sync (`core/channel_sync.py`).

- `peers`: `canonical_peer_id` of Telethon's own peers, input peers and entities, and of ids given as numbers or text.
- `permissions`: `has_change_info_permission` of Telethon's participants and of `custom.ParticipantPermissions`.
- `index`: the settings key, the state `save_state` writes, and `freshness` and `status` of states at given times.
- `photos`: `normalize_telegram_photo` of images made here (each format, the size limits, broken bytes): the error, or the size of
  the JPEG made (its bytes are Pillow's and are not compared). The big ones are kept as their size: the replay draws them again.

`crates/ax-telegram/tests/channel_helpers.rs` replays them.

    python tools/parity/gen_channel_helpers_vectors.py            # rewrite the cases
    python tools/parity/gen_channel_helpers_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import base64
import io
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "channel_helpers_cases.json"

from PIL import Image  # noqa: E402
from telethon import types  # noqa: E402
from telethon.tl import custom  # noqa: E402

from telegram_archive.core import channel_index_state as cis  # noqa: E402
from telegram_archive.core.channel_sync import has_change_info_permission, normalize_telegram_photo  # noqa: E402
from telegram_archive.core.telegram_identity import canonical_peer_id  # noqa: E402

PEERS = [
    ("peer_channel", 5), ("peer_channel", 1234567890), ("peer_channel", 9999999999), ("peer_channel", -1001234567890),
    ("peer_chat", 7), ("peer_chat", 9999999999), ("peer_chat", -7), ("peer_user", 9), ("peer_user", 6000000000),
    ("input_peer_channel", 42), ("input_peer_chat", 42), ("input_peer_user", 42),
    ("channel", 1234567890), ("chat", 77), ("user", 123),
]


def telethon_peer(kind, n):
    return {
        "peer_channel": lambda: types.PeerChannel(n), "peer_chat": lambda: types.PeerChat(n), "peer_user": lambda: types.PeerUser(n),
        "input_peer_channel": lambda: types.InputPeerChannel(n, 0), "input_peer_chat": lambda: types.InputPeerChat(n),
        "input_peer_user": lambda: types.InputPeerUser(n, 0),
        "channel": lambda: types.Channel(id=n, title="c", photo=types.ChatPhotoEmpty(), date=None),
        "chat": lambda: types.Chat(id=n, title="c", photo=types.ChatPhotoEmpty(), participants_count=1, date=None, version=1),
        "user": lambda: types.User(id=n),
    }[kind]()


def peers() -> list:
    out = [{"kind": k, "id": n, "answer": canonical_peer_id(telethon_peer(k, n))} for k, n in PEERS]
    for raw in [-1001234567890, 0, 12, " -1005 ", "abc", "", "  "]:
        out.append({"kind": "raw", "raw": raw, "answer": canonical_peer_id(raw)})
    out.append({"kind": "none", "answer": canonical_peer_id(None)})
    return out


def rights(change_info):
    return types.ChatAdminRights(change_info=change_info)


def permissions() -> list:
    chat = False  # ParticipantPermissions(participant, is_chat): False for a channel or supergroup, as get_permissions gives
    cases = [
        ("none", None, {}),
        ("creator", types.ChannelParticipantCreator(user_id=1, admin_rights=rights(False)), {"creator": True}),
        ("admin who may change the info", types.ChannelParticipantAdmin(user_id=1, promoted_by=2, date=None, admin_rights=rights(True)),
         {"admin_change_info": True}),
        ("admin who may not", types.ChannelParticipantAdmin(user_id=1, promoted_by=2, date=None, admin_rights=rights(False)),
         {"admin_change_info": False}),
        ("member", types.ChannelParticipant(user_id=1, date=None), {}),
        ("banned", types.ChannelParticipantBanned(peer=types.PeerUser(1), kicked_by=2, date=None,
                                                  banned_rights=types.ChatBannedRights(until_date=None)), {}),
        ("permissions of the creator", custom.ParticipantPermissions(types.ChannelParticipantCreator(user_id=1, admin_rights=rights(False)), chat),
         {"creator": True, "change_info": True}),
        ("permissions of an admin who may", custom.ParticipantPermissions(
            types.ChannelParticipantAdmin(user_id=1, promoted_by=2, date=None, admin_rights=rights(True)), chat),
         {"change_info": True}),
        ("permissions of an admin who may not", custom.ParticipantPermissions(
            types.ChannelParticipantAdmin(user_id=1, promoted_by=2, date=None, admin_rights=rights(False)), chat),
         {"change_info": False}),
        ("permissions of a member", custom.ParticipantPermissions(types.ChannelParticipant(user_id=1, date=None), chat),
         {"change_info": False}),
        ("permissions of an admin of a small group", custom.ParticipantPermissions(
            types.ChatParticipantAdmin(user_id=1, inviter_id=2, date=None), True), {"change_info": True}),
    ]
    class Both:  # a direct change_info flag wins over the admin rights beside it
        change_info = False
        admin_rights = rights(True)

    cases.append(("a direct flag over the admin rights", Both(), {"change_info": False, "admin_change_info": True}))
    return [{"name": name, "given": given, "answer": has_change_info_permission(p)} for name, p, given in cases]


STATES = [
    {},
    {"version": 1, "index_version": 2, "record_count": 10, "highest_message_id": 99, "complete": True, "dirty": False, "indexed_at": 1000.0},
    {"version": 1, "index_version": 2, "record_count": 10, "highest_message_id": 99, "complete": True, "dirty": True, "indexed_at": 1000.0},
    {"version": 1, "index_version": 2, "record_count": 10, "highest_message_id": 99, "complete": False, "dirty": False, "indexed_at": 1000.0},
    {"version": 2, "index_version": 2, "complete": True, "indexed_at": 1000.0},
    {"version": 1, "index_version": 1, "complete": True, "indexed_at": 1000.0},
    {"version": 1, "index_version": 2, "complete": True, "indexed_at": 0},
    {"version": 1, "index_version": 2, "complete": True, "dirty": False, "indexed_at": 1000.5, "record_count": "7"},
    {"version": True, "index_version": 2.0, "complete": 1, "dirty": 0, "indexed_at": 1000.0},
]


def index() -> dict:
    checks = []
    for state in STATES:
        for now, max_age in [(1000.0, 300), (1300.0, 300), (1300.5, 300), (1301.0, 300), (999.0, 300), (1100.0, 0), (1100.0, -5), (1000.0, -5)]:
            checks.append({"state": state, "now": now, "max_age": max_age,
                           "freshness": cis.freshness(state, now=now, max_age=max_age),
                           "status": cis.status(state, now=now, max_age=max_age)})

    class Db:
        def __init__(self):
            self.rows = {}

        def set_setting(self, key, value):
            self.rows[key] = value

        def setting(self, key, default=None):
            return self.rows.get(key, default)

    saves = []
    for args in [dict(record_count=5, highest_message_id=80), dict(record_count=-3, highest_message_id=-1, complete=False, dirty=True),
                 dict(record_count=0, highest_message_id=0, indexed_at=1234.5)]:
        db = Db()
        written = cis.save_state(db, -1001234567890, indexed_at=args.pop("indexed_at", 2000.0), **args)
        saves.append({"args": args, "key": list(db.rows)[0], "state": written, "loaded": cis.load_state(db, -1001234567890)})
    loads = []
    for stored in [None, "{\"a\": 1}", "not json", "[1, 2]", 5, {"b": 2}]:
        db = Db()
        if stored is not None:
            db.rows[cis.state_key(7)] = stored
        loads.append({"stored": stored, "loaded": cis.load_state(db, 7)})
    return {"keys": [[c, cis.state_key(c)] for c in [7, "-1001234567890", -5]], "checks": checks, "saves": saves, "loads": loads,
            "default_max_age": cis.DEFAULT_FRESHNESS_SECONDS}


def image(fmt, size, mode="RGB") -> bytes:
    out = io.BytesIO()
    picture = Image.new(mode, size, (200, 30, 60) if mode == "RGB" else (200, 30, 60, 128))
    picture.save(out, format=fmt)
    return out.getvalue()


def photos() -> list:
    made = [
        ("png", image("PNG", (40, 30))), ("jpeg", image("JPEG", (40, 30))), ("webp", image("WEBP", (40, 30))),
        ("gif", image("GIF", (40, 30))), ("png with alpha", image("PNG", (20, 20), "RGBA")), ("bmp", image("BMP", (40, 30))),
        ("tiff", image("TIFF", (40, 30))), ("12000 wide", image("PNG", (12000, 2))), ("12001 wide", image("PNG", (12001, 2))),
        ("40 megapixels", image("PNG", (8000, 5000))), ("over 40 megapixels", image("PNG", (8001, 5000))),
        ("empty", b""), ("not an image", b"hello, not an image"), ("a cut PNG", image("PNG", (40, 30))[:60]),
    ]
    out = []
    for name, raw in made:
        try:
            jpeg = normalize_telegram_photo(raw)
            with Image.open(io.BytesIO(jpeg)) as back:
                answer = {"format": back.format, "size": list(back.size), "mode": back.mode}
        except ValueError as exc:
            answer = {"error": str(exc)}
        given = {"bytes": base64.b64encode(raw).decode()}
        if len(raw) > 4096 and name not in ("bmp", "tiff"):  # the big ones are drawn again by the replay: a PNG of one colour
            with Image.open(io.BytesIO(raw)) as probe:
                given = {"png": list(probe.size)}
        out.append({"name": name, **given, "answer": answer})
    return out


def build() -> str:
    return json.dumps({"peers": peers(), "permissions": permissions(), "index": index(), "photos": photos()}, indent=1, sort_keys=True) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text() != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_channel_helpers_vectors.py")
        print("up to date")
        return
    OUT.write_text(text)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
