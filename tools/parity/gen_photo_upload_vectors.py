"""Record the local half of a photo upload (`engines/photo_uploader.py`) for `ax_telegram::photo_upload`.

- `find_photos` and `scan_photo_folder` on a small folder tree (photos of upper and lower case extensions, hidden files and folders,
  files with no extension, nested folders) and on a folder that is not there and a path that is a file;
- `_fingerprint_file` and `_photo_key` on a photo, an empty file and a missing one;
- `_message_document_name`, `_normal_filename`, `_filename_signature` and `_filename_similarity` on names chosen for Python's edges
  (Unicode case folding and NFKC, combining marks, other scripts, extensions only, paths of either system).

Paths are kept relative to the test folder, written with `/`. The samples follow the order the system lists a folder in, which differs
between machines, so each folder case has at most eight of each and the replay compares them sorted.

`crates/ax-telegram/tests/photo_upload.rs` replays them.

    python tools/parity/gen_photo_upload_vectors.py            # rewrite the cases
    python tools/parity/gen_photo_upload_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import json
import os
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "photo_upload_cases.json"

from telegram_archive.engines import photo_uploader as pu  # noqa: E402

TREE = [
    "B.JPG", "a.jpg", "a-c.png", "notes.txt", "README", ".hidden.jpg", "raw.CR2", "photo.Heic", "x.tar.gz", "y.jpg.txt",
    "a/b.jpg", "a/c.webp", "a/deep/d.tiff", "a/deep/e", "a/.secret/f.jpg", ".cache/g.png", "Z/z.JPEG", "a/b.jpg.bak",
]

NAMES = [
    "", " ", "a", "photo.jpg", "Photo.JPG", " spaced name .png ", "IMG_20240101_123456.jpg", "IMG_20240101_123456 (1).jpg",
    "img-20240101-123456.JPG", "IMG_20240101_123457.jpg", "img_20240101_123456.jpeg", "folder/IMG_20240101_123456.jpg",
    "C:\\Users\\x\\IMG_20240101_123456.jpg", "Straße_Sommerurlaub.png", "STRASSE_SOMMERURLAUB.png", "ﬁle_name_long_enough.gif",
    "file_name_long_enough.gif", "Ｆｕｌｌｗｉｄｔｈ１２３４５.jpg", "Fullwidth12345.jpg", "café_photo_2024.jpg", "cafe\u0301_photo_2024.jpg",
    "①②③④⑤⑥⑦⑧⑨⑩.png", "12345678910.png", "ΣΊΣΥΦΟΣ_ΦΩΤΟ.jpg", "σίσυφος_φωτο.jpg", "İstanbul_photo_1.jpg", "i̇stanbul_photo_1.jpg",
    "日本語の写真ファイル名です.jpg", "日本語の写真ファイル名だよ.jpg", "name.", ".hidden", "..", ".", "a.tar.gz", "x.ß", "abcdefghij.ẞ",
    "abcdefghij.SS", "a..b", "...", "short.jpg", "shorter.jpg", "0123456789", "0123456789.png", "0123456789.PNG", "0123456789.jpg",
    "\u00a0padded photo name\u2003.jpg", "tab\tname\tlong enough.jpg", "emoji😀photo_name_x.jpg", "emoji😃photo_name_x.jpg",
    "under_score_only____.jpg", "arabic_٠١٢٣٤٥٦٧٨٩.jpg", "arabic_0123456789.jpg", "Ⅻ_roman_numeral_photo.jpg", "xii_roman_numeral_photo.jpg", "हिन्दी_फ़ोटो_नाम_एक.jpg", "हन्द_फ़ट_नम_एक_दो.jpg",
]

PAIRS = [(a, b) for i, a in enumerate(NAMES) for b in NAMES[i:i + 6]]

DOCUMENTS = [
    {"file_name": "a/b/c.jpg", "attributes": []},
    {"file_name": "C:\\x\\y.png", "attributes": ["ignored.png"]},
    {"file_name": None, "attributes": [None, "", "from_attribute.jpg", "second.jpg"]},
    {"file_name": "", "attributes": ["x\\y\\z.webp"]},
    {"file_name": None, "attributes": []},
    {"file_name": None, "attributes": [None]},
    {"file_name": "trailing/", "attributes": []},
    {"file_name": None, "attributes": None},
]


def rel(text: str, folder: str) -> str:
    return text.replace(folder, "<folder>", 1).replace(os.sep, "/")


def write_tree(folder: Path) -> None:
    for name in TREE:
        p = folder / name
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(name.encode())


def folder_case(folder: Path, label: str, real: str) -> dict:
    found = {}
    for sub in (False, True):
        try:
            found[str(sub)] = [rel(str(p), str(folder)) for p in pu.find_photos(folder, include_subfolders=sub)]
        except OSError as exc:
            found[str(sub)] = {"error": type(exc).__name__}
    scan = pu.scan_photo_folder(folder)
    scan["folder"] = rel(scan["folder"], real)
    if "scan_error" in scan:
        scan["scan_error"] = rel(scan["scan_error"], str(folder))
    scan["direct_samples"] = sorted(scan["direct_samples"])
    scan["nested_samples"] = sorted(s.replace(os.sep, "/") for s in scan["nested_samples"])
    return {"label": label, "found": found, "scan": scan}


def fingerprints(folder: Path, real: str) -> list:
    (folder / "photo.jpg").write_bytes(bytes(range(256)) * 5000)
    (folder / "empty.jpg").write_bytes(b"")
    # a whole number of 100 ns, the finest time Windows keeps
    os.utime(folder / "photo.jpg", ns=(1_700_000_000_123_456_700, 1_700_000_000_123_456_700))
    out = []
    for name in ("photo.jpg", "empty.jpg", "missing.jpg", "."):
        try:
            fp = pu._fingerprint_file(folder / name)
            key = pu._photo_key(folder / name, fp)
            fp["path"] = rel(fp["path"], real)
            out.append({"name": name, "fingerprint": fp, "key": rel(key, real)})
        except RuntimeError as exc:
            out.append({"name": name, "error": str(exc)})
    return out


def main() -> int:
    with tempfile.TemporaryDirectory(prefix="ax-photo-upload-") as tmp:
        base = Path(tmp)
        tree = base / "tree"
        tree.mkdir()
        write_tree(tree)
        real = os.path.realpath(base)
        folders = [
            folder_case(tree, "the tree", real),
            folder_case(tree / "a", "a nested folder", real),
            folder_case(base / "missing", "a folder that is not there", real),
            folder_case(tree / "a.jpg", "a file", real),
        ]
        prints = fingerprints(base / "tree" / "a" / "deep", real)
    documents = []
    for d in DOCUMENTS:
        attrs = None if d["attributes"] is None else [SimpleNamespace(file_name=n) for n in d["attributes"]]
        message = SimpleNamespace(file=SimpleNamespace(name=d["file_name"]))
        documents.append({**d, "name": pu._message_document_name(message, SimpleNamespace(attributes=attrs))})
    cases = {
        "extensions": sorted(pu.PHOTO_EXTENSIONS),
        "folders": folders,
        "fingerprints": prints,
        "documents": documents,
        "names": [{"name": n, "normal": pu._normal_filename(n), "signature": list(pu._filename_signature(n))} for n in NAMES],
        "pairs": [{"left": a, "right": b, "similarity": pu._filename_similarity(a, b)} for a, b in PAIRS],
    }
    text = json.dumps(cases, sort_keys=True, indent=1, ensure_ascii=False) + "\n"
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            print(f"{OUT.relative_to(ROOT)} is out of date: run python {Path(__file__).relative_to(ROOT)}")
            return 1
        print("up to date")
        return 0
    OUT.write_text(text, encoding="utf-8")
    print(f"wrote {OUT}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
