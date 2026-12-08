"""Phase 1.2: the Rust start-up's choice of data folder and paths is compared with Python's at every start and differences are logged."""
import inspect
from pathlib import Path
from types import SimpleNamespace

import pytest

from telegram_archive import app as app_module
from telegram_archive import config
from telegram_archive.core import rust_shadow

ROOT = Path(__file__).resolve().parents[2]
EXE = max((p for d in ("release", "debug") for n in ("ax-server", "ax-server.exe") for p in [ROOT / "target" / d / n] if p.is_file()),
          key=lambda p: p.stat().st_mtime, default=None)


def test_differences_name_each_path_that_differs():
    cfg = SimpleNamespace(A="/x/a", B="/x/b")
    assert rust_shadow.layout_differences(cfg, {"paths": {"A": "/x/a", "B": "/y/b", "C": "/x/c"}}) == {
        "B": ("/x/b", "/y/b"), "C": ("<not in config>", "/x/c")}


def test_without_the_tool_nothing_runs_and_nothing_is_logged(monkeypatch):
    monkeypatch.delenv("ARCHIVE_X_RUST_TOOL", raising=False)
    events = []
    assert rust_shadow.compare_layout(config, lambda **kw: events.append(kw)) == "no-tool"
    assert events == []


@pytest.mark.skipif(EXE is None, reason="build ax-server first (cargo build -p ax-server)")
def test_the_rust_layout_matches_this_python_process(monkeypatch):
    monkeypatch.setenv("ARCHIVE_X_RUST_TOOL", str(EXE))
    events = []
    result = rust_shadow.compare_layout(config, lambda **kw: events.append(kw))
    assert result == "match", events
    assert events and events[-1]["event"] == "config.rust_layout_match"


def test_it_starts_in_the_background_and_is_awaited_at_exit():
    src = inspect.getsource(app_module)
    assert '_rust_shadow.compare_layout, _layout_config, _record_event), name="rust-layout-check")' in src
    assert "legacy_repairs, rust_layout_check, return_exceptions=True" in src
