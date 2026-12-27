"""The Rust front door filters photos by the same tags Python knows.

`crates/ax-server/src/native_library.rs` answers `GET /api/photos?content_tags=...` itself and keeps its own copy of the tag names
(`PHOTO_TAGS`); a tag added in Python but not there would be ignored by the Rust side. This keeps the two lists equal.
"""
from __future__ import annotations

import re
from pathlib import Path

from telegram_archive.engines.photo_content_tags import TAG_LABELS
from telegram_archive.engines.photo_look_tags import LOOK_LABELS

SOURCE = Path(__file__).resolve().parents[2] / "crates" / "ax-server" / "src" / "native_library.rs"


def test_the_rust_photo_tags_are_pythons():
    text = SOURCE.read_text(encoding="utf-8")
    block = re.search(r"const PHOTO_TAGS: \[&str; (\d+)\] = \[(.*?)\];", text, re.S)
    assert block, "PHOTO_TAGS not found in native_library.rs"
    rust = re.findall(r'"([^"]+)"', block.group(2))
    assert int(block.group(1)) == len(rust)
    assert sorted(rust) == sorted({**TAG_LABELS, **LOOK_LABELS})
