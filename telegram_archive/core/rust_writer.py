"""The writes Python hands to Rust while the front door runs (rule 5 of docs/rust-migration-plan.md: one owner per table).

A table Rust owns is written by `ax_db` code only. While the front door runs, Python's own writes to such a table go to one long-lived
`ax-server tool serve` process (a line on a pipe per write, instead of a process start), which applies them with the same Rust code the
front door uses. Without the front door, or when the tool cannot answer, Python writes the row itself, so nothing the user did is lost,
and records why (`<event>`, at WARN).
"""
from __future__ import annotations

import json
import os
import queue
import subprocess
import threading
from typing import Any, Callable

from .swallowed import note as _swallowed_note

# Long enough for a write that waits on SQLite's busy timeout (5 s), short enough that a stuck tool does not hold a request for long.
TIMEOUT = 15.0


def front_door_tool() -> str | None:
    """The Rust tool, when the front door runs in front of this server (it sets the shared key)."""
    if not os.getenv("ARCHIVE_X_PROXY_KEY", "").strip():
        return None
    from .rust_shadow import rust_tool
    return rust_tool()


class _Server:
    def __init__(self):
        self.lock = threading.Lock()
        self.proc: subprocess.Popen | None = None
        self.exe = ""
        self.answers: queue.Queue = queue.Queue()

    def _start(self, exe: str) -> None:
        self.proc = subprocess.Popen([exe, "tool", "serve"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                     creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
        self.exe = exe
        self.answers = queue.Queue()
        out, answers = self.proc.stdout, self.answers

        def read():
            for raw in iter(out.readline, b""):
                answers.put(raw)
            answers.put(None)   # the process ended

        threading.Thread(target=read, name="rust-writer", daemon=True).start()

    def stop(self) -> None:
        proc, self.proc = self.proc, None
        if proc is not None:
            try:
                proc.kill()
                proc.wait(timeout=5)
            except Exception:
                _swallowed_note("rust_writer.stop")

    def call(self, exe: str, name: str, request: dict, timeout: float) -> dict | None:
        line = (json.dumps({"tool": name, "request": request}) + "\n").encode("utf-8")
        with self.lock:
            for attempt in (1, 2):   # a process that ended (or was never started) is started again once
                if self.proc is None or self.proc.poll() is not None or self.exe != exe:
                    self.stop()
                    self._start(exe)
                try:
                    self.proc.stdin.write(line)
                    self.proc.stdin.flush()
                except OSError:
                    self.stop()
                    continue
                try:
                    raw = self.answers.get(timeout=timeout)
                except queue.Empty:
                    self.stop()   # a stuck tool: the next call starts a fresh one; this write is the caller's
                    return None
                if raw is None:
                    self.stop()
                    if attempt == 1:
                        continue
                    return None
                try:
                    return json.loads(raw.decode("utf-8", "replace"))
                except ValueError:
                    self.stop()
                    return None
            return None


_SERVER = _Server()


def call(name: str, request: dict, timeout: float = TIMEOUT) -> dict | None:
    """The tool's JSON answer through the long-lived process, or None when there is no tool or it gave none."""
    exe = front_door_tool()
    if not exe:
        return None
    return _SERVER.call(exe, name, request, timeout)


def write(db: Any, tool: str, change: dict, apply_here: Callable[[Any, dict], Any], event: str) -> Any:
    """One write to a table Rust owns: through the tool while the front door runs, here otherwise (or when the tool fails, logged).

    `apply_here(conn, change)` is the same write in Python, run under the database lock and committed; its result and the tool's
    `result` have the same shape."""
    if front_door_tool():
        try:
            answer = call(tool, {"db": str(db.path), **change})
            if isinstance(answer, dict) and answer.get("ok"):
                return answer.get("result")
            why = f"{(answer or {}).get('kind')}: {(answer or {}).get('error')}" if answer else "no answer"
        except Exception as exc:
            why = f"{type(exc).__name__}: {exc}"
        try:
            from .diagnostics import record_event
            record_event(event=event, level="WARN", message=f"The {change.get('op')} write was made by the Python code instead: {why}"[:600])
        except Exception:
            _swallowed_note("rust_writer.write.record_event")
    with db.lock:
        out = apply_here(db.conn, change)
        db.conn.commit()
    return out
