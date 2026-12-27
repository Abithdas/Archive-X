"""Record the Media Manager runner's view of the app (`core/media_deps.py`: `summary_lines`; `media_manager/runner.py`:
`MediaManagerRunner._load_module` and `_diagnose_source`), for `ax_telegram::runner_host`.

- `summary`: the real `summary_lines` over made-up preflights.
- `load`: the real `_load_module`, with a stand-in preflight and a stand-in manager module whose `configure` records what it is
  given (the thumbnails reason and the startup errors), and the `PATH` it leaves.
- `diagnose`: the real `_diagnose_source` over stand-in messages (an error raised part way through when the case asks), with what it
  printed and logged.
`crates/ax-telegram/tests/runner_host.rs` replays them.

    python tools/parity/gen_runner_host_vectors.py            # rewrite the cases
    python tools/parity/gen_runner_host_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import contextlib
import json
import os
import sys
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-telegram" / "tests" / "runner_host_cases.json"

from telegram_archive.core import media_deps  # noqa: E402
from telegram_archive.engines import media_utils  # noqa: E402
from telegram_archive.media_manager import runner  # noqa: E402

missing = object()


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


def dep(ok, error="", version=None):
    return {"ok": ok, "error": error, "version": version}


def pre(telethon=True, av=True, pillow=True, cryptg=True, ffmpeg="/usr/bin/ffmpeg", ffprobe="/usr/bin/ffprobe", thumbs=None, drop=()):
    p = {"python": "/opt/py/bin/python3", "telethon": dep(telethon, "" if telethon else "No module named 'telethon'", "1.36" if telethon else None),
         "av": dep(av, "" if av else "DLL load failed", "12.0" if av else None),
         "pillow": dep(pillow, "" if pillow else "No module named 'PIL'", "11.1" if pillow else None),
         "cryptg": {**dep(cryptg, "" if cryptg else "No module named 'cryptg'", "0.4" if cryptg else None), "optional": True},
         "ffmpeg": {"ok": bool(ffmpeg), "path": ffmpeg or ""}, "ffprobe": {"ok": bool(ffprobe), "path": ffprobe or ""},
         "thumbnails_ok": bool(telethon and pillow and (av or ffmpeg)) if thumbs is None else thumbs,
         "install_command": '"/opt/py/bin/python3" -m pip install -r "/app/requirements.txt"'}
    for k in drop:
        p.pop(k, None)
    return p


PREFLIGHTS = [
    ("all present", pre()),
    ("no PyAV", pre(av=False)),
    ("no Pillow, no PyAV", pre(av=False, pillow=False)),
    ("no Telethon", pre(telethon=False)),
    ("nothing", pre(telethon=False, av=False, pillow=False, cryptg=False, ffmpeg=None, ffprobe=None)),
    ("no cryptg", pre(cryptg=False)),
    ("no cryptg entry", pre(drop=("cryptg",))),
    ("cryptg of no answer", {**pre(), "cryptg": {"ok": None, "error": "", "version": None}}),
    ("no FFmpeg", pre(ffmpeg=None)),
    ("a version-less dependency shows its path", {**pre(), "pillow": {"ok": True, "error": "", "version": None, "path": "/site/PIL"}}),
    ("thumbnails off without Telethon only", pre(telethon=False, thumbs=False)),
    ("FFmpeg in a folder already on PATH", pre(ffmpeg="/opt/ff/bin/ffmpeg", ffprobe="/opt/ff/bin/ffprobe")),
    ("FFmpeg and FFprobe in two new folders", pre(ffmpeg="/opt/a//ffmpeg", ffprobe="/b/ffprobe")),
    ("a bare tool name", pre(ffmpeg="ffmpeg", ffprobe="/ffprobe")),
    ("a version before the path", {**pre(), "ffmpeg": {"ok": True, "path": "/usr/bin/ffmpeg", "version": "6.1"}}),
    ("present with no version or path", {**pre(), "cryptg": {"ok": True, "error": "", "version": None}}),
]


def run_load(name, p):
    seen = {}

    class Mod:
        def configure(self, **kw):
            seen.update(reason=kw["thumbnails_unavailable_reason"], startup_errors=kw["startup_errors"], pillow=kw["pillow"] is not None)

    r = runner.MediaManagerRunner()
    r._module = Mod()
    env = {"PATH": "/usr/local/bin:/opt/ff/bin:/usr/bin"}
    with patched(media_deps, preflight=lambda: p), patched(os, environ=env):
        r._load_module()
    return {"name": name, "preflight": p, "summary": media_deps.summary_lines(p), "path_before": "/usr/local/bin:/opt/ff/bin:/usr/bin",
            "path": env["PATH"], **seen}


def msg(kind, w=0, h=0):
    return {"kind": kind, "w": w, "h": h}


V, F, I, O, T = "video", "file", "image", "other", "text"
DIAG = [
    {"name": "empty channel", "messages": []},
    {"name": "no videos", "messages": [msg(I), msg(T), msg(O)]},
    {"name": "files only, VIDEO asked", "messages": [msg(F, 1080, 1920), msg(F, 0, 0)], "mode": "VIDEO"},
    {"name": "native only, FILE asked", "messages": [msg(V, 1920, 1080)], "mode": "FILE"},
    {"name": "no portrait", "messages": [msg(V, 1920, 1080), msg(V, 0, 500), msg(F, 1000, 1000)], "mode": "VIDEO"},
    {"name": "any orientation", "messages": [msg(V, 1080, 1920), msg(F, 1080, 1920)], "mode": "VIDEO", "any": True},
    {"name": "portrait but none matched", "messages": [msg(V, 1080, 1920), msg(F, 1080, 1920)], "mode": "FILE"},
    {"name": "an error part way", "messages": [msg(V), msg(I)], "error_at": 1},
    {"name": "an error at once", "messages": [], "error_at": 0},
    {"name": "no database", "messages": [msg(V, 10, 20)], "db": False},
    {"name": "a username, no title", "messages": [msg(V)], "title": None, "username": "chan_u"},
    {"name": "no id", "messages": [msg(V)], "id": "none"},
    {"name": "many messages", "messages": [msg(T)] * 1234 + [msg(V, 1, 2)] * 1001, "mode": "VIDEO"},
    {"name": "fifty thousand messages", "messages": [msg(T)] * 50000, "mode": "VIDEO"},
    {"name": "more than fifty thousand messages", "messages": [msg(T)] * 49999 + [msg(V, 1, 2)] * 2, "mode": "VIDEO"},
    {"name": "a width but no height", "messages": [msg(V, 500, 0)], "mode": "VIDEO"},
    {"name": "files only, FILE asked", "messages": [msg(F, 1920, 1080)], "mode": "FILE"},
]


def run_diag(spec):
    events = []
    r = runner.MediaManagerRunner()
    r._print = lambda *a, **k: events.append(["print", " ".join(str(x) for x in a)])
    r._module = SimpleNamespace(get_video_dimensions=lambda m: (m.w, m.h, 0))
    r.db = SimpleNamespace(log=lambda text, level="INFO": events.append(["log", text, level])) if spec.get("db", True) else None
    msgs = [SimpleNamespace(kind=m["kind"], video=m["kind"] == V, media=m["kind"] != T, w=m["w"], h=m["h"]) for m in spec["messages"]]

    class Client:
        async def iter_messages(self, source, limit=None):
            for i, m in enumerate(msgs[:limit]):
                if spec.get("error_at") == i:
                    raise ConnectionError("Connection to Telegram failed")
                yield m
            if spec.get("error_at") == len(msgs):
                raise ConnectionError("Connection to Telegram failed")

    src = {"title": spec.get("title", "Source"), "username": spec.get("username")}
    if spec.get("id") != "none":
        src["id"] = 5001
    source = SimpleNamespace(**src)
    with patched(media_utils, is_video_message=lambda m: m.kind in (V, F), is_image_message=lambda m: m.kind == I):
        asyncio.run(r._diagnose_source(Client(), source, spec.get("mode", "VIDEO"), spec.get("any", False)))
    out = {k: v for k, v in spec.items() if k != "messages"}
    out["messages"] = compact(spec["messages"])
    return {**out, "events": events}


def compact(messages):
    """Runs of the same message as [count, message]."""
    out = []
    for m in messages:
        if out and out[-1][1] == m:
            out[-1][0] += 1
        else:
            out.append([1, m])
    return out


def build() -> str:
    data = {"load": [run_load(n, p) for n, p in PREFLIGHTS], "diagnose": [run_diag(c) for c in DIAG]}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_runner_host_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
