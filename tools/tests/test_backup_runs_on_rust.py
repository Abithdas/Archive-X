"""Backups run on the Rust ax-backup through `ax-server tool backup` when the desktop app supplies it, with Python's code as the fallback."""
import json
import subprocess
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[2]
# the newest build: an older one has no `tool` mode
EXE = max((p for p in (ROOT / "target" / "release" / "ax-server", ROOT / "target" / "debug" / "ax-server") if p.is_file()),
          key=lambda p: p.stat().st_mtime, default=None)


@pytest.mark.skipif(EXE is None, reason="build ax-server first (cargo build -p ax-server)")
@pytest.mark.parametrize("key", ["env-secret", "local-key"])
def test_backups_are_made_and_read_by_the_rust_tool_and_python_reads_them(key):
    args = [sys.executable, str(ROOT / "tools" / "parity" / "check_backup_tool.py"), str(EXE)] + (["--local-key"] if key == "local-key" else [])
    proc = subprocess.run(args, capture_output=True, text=True, timeout=600)
    lines = [ln for ln in proc.stdout.splitlines() if ln.startswith("{")]
    assert lines, proc.stderr[-2000:]
    out = json.loads(lines[-1])
    assert out["ok"], out["failed"]


def test_the_launcher_hands_the_tool_to_the_backend_and_python_falls_back_without_it():
    launcher = (ROOT / "crates" / "launcher-core" / "src" / "lib.rs").read_text(encoding="utf-8")
    assert 'cmd.env("ARCHIVE_X_RUST_TOOL", &fd.exe)' in launcher
    from telegram_archive.core.backup import manager
    import os
    old = os.environ.pop("ARCHIVE_X_RUST_TOOL", None)
    try:
        assert manager._rust_backup("list", repository="/nowhere") is None
    finally:
        if old is not None:
            os.environ["ARCHIVE_X_RUST_TOOL"] = old
