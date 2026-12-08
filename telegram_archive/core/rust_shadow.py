"""Shadow checks of Rust code that will replace Python start-up (Phase 1 of docs/rust-migration-plan.md).

The Rust tool works out the same thing Python already did and the answers are compared; Python's answer is always the one used. A difference
is written to the log as `config.rust_layout_mismatch` so the log bundle shows it, long before the Rust start-up is relied on.
"""
from __future__ import annotations

import json
import os
import subprocess
from typing import Any

from .swallowed import note as _swallowed_note


def rust_tool() -> str | None:
    exe = os.environ.get("ARCHIVE_X_RUST_TOOL", "").strip()
    return exe if exe and os.path.isfile(exe) else None


def run_tool(name: str, request: dict, timeout: float = 30.0) -> dict | None:
    """The tool's JSON answer, or None when there is no tool or it gave none."""
    exe = rust_tool()
    if not exe:
        return None
    proc = subprocess.run([exe, "tool", name], input=json.dumps(request).encode("utf-8"), capture_output=True, timeout=timeout,
                          creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
    lines = [ln for ln in proc.stdout.decode("utf-8", "replace").splitlines() if ln.strip().startswith("{")]
    return json.loads(lines[-1]) if lines else None


def layout_differences(config: Any, answer: dict) -> dict[str, tuple[str, str]]:
    """Names whose Rust path differs from Python's `config` value: {name: (python, rust)}."""
    out: dict[str, tuple[str, str]] = {}
    for name, rust_value in sorted((answer.get("paths") or {}).items()):
        if not hasattr(config, name):
            out[name] = ("<not in config>", str(rust_value))
            continue
        py_value = str(getattr(config, name))
        if py_value != str(rust_value):
            out[name] = (py_value, str(rust_value))
    return out


def compare_layout(config: Any, record_event) -> str:
    """Run the comparison once; returns "match", "mismatch", "no-tool" or "failed" (also recorded as an event, apart from no-tool)."""
    try:
        answer = run_tool("layout", {"app_dir": str(config.APP_DIR)})
    except Exception as exc:
        _swallowed_note("rust_shadow.compare_layout")
        record_event(event="config.rust_layout_failed", level="WARN", message=f"The Rust data-folder check could not run: {type(exc).__name__}: {exc}"[:500])
        return "failed"
    if answer is None:
        if rust_tool():
            record_event(event="config.rust_layout_failed", level="WARN", message="The Rust data-folder check gave no answer")
            return "failed"
        return "no-tool"
    if not answer.get("ok"):
        record_event(event="config.rust_layout_failed", level="WARN", message=f"The Rust data-folder check refused: {answer.get('error')}"[:500])
        return "failed"
    diffs = layout_differences(config, answer["result"])
    if diffs:
        shown = "; ".join(f"{k}: python={p!r} rust={r!r}" for k, (p, r) in list(diffs.items())[:8])
        record_event(event="config.rust_layout_mismatch", level="WARN",
                     message=f"The Rust start-up would choose different paths for {len(diffs)} name(s): {shown}"[:1500])
        return "mismatch"
    record_event(event="config.rust_layout_match", level="INFO",
                 message=f"The Rust start-up chooses the same data folder and {len(answer['result'].get('paths') or {})} paths")
    return "match"
