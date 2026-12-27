"""Record the Media Manager's MP4 index reader (the first part of `media_manager/mm_thumbnail_engine.py`: `_bmff_boxes`,
`_find_moov_from_window`, `_locate_moov_by_box_walk`, `_load_moov`, the sample-table parsers, `_parse_visual_config`, the parameter
sets, `_sample_to_annexb`, `_make_annexb_stream`, `_smart_plan_target`, `target_times`, `target_size`) for `ax_telegram::mp4_index`.

The MP4s are built here, box by box (a video track's `mdhd`, `hdlr`, `stsd` with `avc1`/`hvc1` and its configuration, `stts`, `ctts`,
`stss`, `stsz` or `stz2`, `stsc`, `stco` or `co64`), then broken one part at a time. The remote file of `_load_moov` is a stand-in
source over bytes whose reads can fail (a flood, any other error) or come back short, call by call; each case records the reads, the
lines printed and the answer.

`crates/ax-telegram/tests/mp4_index.rs` replays them.

    python tools/parity/gen_mp4_index_vectors.py            # rewrite the cases
    python tools/parity/gen_mp4_index_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import builtins
import json
import struct
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "mp4_index_cases.json"

from telegram_archive.engines.media_utils import TelegramRangeFloodError  # noqa: E402
from telegram_archive.media_manager import telegram_media_manager as t  # noqa: E402

MIB = 1024 * 1024


def box(typ: bytes, payload: bytes = b"") -> bytes:
    return struct.pack(">I", 8 + len(payload)) + typ + payload


def full(typ: bytes, body: bytes, version: int = 0, flags: int = 0) -> bytes:
    return box(typ, bytes([version]) + flags.to_bytes(3, "big") + body)


def u32s(*values) -> bytes:
    return b"".join(struct.pack(">I", v & 0xFFFFFFFF) for v in values)


AVCC = bytes([1, 0x64, 0, 0x1F, 0xFF, 0xE1]) + struct.pack(">H", 4) + b"SPS!" + bytes([1]) + struct.pack(">H", 3) + b"PPS"
HVCC = bytes(21) + bytes([0x0F]) + bytes([3]) + b"".join(bytes([0x20 + k]) + struct.pack(">H", 1) + struct.pack(">H", 2) + bytes([k, k]) for k in range(3))


def entry(codec=b"avc1", width=1920, height=1080, config=None, cfg_name=None) -> bytes:
    cfg_name = cfg_name or (b"avcC" if codec in (b"avc1", b"avc3") else b"hvcC")
    config = AVCC if config is None and cfg_name == b"avcC" else (HVCC if config is None else config)
    visual = bytes(6) + struct.pack(">H", 1) + bytes(16) + struct.pack(">HH", width, height) + bytes(50)
    return box(codec, visual + box(cfg_name, config))


def moov(**kw) -> bytes:
    """A moov with one video track; any part can be replaced (`None` leaves it out)."""
    n = kw.get("samples", 6)
    parts = {
        "stsd": full(b"stsd", u32s(1) + kw.get("entry", entry())),
        "stts": full(b"stts", u32s(1, n, 1000)),
        "ctts": full(b"ctts", u32s(2, 1, 2000, n - 1, 1000)),
        "stss": full(b"stss", u32s(2, 1, 4)),
        "stsz": full(b"stsz", u32s(0, n) + u32s(*[10 + i for i in range(n)])),
        "stsc": full(b"stsc", u32s(2, 1, 4, 1, 2, 2, 1)),
        "stco": full(b"stco", u32s(2, 1000, 5000)),
    }
    parts.update(kw.get("tables", {}))
    stbl = box(b"stbl", b"".join(v for v in parts.values() if v))
    mdhd = kw.get("mdhd", full(b"mdhd", u32s(0, 0, kw.get("timescale", 24000), 600000) + bytes(4)))
    hdlr = kw.get("hdlr", full(b"hdlr", u32s(0) + b"vide" + bytes(12)))
    mdia = box(b"mdia", (mdhd or b"") + (hdlr or b"") + box(b"minf", stbl))
    trak = box(b"trak", box(b"tkhd", bytes(84)) + mdia)
    if kw.get("trak_only"):
        return trak
    return box(b"moov", box(b"mvhd", bytes(100)) + kw.get("before", b"") + trak)


AUDIO = box(b"trak", box(b"mdia", full(b"hdlr", u32s(0) + b"soun" + bytes(12))))
# a complete track that is not video (its handler says so), before the video track
SOUND = moov(trak_only=True, hdlr=full(b"hdlr", u32s(0) + b"soun" + bytes(12)), entry=entry(width=320, height=240))
# an avcC name inside the sample entry whose size is too small, before the real configuration
FAKE_CFG = box(b"avc1", bytes(6) + struct.pack(">H", 1) + bytes(16) + struct.pack(">HH", 800, 600) + bytes(10) + struct.pack(">I", 4) + b"avcC"
               + bytes(32) + box(b"avcC", AVCC))
VISUAL = {
    "plain": moov(),
    "hevc": moov(entry=entry(b"hvc1")),
    "hev1": moov(entry=entry(b"hev1", 3840, 2160)),
    "avc3": moov(entry=entry(b"avc3", 640, 480)),
    "an audio track first": moov(before=AUDIO),
    "a whole sound track first": moov(before=SOUND),
    "a configuration name too small first": moov(entry=FAKE_CFG),
    "stsc runs": moov(tables={"stsc": full(b"stsc", u32s(3, 1, 2, 1, 2, 1, 1, 3, 3, 1)), "stco": full(b"stco", u32s(3, 100, 900, 4000))}),
    "chunks backwards": moov(tables={"stco": full(b"stco", u32s(2, 5000, 1000))}),
    "twenty samples": moov(samples=20, tables={"stts": full(b"stts", u32s(1, 20, 1000)), "ctts": None, "stss": full(b"stss", u32s(2, 1, 10)),
                                               "stsc": full(b"stsc", u32s(1, 1, 10, 1)), "stco": full(b"stco", u32s(2, 1000, 9000))}),
    "very negative ctts": moov(tables={"ctts": full(b"ctts", u32s(2, 1, -3000, 5, 0), version=1), "stss": full(b"stss", u32s(2, 1, 2))}),
    "stz2 of 8 bits, extra bytes": moov(tables={"stsz": None, "stz2": box(b"stz2", bytes([0, 0, 0, 8]) + u32s(6) + bytes([9, 8, 7, 6, 5, 4, 3, 2]))}),
    "an unsupported codec": moov(entry=entry(b"mp4v", cfg_name=b"esds", config=b"x" * 30)),
    "no configuration": moov(entry=box(b"avc1", bytes(78))),
    "a short avcC": moov(entry=entry(config=b"\x01\x02\x03")),
    "a short hvcC": moov(entry=entry(b"hvc1", config=bytes(10))),
    "the configuration size wrong": moov(entry=entry()[:-len(AVCC) - 8] + struct.pack(">I", 999) + b"avcC" + AVCC),
    "no mdhd": moov(mdhd=None),
    "a version-1 mdhd": moov(mdhd=full(b"mdhd", u32s(0, 0, 0, 0, 30000, 0, 0) + bytes(4), version=1)),
    "a short version-1 mdhd": moov(mdhd=full(b"mdhd", u32s(0, 0, 0, 0, 30000), version=1)),
    "a short mdhd": moov(mdhd=full(b"mdhd", u32s(0, 0))),
    "an empty mdhd": moov(mdhd=box(b"mdhd")),
    "a timescale of 0": moov(timescale=0),
    "no hdlr": moov(hdlr=None),
    "a short hdlr": moov(hdlr=full(b"hdlr", b"vid")),
    "no stsd": moov(tables={"stsd": None}),
    "a short stsd": moov(tables={"stsd": full(b"stsd", b"")}),
    "an stsd of no entries": moov(tables={"stsd": full(b"stsd", u32s(0) + entry())}),
    "an stsd without its entry": moov(tables={"stsd": full(b"stsd", u32s(1))}),
    "a short sample entry": moov(entry=box(b"avc1", bytes(20))),
    "no stts": moov(tables={"stts": None}),
    "a short stts": moov(tables={"stts": full(b"stts", b"")}),
    "a truncated stts": moov(tables={"stts": full(b"stts", u32s(2, 6, 1000))}),
    "stts runs": moov(tables={"stts": full(b"stts", u32s(3, 2, 1000, 3, 500, 5, 7))}),
    "stts too few": moov(tables={"stts": full(b"stts", u32s(1, 4, 1000))}),
    "no ctts": moov(tables={"ctts": None}),
    "a short ctts": moov(tables={"ctts": full(b"ctts", u32s(1))}),
    "a truncated ctts": moov(tables={"ctts": full(b"ctts", u32s(5, 2, 100))}),
    "negative ctts": moov(tables={"ctts": full(b"ctts", u32s(2, 3, -500, 3, 250), version=1)}),
    "a version-0 ctts with the top bit": moov(tables={"ctts": full(b"ctts", u32s(1, 6, 0x80000000))}),
    "ctts of zero counts": moov(tables={"ctts": full(b"ctts", u32s(3, 0, 5, 2, 9, 0, 1))}),
    "no stss": moov(tables={"stss": None}),
    "a short stss": moov(tables={"stss": full(b"stss", u32s(1))}),
    "stss out of range": moov(tables={"stss": full(b"stss", u32s(3, 0, 7, 99))}),
    "a truncated stss": moov(tables={"stss": full(b"stss", u32s(4, 1, 3))}),
    "unsorted stss": moov(tables={"stss": full(b"stss", u32s(3, 5, 1, 3))}),
    "a fixed sample size": moov(tables={"stsz": full(b"stsz", u32s(77, 6))}),
    "a short stsz": moov(tables={"stsz": full(b"stsz", u32s(0))}),
    "a truncated stsz": moov(tables={"stsz": full(b"stsz", u32s(0, 6, 1, 2))}),
    "stz2 of 4 bits": moov(tables={"stsz": None, "stz2": box(b"stz2", bytes([0, 0, 0, 4]) + u32s(6) + bytes([0x12, 0x34, 0xAB, 0xCD]))}),
    "stz2 of 4 bits, too few": moov(tables={"stsz": None, "stz2": box(b"stz2", bytes([0, 0, 0, 4]) + u32s(9) + bytes([0x12, 0x34, 0xAB, 0xCD]))}),
    "stz2 of 8 bits": moov(tables={"stsz": None, "stz2": box(b"stz2", bytes([0, 0, 0, 8]) + u32s(6) + bytes([9, 8, 7, 6, 5, 4]))}),
    "stz2 of 8 bits, too few": moov(tables={"stsz": None, "stz2": box(b"stz2", bytes([0, 0, 0, 8]) + u32s(6) + bytes([9, 8, 7, 6]))}),
    "stz2 of 16 bits": moov(tables={"stsz": None, "stz2": box(b"stz2", bytes([0, 0, 0, 16]) + u32s(6) + struct.pack(">6H", 300, 2, 3, 4, 5, 6))}),
    "stz2 of 16 bits, truncated": moov(tables={"stsz": None, "stz2": box(b"stz2", bytes([0, 0, 0, 16]) + u32s(6) + struct.pack(">2H", 1, 2))}),
    "stz2 of 12 bits": moov(tables={"stsz": None, "stz2": box(b"stz2", bytes([0, 0, 0, 12]) + u32s(6) + bytes(9))}),
    "a short stz2": moov(tables={"stsz": None, "stz2": box(b"stz2", bytes([0, 0, 0, 8]))}),
    "no sample sizes": moov(tables={"stsz": None}),
    "no stsc": moov(tables={"stsc": None}),
    "a short stsc": moov(tables={"stsc": full(b"stsc", b"")}),
    "a truncated stsc": moov(tables={"stsc": full(b"stsc", u32s(2, 1, 4, 1))}),
    "an stsc of no entries": moov(tables={"stsc": full(b"stsc", u32s(0))}),
    "an stsc description of 0": moov(tables={"stsc": full(b"stsc", u32s(1, 1, 3, 0))}),
    "one stsc entry": moov(tables={"stsc": full(b"stsc", u32s(1, 1, 3, 1))}),
    "an stsc of more samples than there are": moov(tables={"stsc": full(b"stsc", u32s(1, 1, 50, 1))}),
    "too few chunks": moov(tables={"stsc": full(b"stsc", u32s(1, 1, 2, 1))}),
    "no chunk offsets": moov(tables={"stco": None}),
    "a short stco": moov(tables={"stco": full(b"stco", b"")}),
    "a truncated stco": moov(tables={"stco": full(b"stco", u32s(3, 1000))}),
    "co64": moov(tables={"stco": None, "co64": full(b"co64", u32s(2) + struct.pack(">QQ", 1 << 33, (1 << 33) + 500))}),
    "a truncated co64": moov(tables={"stco": None, "co64": full(b"co64", u32s(2) + struct.pack(">Q", 7))}),
    "co64 beside stco": moov(tables={"co64": full(b"co64", u32s(2) + struct.pack(">QQ", 11, 22))}),
    "no chunks": moov(tables={"stco": full(b"stco", u32s(0))}),
    "no samples": moov(samples=0, tables={"stts": full(b"stts", u32s(0)), "ctts": None, "stss": None, "stco": full(b"stco", u32s(0))}),
    "not a moov": box(b"free", moov()),
    "empty": b"",
    "a moov of a 64-bit size": struct.pack(">I", 1) + b"moov" + struct.pack(">Q", 16 + len(moov()) - 8) + moov()[8:],
}
VISUAL["a moov of size 0"] = struct.pack(">I", 0) + b"moov" + moov()[8:]

BOXES = [
    (b"", 0, None), (box(b"ftyp", b"isom") + box(b"free"), 0, None), (box(b"ftyp", b"isom") + b"\x00\x00\x00\x07abcd", 0, None),
    (struct.pack(">I", 1) + b"wide" + struct.pack(">Q", 24) + bytes(8), 0, None), (struct.pack(">I", 1) + b"wide" + bytes(4), 0, None),
    (struct.pack(">I", 1) + b"wide" + struct.pack(">Q", 8) + bytes(8), 0, None), (struct.pack(">I", 0) + b"mdat" + bytes(20), 0, None),
    (box(b"aaaa", b"12") + box(b"bbbb", b"3456") + box(b"cccc"), 10, None), (box(b"aaaa", b"12") + box(b"bbbb", b"3456"), 0, 15),
    (box(b"aaaa") + struct.pack(">I", 100) + b"bbbb", 0, None), (bytes(7), 0, None),
    (struct.pack(">I", 1) + b"huge" + struct.pack(">Q", (1 << 64) - 1) + bytes(8), 0, None),
    (struct.pack(">I", 1) + b"wide" + struct.pack(">Q", 16), 0, None), (box(b"aaaa") + struct.pack(">I", 1) + b"wide" + struct.pack(">Q", 16), 0, None),
]

FILE = box(b"ftyp", b"isom" + bytes(4)) + box(b"mdat", bytes(300)) + moov()
FAST = box(b"ftyp", b"isom" + bytes(4)) + moov() + box(b"mdat", bytes(300))
WINDOWS = [
    (FILE, 0, len(FILE)), (FILE[100:], 100, len(FILE)), (FILE[-200:], len(FILE) - 200, len(FILE)), (FILE[:50], 0, len(FILE)),
    (b"moov" + FILE, 0, len(FILE) + 4), (b"xxmoov" + bytes(10), 0, 16), (bytes(4) + b"moov" + bytes(20), 0, 28),
    (bytes(4) + b"moov" + bytes(20), 10, 28), (struct.pack(">I", 1) + b"moov" + struct.pack(">Q", 30) + bytes(14), 100, 130),
    (b"zz" + struct.pack(">I", 1) + b"moov" + bytes(3), 0, 500), (b"zz" + struct.pack(">I", 40) + b"moov" + bytes(20) + struct.pack(">I", 12) + b"moov", 0, 60),
    (b"z" + struct.pack(">I", 3) + b"moov", 0, 100), (b"z" + struct.pack(">I", 9000) + b"moov", 0, 100), (b"", 0, 0),
    (b"zz" + struct.pack(">I", 1) + b"moov" + struct.pack(">Q", 8) + bytes(4), 0, 100),
    (b"zz" + struct.pack(">I", 0) + b"moov" + bytes(10), 5, 30), (b"zz" + struct.pack(">I", 0) + b"moov" + bytes(10), 5, 12),
]

CONFIGS = [AVCC, b"", AVCC[:6], AVCC[:9], AVCC[:-1], AVCC[:12], bytes([1, 0, 0, 0, 0xFF, 0xE3]) + struct.pack(">H", 1) + b"a" + struct.pack(">H", 1) + b"b",
           bytes([1, 0, 0, 0, 0xFF, 0xE0, 2]) + struct.pack(">H", 2) + b"pp" + struct.pack(">H", 9) + b"x", bytes([1, 0, 0, 0, 0xFF, 0xE0])]
HCONFIGS = [HVCC, bytes(22), HVCC[:23], HVCC[:25], HVCC[:30], HVCC[:-1], bytes(22) + bytes([2]) + bytes([0x20]) + struct.pack(">H", 2) + struct.pack(">H", 1) + b"a"]
SAMPLES = [(struct.pack(">I", 3) + b"abc" + struct.pack(">I", 2) + b"de", 4), (b"", 4), (struct.pack(">I", 0) + b"x", 4),
           (struct.pack(">I", 9) + b"abc", 4), (struct.pack(">I", 1) + b"a" + b"\x00\x00", 4), (bytes([2]) + b"ab" + bytes([1]) + b"c", 1),
           (struct.pack(">H", 2) + b"ab", 2), (b"\x00\x00\x02ab", 3), (struct.pack(">I", 2) + b"ab" + b"z", 4), (b"\x00\x01", 4)]

PTS = [([[3, 1000]], [], 3), ([[3, 1000]], [], 2), ([[3, 1000]], [], 4), ([], [], 0), ([[2, 10], [2, 20]], [[1, 5], [3, -5]], 4),
       ([[4, 100]], [[1, 300], [1, -300], [2, 0]], 4), ([[4, 100]], [[0, 7], [2, 1]], 4), ([[0, 100]], [], 0), ([[2, 0]], [[2, -1]], 2)]
TIMES = [0, -1, 1, 59.5, 3600.25, 1e-9]
SIZES = [(1920, 1080, None), (1920, 1080, 960), (640, 480, 960), (0, 0, None), (0, 100, 50), (100, 0, 50), (-5, 10, None),
         (1080, 1920, 960), (3, 2, 0), (1920, 1080, -10), (7, 3, 5)]


def jsonable(v):
    if isinstance(v, (bytes, bytearray)):
        return bytes(v).hex()
    if isinstance(v, tuple):
        return [jsonable(x) for x in v]
    if isinstance(v, list):
        return [jsonable(x) for x in v]
    if isinstance(v, dict):
        return {k: (v[k].decode("latin1") if k == "codec" else jsonable(v[k])) for k in v}
    return v


def call(fn, *args, **kwargs):
    try:
        return {"ok": jsonable(fn(*args, **kwargs))}
    except Exception as exc:  # noqa: BLE001 - every failure is recorded
        return {"error": type(exc).__name__, "text": str(exc), **({"definitive": exc.definitive} if hasattr(exc, "definitive") else {})}


class Source:
    def __init__(self, data: bytes, size=None, faults=None):
        self.data, self.size, self.faults, self.calls = data, len(data) if size is None else size, faults or {}, []

    def get_range_sync(self, offset, length):
        n = len(self.calls)
        self.calls.append([offset, length])
        fault = self.faults.get(n)
        if fault == "flood":
            raise TelegramRangeFloodError("Telegram keeps asking to wait")
        if fault == "error":
            raise OSError("the read failed")
        out = self.data[offset:offset + length]
        return out[: len(out) // 2] if fault == "short" else out


def big_moov_file() -> bytes:
    """A file whose moov header names a box larger than the snapshot path reads (its body is not there)."""
    return box(b"ftyp", b"isom") + struct.pack(">I", 97 * MIB) + b"moov"


MOOVS = [
    {"label": "the index at the end", "data": FILE},
    {"label": "the index at the front", "data": FAST},
    {"label": "no index", "data": box(b"ftyp", b"isom") + box(b"mdat", bytes(100))},
    {"label": "nothing at all", "data": b"", "size": 0},
    {"label": "a negative size", "data": b"", "size": -3},
    {"label": "an index too large", "data": big_moov_file(), "size": 98 * MIB},
    {"label": "a damaged chain, the index in the tail", "data": box(b"ftyp", b"isom") + b"\x00\x00\x00\x03junk" + moov()},
    {"label": "a damaged chain, the index at the front", "data": moov() + b"\x00\x00\x00\x03junk"},
    {"label": "a box name not printable", "data": box(b"ftyp", b"isom") + box(b"\x01abc", bytes(4)) + moov()},
    {"label": "a box name with the copyright sign", "data": box(b"ftyp", b"isom") + box(b"\xa9too", bytes(4)) + moov()},
    {"label": "the index read short", "data": FILE, "faults": {3: "short"}},
    {"label": "a box header read short", "data": FILE, "faults": {1: "short"}},
    {"label": "the header read short", "data": FILE, "faults": {0: "short"}},
    {"label": "a flood in the walk", "data": FILE, "faults": {1: "flood"}},
    {"label": "an error in the walk", "data": FILE, "faults": {1: "error"}},
    {"label": "an error in the walk, then the tail", "data": FILE, "faults": {0: "error"}},
    {"label": "an error in the walk and the tail", "data": FILE, "faults": {0: "error", 1: "error"}},
    {"label": "a flood in the tail", "data": FILE, "faults": {0: "error", 1: "flood"}},
    {"label": "errors everywhere", "data": FILE, "faults": {i: "error" for i in range(10)}},
    {"label": "a flood in the front", "data": FILE, "faults": {0: "error", 1: "error", 2: "flood"}},
    {"label": "a 64-bit box in the walk", "data": box(b"ftyp", b"isom") + struct.pack(">I", 1) + b"mdat" + struct.pack(">Q", 40) + bytes(24) + moov()},
    {"label": "a 64-bit header cut short", "data": box(b"ftyp", b"isom") + struct.pack(">I", 1) + b"mdat" + bytes(4)},
    {"label": "a box of size 0 last", "data": box(b"ftyp", b"isom") + struct.pack(">I", 0) + b"mdat" + bytes(30)},
    {"label": "a moov of size 0 last", "data": box(b"ftyp", b"isom") + struct.pack(">I", 0) + moov()[4:]},
    {"label": "a box too small", "data": box(b"ftyp", b"isom") + struct.pack(">I", 4) + b"free" + moov()},
    {"label": "a file of seven bytes", "data": bytes(7)},
    {"label": "a file larger than its bytes", "data": FILE, "size": len(FILE) + 50},
    {"label": "sixty-five boxes", "data": box(b"free") * 65 + moov()},
    {"label": "a tail index that does not fit the window", "data": box(b"ftyp", b"isom") + b"\x00\x00\x00\x03" + b"j" * 30 + struct.pack(">I", 300) + b"moov" + bytes(200), "size": 300 + 50},
]


def load_case(case: dict) -> dict:
    src = Source(case["data"], case.get("size"), case.get("faults"))
    printed = []
    keep = builtins.print
    builtins.print = lambda *a, **k: printed.append(" ".join(str(x) for x in a))
    try:
        answer = call(t._load_moov, src)
    finally:
        builtins.print = keep
    return {"label": case["label"], "data": case["data"].hex(), "size": src.size, "faults": {str(k): v for k, v in (case.get("faults") or {}).items()},
            "answer": answer, "calls": src.calls, "printed": printed}


def plans() -> list:
    out = []
    for name in ("plain", "stts runs", "negative ctts", "unsorted stss", "no stss", "one stsc entry", "stss out of range", "twenty samples",
                 "very negative ctts"):
        index = t._parse_visual_config(VISUAL[name])
        if index is None:
            continue
        for target in (0, -5, 0.01, 0.05, 0.1, 0.2, 0.25, 0.3, 0.4, 0.5, 0.7, 10):
            for kf in (None, True, False):
                out.append({"moov": name, "target": target, "keyframe_only": kf,
                            **call(t._smart_plan_target, dict(index), target, keyframe_only=kf)})
    bad = dict(t._parse_visual_config(VISUAL["plain"]), sync=[])
    out.append({"moov": "plain", "target": 0.1, "keyframe_only": False, "sync": [], **call(t._smart_plan_target, bad, 0.1, keyframe_only=False)})
    late = dict(t._parse_visual_config(VISUAL["plain"]), sync=[4])
    out.append({"moov": "plain", "target": 0.0, "keyframe_only": False, "sync": [4], **call(t._smart_plan_target, late, 0.0, keyframe_only=False)})
    return out


def streams() -> list:
    out = []
    for name in ("plain", "hevc", "negative ctts", "chunks backwards"):
        index = t._parse_visual_config(VISUAL[name])
        blob = b"".join(struct.pack(">I", s - 4) + bytes([i]) * (s - 4) for i, s in enumerate(index["sizes"]))
        for start, end, cut in ((0, 0, 0), (0, 3, 0), (2, 5, 0), (1, 1, 0), (0, 5, 3), (3, 2, 0)):
            base = index["offsets"][start]
            # the blob as fetched from the first sample's offset: each sample at its offset from it
            fetched = bytearray(max(0, max(index["offsets"][i] - base + index["sizes"][i] for i in range(start, max(start, end) + 1))))
            pos = 0
            for i, s in enumerate(index["sizes"]):
                a = index["offsets"][i] - base
                if start <= i <= end and a >= 0:
                    fetched[a:a + s] = blob[pos:pos + s]
                pos += s
            fetched = bytes(fetched[: len(fetched) - cut])
            out.append({"moov": name, "blob": fetched.hex(), "start": start, "end": end, **call(t._make_annexb_stream, index, fetched, start, end)})
    return out


def build() -> str:
    out = {
        "boxes": [{"data": d.hex(), "start": s, "end": e, "ok": jsonable(list(t._bmff_boxes(d, s, e)))} for d, s, e in BOXES],
        "windows": [{"window": w.hex(), "base": b, "total": n, "ok": jsonable(t._find_moov_from_window(w, b, n))} for w, b, n in WINDOWS],
        "plausible": [{"type": x.hex(), "ok": t._plausible_box_type(x)} for x in (b"moov", b"\xa9nam", b"ab\x1fc", b"ab\x7fc", b"abc", b"abcde", b"    ")],
        "visual": [{"label": k, "moov": v.hex(), **call(t._parse_visual_config, v)} for k, v in VISUAL.items()],
        "avcc": [{"config": c.hex(), "ok": jsonable(t._avcc_parameter_sets(c))} for c in CONFIGS],
        "hvcc": [{"config": c.hex(), "ok": jsonable(t._hvcc_parameter_sets(c))} for c in HCONFIGS],
        "annexb": [{"sample": s.hex(), "nal_length_size": n, **call(t._sample_to_annexb, s, n)} for s, n in SAMPLES],
        "streams": streams(),
        "plans": plans(),
        "pts": [{"stts": st, "ctts": ct, "count": n, **call(t._build_pts, st, ct, n)} for st, ct, n in PTS],
        "keyframe_only_default": t.DirectTelegramRangeSource.KEYFRAME_ONLY,
        "target_times": [{"duration": d, "ok": t.target_times(d)} for d in TIMES],
        "target_size": [{"width": w, "height": h, "frame_width": f, "ok": list(t.target_size(w, h, f))} for w, h, f in SIZES],
        "load_moov": [load_case(c) for c in MOOVS],
    }
    return json.dumps(out, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_mp4_index_vectors.py")
        print("up to date")
        return
    OUT.write_text(text, encoding="utf-8")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
