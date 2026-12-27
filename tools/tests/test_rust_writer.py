"""The long-lived `ax-server tool serve` process the Rust-owned writes go through (core/rust_writer.py): one process for many writes,
started again when it has ended, and given up on (so the caller writes itself) when it does not answer."""
import os
import stat
import sys
import time
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[2]
EXE = max((p for p in (ROOT / "target" / "release" / "ax-server", ROOT / "target" / "debug" / "ax-server") if p.is_file()),
          key=lambda p: p.stat().st_mtime, default=None)


@pytest.fixture()
def writer(monkeypatch):
    from telegram_archive.core import rust_writer
    monkeypatch.setenv("ARCHIVE_X_PROXY_KEY", "0123456789abcdef0123456789abcdef")
    server = rust_writer._Server()
    monkeypatch.setattr(rust_writer, "_SERVER", server)
    yield rust_writer, server
    server.stop()


@pytest.mark.skipif(EXE is None, reason="build ax-server first (cargo build -p ax-server)")
def test_one_process_serves_many_writes_and_is_started_again_when_it_ends(writer, monkeypatch):
    rust_writer, server = writer
    monkeypatch.setenv("ARCHIVE_X_RUST_TOOL", str(EXE))
    assert rust_writer.call("nope", {})["kind"] == "internal"
    pid = server.proc.pid
    for _ in range(20):
        assert rust_writer.call("nope", {})["kind"] == "internal"
    assert server.proc.pid == pid, "the same process answered every call"
    server.proc.kill()
    server.proc.wait()
    assert rust_writer.call("nope", {})["kind"] == "internal"
    assert server.proc.pid != pid


@pytest.mark.skipif(sys.platform == "win32", reason="the stand-in tool is a shell script")
def test_a_tool_that_does_not_answer_is_given_up_on(writer, monkeypatch, tmp_path):
    rust_writer, server = writer
    stuck = tmp_path / "stuck-tool"
    stuck.write_text("#!/bin/sh\nexec sleep 30\n")
    stuck.chmod(stuck.stat().st_mode | stat.S_IEXEC)
    monkeypatch.setenv("ARCHIVE_X_RUST_TOOL", str(stuck))
    started = time.monotonic()
    assert rust_writer.call("play", {}, timeout=0.5) is None
    assert time.monotonic() - started < 5
    assert server.proc is None, "the stuck process was stopped; the next call starts a fresh one"


def test_without_the_front_door_nothing_is_called(writer, monkeypatch):
    rust_writer, server = writer
    monkeypatch.delenv("ARCHIVE_X_PROXY_KEY", raising=False)
    assert rust_writer.call("play", {}) is None and server.proc is None
    assert os.getenv("ARCHIVE_X_PROXY_KEY") is None
