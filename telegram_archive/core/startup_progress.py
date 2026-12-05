"""A line on stdout every few seconds while the application starts, naming what it is doing.

The desktop shell stops a backend that has been silent for 90 s. A start that is only slow (a big database on a slow disk) is not stuck, and killing it
at 90 s made the app impossible to open: every attempt was cut off and began again. With these lines the shell can tell the two apart, and when a start
is stopped anyway the lines say where it was. The same lines go to logs/startup-progress.log, which the log bundle collects.
"""
from __future__ import annotations

import threading
import time

BEAT_SECONDS = 5.0
_state = {"label": "starting", "since": time.monotonic()}
_done = threading.Event()
_started = threading.Event()


def set_label(label: str) -> None:
    """Say what the application is doing now (a short phrase)."""
    _state["label"] = str(label)
    _state["since"] = time.monotonic()


def done() -> None:
    _done.set()


def start(log_path=None, beat_seconds: float = BEAT_SECONDS) -> threading.Thread | None:
    """Start the beat (once). It ends when `done()` is called."""
    if _started.is_set():
        return None
    _started.set()
    t0 = time.monotonic()

    def _run() -> None:
        fh = None
        try:
            if log_path is not None:
                fh = open(log_path, "w", encoding="utf-8")
        except OSError:
            fh = None
        while not _done.wait(beat_seconds):
            line = f"  still starting: {_state['label']} ({time.monotonic() - _state['since']:.0f} s in this step, {time.monotonic() - t0:.0f} s since the start)"
            try:
                print(line, flush=True)
            except Exception:
                pass
            if fh is not None:
                try:
                    fh.write(time.strftime("%H:%M:%S ") + line.strip() + "\n")
                    fh.flush()
                except OSError:
                    pass
        if fh is not None:
            try:
                fh.write(time.strftime("%H:%M:%S ") + f"started in {time.monotonic() - t0:.1f} s\n")
                fh.close()
            except OSError:
                pass

    th = threading.Thread(target=_run, name="startup-progress", daemon=True)
    th.start()
    return th
