"""Record the media manager's console and state files (`media_manager/telegram_media_manager.py`: `load_json`, `save_json`,
`ask_yes_no`, `load_channel_catalog`, `print_channel_catalog`, `choose_channel_from_catalog`, `choose_channel`, `print_main_menu`,
`main`, `candidate_session_paths`, `is_photo_message`, `source_thumbnail_name`) for `ax_telegram::manager_console`.

State files are read and written in a temporary folder (its path recorded as `<root>`), the terminal and Telegram are stand-ins, and
every line, question, pause and log row is recorded.

`crates/ax-telegram/tests/manager_console.rs` replays them.

    python tools/parity/gen_manager_console_vectors.py            # rewrite the cases
    python tools/parity/gen_manager_console_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import asyncio
import builtins
import contextlib
import json
import os
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "manager_console_cases.json"

from telegram_archive.core import encrypted_files  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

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


def terminal(calls, answers):
    answers = list(answers)

    def inp(prompt=""):
        calls.append(["input", prompt])
        if not answers:
            raise KeyboardInterrupt
        return answers.pop(0)
    return dict(input=inp, print=lambda *a, **k: calls.append(["print", " ".join(str(x) for x in a)]))


def raise_(spec):
    raise (getattr(builtins, spec["class"], None) or type(spec["class"], (Exception,), {}))(spec["text"])


# ----- state files ----------------------------------------------------------------------------------------------------------------

def snapshot(root):
    files = {}
    for p in sorted(root.rglob("*")):
        rel = p.relative_to(root).as_posix()
        files[rel] = None if p.is_dir() else p.read_bytes().decode("utf-8", "replace")
    return files


def run_state(case):
    calls = []
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        for name, spec in case.get("files", {}).items():
            p = root / name
            p.parent.mkdir(parents=True, exist_ok=True)
            if spec.get("dir"):
                p.mkdir()
            else:
                p.write_bytes(bytes.fromhex(spec["hex"]) if "hex" in spec else spec["text"].encode("utf-8"))
            if "mtime" in spec:
                os.utime(p, (spec["mtime"], spec["mtime"]))
        db = SimpleNamespace(log=lambda text, level: calls.append(["db_log", text.replace(str(root), "<root>"), level])) if case.get("db", True) else None
        path = root / case["path"]

        def read_json(p, purpose, default):
            calls.append(["read_config", str(p).replace(str(root), "<root>")])
            return {"from": "vault"}

        def write_json(p, data, purpose):
            calls.append(["write_config", str(p).replace(str(root), "<root>"), data])

        with patched(t, MEDIA_MANAGER_DB=db, CONFIG_FILE=root / "config.json", print=lambda *a, **k: calls.append(["print", " ".join(str(x) for x in a).replace(str(root), "<root>")])), \
                patched(t.time, sleep=lambda s: calls.append(["sleep", s])), \
                patched(encrypted_files, read_json=read_json, write_json=write_json):
            try:
                if case["op"] == "load":
                    result = {"ok": t.load_json(path, case.get("default", {}))}
                else:
                    t.save_json(path, case["data"])
                    result = {"ok": None}
            except BaseException as exc:  # noqa: BLE001
                result = {"error": [type(exc).__name__, str(exc).replace(str(root), "<root>")]}
        after = snapshot(root)
    for c in calls:
        if c[0] == "db_log" and "JSONDecodeError" in c[1]:
            c[1] = c[1].split("JSONDecodeError")[0] + "JSONDecodeError"
    if "data" in case:
        case = {**case, "data_text": json.dumps(case["data"], ensure_ascii=False)}
    return {**case, "calls": calls, "result": result, "after": after}


STATE = [
    {"label": "no file", "op": "load", "path": "s.json", "default": {"d": 1}},
    {"label": "the file", "op": "load", "path": "s.json", "files": {"s.json": {"text": '{"a": [1, 2]}'}}},
    {"label": "a newer sidecar", "op": "load", "path": "s.json", "files": {"s.json": {"text": '{"a": 1}', "mtime": 1000}, "s.json.latest": {"text": '{"a": 2}', "mtime": 2000}}},
    {"label": "an older sidecar", "op": "load", "path": "s.json", "files": {"s.json": {"text": '{"a": 1}', "mtime": 3000}, "s.json.latest": {"text": '{"a": 2}', "mtime": 2000}}},
    {"label": "equal times", "op": "load", "path": "s.json", "files": {"s.json": {"text": '{"a": 1}', "mtime": 2000}, "s.json.latest": {"text": '{"a": 2}', "mtime": 2000}}},
    {"label": "a broken newer sidecar", "op": "load", "path": "s.json", "files": {"s.json": {"text": '{"a": 1}', "mtime": 1000}, "s.json.latest": {"text": "{", "mtime": 2000}}},
    {"label": "a sidecar alone", "op": "load", "path": "s.json", "files": {"s.json.latest": {"text": '[3]'}}},
    {"label": "a broken file", "op": "load", "path": "s.json", "default": None, "files": {"s.json": {"text": "nope"}}},
    {"label": "a broken file without a database", "op": "load", "path": "s.json", "db": False, "files": {"s.json": {"text": "nope"}}},
    {"label": "a file that is not text", "op": "load", "path": "s.json", "files": {"s.json": {"hex": "ff fe 00"}}},
    {"label": "a broken continuation", "op": "load", "path": "s.json", "files": {"s.json": {"hex": "7b e2 28 a1"}}},
    {"label": "a stray continuation byte", "op": "load", "path": "s.json", "files": {"s.json": {"hex": "7b 80"}}},
    {"label": "a cut character", "op": "load", "path": "s.json", "files": {"s.json": {"hex": "7b 22 e2 82"}}},
    {"label": "a cut start", "op": "load", "path": "s.json", "files": {"s.json": {"hex": "7b 22 e2"}}},
    {"label": "a file without a suffix", "op": "load", "path": "state", "files": {"state.latest": {"text": '{"x": true}'}}},
    {"label": "the settings file", "op": "load", "path": "config.json", "files": {"config.json": {"text": "sealed", "mtime": 1000}, "config.json.latest": {"text": "sealed", "mtime": 2000}}},
    {"label": "the settings file, equal times", "op": "load", "path": "config.json", "files": {"config.json": {"text": "a", "mtime": 1000}, "config.json.latest": {"text": "b", "mtime": 1000}}},
    {"label": "no settings file", "op": "load", "path": "config.json", "default": {"none": 1}},
    {"label": "save", "op": "save", "path": "s.json", "data": {"b": [1, {"c": "é"}], "a": {}, "f": 1.5, "e": []}},
    {"label": "save over a file and its sidecar", "op": "save", "path": "s.json", "data": [1],
     "files": {"s.json": {"text": "old"}, "s.json.latest": {"text": "older"}}},
    {"label": "save while the file is held", "op": "save", "path": "s.json", "data": {"held": True}, "files": {"s.json": {"dir": True}}},
    {"label": "save into a missing folder", "op": "save", "path": "gone/s.json", "data": {"a": 1}},
    {"label": "save into a missing folder without a database", "op": "save", "path": "gone/s.json", "data": {"a": 1}, "db": False},
    {"label": "save the settings", "op": "save", "path": "config.json", "data": {"api_id": 1}},
]


# ----- questions, channels, menu --------------------------------------------------------------------------------------------------

def dialog(spec):
    if spec is None:
        return SimpleNamespace(entity=None, name="x")
    entity = SimpleNamespace(id=spec["id"], broadcast=spec.get("broadcast", True), title=spec.get("title"), username=spec.get("username"))
    return SimpleNamespace(entity=entity, name=spec.get("name"))


DIALOGS = [{"id": 30, "title": "beta"}, {"id": 10, "title": "Alpha", "username": "alpha"}, {"id": 20, "title": "alpha"}, None,
           {"id": 40, "title": "Group", "broadcast": False}, {"id": 10, "title": "dup"}, {"id": 0, "title": "zero"},
           {"id": 50, "title": None, "name": "From the dialog"}, {"id": 60, "title": "", "name": ""}, {"id": 70, "title": "Straße"},
           {"id": 80, "title": "STRASSE"}, {"id": 90, "title": "Zed", "username": ""}]


def run_console(case):
    calls = []
    term = terminal(calls, case.get("answers", []))
    entities = case.get("entities", {})

    class Client:
        async def get_dialogs(self, limit=None):
            calls.append(["get_dialogs"])
            return [dialog(d) for d in case.get("dialogs", DIALOGS)]

        async def get_entity(self, text):
            calls.append(["get_entity", text])
            spec = entities.get(text)
            if spec is None or "class" in spec:
                raise_(spec or {"class": "ValueError", "text": f'Cannot find any entity corresponding to "{text}"'})
            return SimpleNamespace(**spec)

    ran = []

    def entry(name):
        async def go(**kw):
            ran.append(name)
        return go

    with patched(t, **term, APP_VERSION="9.9", telegram_transfer_job_main=entry("Transfer"), duplicate_finder_main=entry("Duplicate"),
                 channel_cleanup_job_main=entry("Cleanup")):
        try:
            op = case["op"]
            if op == "ask":
                result = t.ask_yes_no(case["prompt"], default=case["default"])
            elif op == "catalog":
                cat = asyncio.run(t.load_channel_catalog(Client()))
                result = [{k: v for k, v in item.items() if k != "entity"} for item in cat]
                t.print_channel_catalog(cat, blocked_ids=case.get("blocked"), source_id=case.get("source"))
            elif op == "choose":
                cat = asyncio.run(t.load_channel_catalog(Client()))
                got = asyncio.run(t.choose_channel_from_catalog(Client(), cat, case["role"], blocked_ids=case.get("blocked"),
                                                                source_id=case.get("source"), show_catalog=case.get("show", True)))
                result = {"id": got.id, "title": getattr(got, "title", None), "username": getattr(got, "username", None)}
            elif op == "choose_channel":
                got = asyncio.run(t.choose_channel(Client(), case["role"], exclude_id=case.get("exclude_id"), exclude_ids=case.get("exclude_ids")))
                result = {"id": got.id, "title": getattr(got, "title", None), "username": getattr(got, "username", None)}
            else:
                asyncio.run(t.main())
                result = ran[0] if ran else None
            result = {"ok": result}
        except BaseException as exc:  # noqa: BLE001
            result = {"error": [type(exc).__name__, str(exc)]}
    return {**case, "calls": calls, "result": result}


CONSOLE = [
    {"label": "ask, default no", "op": "ask", "prompt": "Proceed?", "default": False, "answers": [""]},
    {"label": "ask, default yes", "op": "ask", "prompt": "Go?", "default": True, "answers": ["  "]},
    {"label": "ask, until answered", "op": "ask", "prompt": "Go?", "default": True, "answers": ["maybe", " YES ", "n"]},
    {"label": "ask, no", "op": "ask", "prompt": "Go?", "default": True, "answers": ["No"]},
    {"label": "ask, stopped", "op": "ask", "prompt": "Go?", "default": True, "answers": ["x"]},
    {"label": "the catalog", "op": "catalog", "blocked": [10, 30], "source": 30},
    {"label": "the catalog, nothing blocked", "op": "catalog"},
    {"label": "the catalog, blocked without a source", "op": "catalog", "blocked": [20]},
    {"label": "no channels", "op": "catalog", "dialogs": [None, {"id": 1, "broadcast": False}]},
    {"label": "choose by number", "op": "choose", "role": "Source", "answers": ["", "99", "0", "3"]},
    {"label": "choose a blocked number", "op": "choose", "role": "Destination", "blocked": [10, 20], "source": 10, "show": False,
     "answers": ["2", "3", "007"]},
    {"label": "choose by name", "op": "choose", "role": "trash", "blocked": [5], "source": 5,
     "entities": {"@src": {"id": 5, "title": "S"}, "@other": {"id": 6, "title": "T"}, "@bad": {"class": "RuntimeError", "text": "flood"}},
     "answers": ["@nobody", "@bad", "@src", "@other"]},
    {"label": "choose by name, already chosen", "op": "choose", "role": "trash", "blocked": [6],
     "entities": {"@o": {"id": 6, "title": "T"}, "@u": {"id": 7, "title": None, "username": "uu"}}, "answers": ["@o", "@u"]},
    {"label": "choose by name without names", "op": "choose", "role": "trash", "entities": {"@n": {"id": 8, "title": "", "username": None}}, "answers": ["@n"]},
    {"label": "choose, stopped", "op": "choose", "role": "Source", "entities": {"@k": {"class": "KeyboardInterrupt", "text": ""}}, "answers": ["@k"]},
    {"label": "the older choice", "op": "choose_channel", "role": "DEST", "exclude_id": 10, "exclude_ids": [20], "answers": ["2", "3", "1"]},
    {"label": "the older choice, nothing excluded", "op": "choose_channel", "role": "DEST", "answers": ["1"]},
    {"label": "the menu", "op": "menu", "answers": ["9", " transfer "]},
    {"label": "the menu, duplicates", "op": "menu", "answers": ["d"]},
    {"label": "the menu, cleanup", "op": "menu", "answers": ["3"]},
    {"label": "the menu, exit", "op": "menu", "answers": ["x", " 0"]},
]


def run_misc():
    out = {"photo": [], "thumb": []}
    for has in (None, object(), 0):
        out["photo"].append(t.is_photo_message(SimpleNamespace(photo=has)))
    out["photo"].append(t.is_photo_message(None))
    for msg in (SimpleNamespace(file=SimpleNamespace(name="a.jpg")), SimpleNamespace(file=SimpleNamespace(name=None)), SimpleNamespace(file=None)):
        out["thumb"].append(t.source_thumbnail_name(msg))
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        sessions = []
        for a, b in (("s", "legacy"), ("s", "s"), ("S", "s"), ("x/../s", "s")):
            with patched(t, SESSION_FILE=root / a, LEGACY_SESSION_FILE=root / b):
                sessions.append([str(p).replace(str(root), "<root>") for p in t.candidate_session_paths()])
        out["sessions"] = sessions
    return out


def build() -> str:
    data = {"state": [run_state(c) for c in STATE], "console": [run_console(c) for c in CONSOLE], "dialogs": DIALOGS, "misc": run_misc()}
    return json.dumps(data, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_manager_console_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
