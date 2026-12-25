"""Record split volumes (`core/split_files.py`) for `ax_telegram::split`.

What is kept:
- `recognize_split_volume` and `split_part_expected_name` of chosen names (the letters Python's case-blind match also takes among them);
- `discover_telegram_split_groups` of chosen channel inventories (repeated names, gaps, orphans, contact sheets, odd values);
- `map_split_range` of chosen ranges and broken volume lists, the error class and text when refused;
- `_size_packed_cut_times` of chosen FFprobe answers;
- `split_video_into_playable_parts` with FFmpeg and FFprobe answered from a script (the parts each FFmpeg run makes are files of
  chosen sizes): every command run, the parts or the error, and the files left in the output folder.

Python's MIME guess reads the system's table too, which differs between machines; it is recorded with Python's own table only, the
one `ax_telegram::split::guess_mime` has. `crates/ax-telegram/tests/split.rs` replays them.

    python tools/parity/gen_split_files_vectors.py            # rewrite the cases
    python tools/parity/gen_split_files_vectors.py --check    # fail when they are out of date (CI)
"""
from __future__ import annotations

import json
import mimetypes
import subprocess
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

OUT = ROOT / "crates" / "ax-telegram" / "tests" / "split_cases.json"

from telegram_archive.core import split_files as sf  # noqa: E402

sf.mimetypes = SimpleNamespace(guess_type=mimetypes.MimeTypes(filenames=()).guess_type)

NAMES = ["Movie.mkv.001", "Movie.mkv.002", "Movie.mkv.0001", "Movie.mkv.000", "Movie.mkv.01", "Movie.mkv.1000", "Movie.mkv.999",
         "Show Part 01.mkv", "Movie CD01.mkv", ".mkv.001", "a.b.001", "x.tar.gz.001", "dir/sub/Movie.mp4.003", "Movie.mp4.003/",
         "Movie..001", "Movie.-x.001", "Movie._x.001", "Movie.x-y_z.012", "Movie.ſ.001", "Movie.\u212a.001", "Movie.İ.001",
         "Movie.ı.001", "Movie.é.001", "Movie." + "a" * 32 + ".001", "Movie." + "a" * 33 + ".001", "Mo\nvie.mkv.001",
         "Movie.MKV.002", "Movie.mkv.001\n", "Movie.mkv.١٢٣", "", "001", ".001"]

EXPECTED = [["Movie.mkv", 1, ""], ["Movie.mkv", 2, "Movie.part02.mkv"], ["Movie.mkv", 2, "Movie.mkv.002"], ["Movie.mp4", 3, "x.part03.mp4"],
            ["Movie.MOV", 1, "Movie.part01.mp4"], ["Movie.mov", 1, "whatever"], ["dir/Movie.avi", 12, "a.PART12.mkv"],
            ["Movie.mkv", 1, "a.part01.ſ"], ["Movie.mkv", 1, "a.part01.\u212a"], ["Movie.mkv", 1, "a.part1.mkv"]]


def vol(i, name, size, **extra):
    return {"id": i, "name": name, "size": size, **extra}


INVENTORIES = [
    {"name": "one group with its sheet",
     "rows": [vol(10, "Movie.mkv.001", 100, duration="12.5", width=1920, record={"height": 1080, "codec": "h264"}),
              vol(11, "Movie.mkv.002", 50), vol(12, "Movie.jpg", 5), vol(13, "Other.jpg", 5)]},
    {"name": "a name uploaded twice gets two groups and two sheets",
     "rows": [vol(20, "A.mp4.001", 10), vol(21, "A.mp4.002", 10), vol(22, "a.JPEG", 1), vol(30, "A.mp4.001", 7), vol(31, "A.mp4.002", 8),
              vol(32, "A.mp4.003", 9), vol(33, "A.jpg", 1), vol(34, "A.jpg", 1)]},
    {"name": "a sheet after the next upload belongs to that one",
     "rows": [vol(40, "B.avi.001", 10), vol(41, "B.avi.002", 10), vol(45, "B.avi.001", 10), vol(46, "B.avi.002", 10), vol(47, "B.jpg", 2)]},
    {"name": "gaps, orphans, single volumes and empty volumes are not groups",
     "rows": [vol(50, "C.mkv.002", 10), vol(51, "C.mkv.003", 10), vol(60, "D.mkv.001", 10), vol(70, "E.mkv.001", 10),
              vol(71, "E.mkv.003", 10), vol(80, "F.mkv.001", 10), vol(81, "F.mkv.002", 0), vol(90, "G.mkv.001", 5), vol(92, "G.mkv.002", 5)]},
    {"name": "a negative id is not a volume, the same id twice is not two",
     "rows": [vol(-1, "P.mkv.001", 5), vol(5, "P.mkv.002", 5), vol(111, "Q.mkv.001", 5), vol(111, "Q.mkv.002", 5)]},
    {"name": "volumes posted out of their order are not a group",
     "rows": [vol(120, "R.mkv.001", 5), vol(123, "R.mkv.002", 5), vol(122, "R.mkv.003", 5)]},
    {"name": "volumes out of order in the channel",
     "rows": [vol(101, "H.mkv.002", 10), vol(100, "H.mkv.001", 10), vol(103, "H.mkv.003", 10), vol(102, "H.mkv.002", 9)]},
    {"name": "message_id, size_bytes, filename and odd values",
     "rows": [{"message_id": "200", "filename": "path/I.ts.001", "size_bytes": "30", "mime": "video/mp2t", "caption": 7},
              {"message_id": 201.9, "filename": "I.ts.002", "size_bytes": 5.5, "fps": "29.97", "bitrate": "123"},
              {"id": 0, "message_id": 202, "name": "", "filename": "I.jpg", "size": 3},
              {"id": "x", "name": "J.mkv.001", "size": 1}, {"id": -5, "name": "J.mkv.001", "size": 1},
              {"id": 300, "name": "K.zip.001", "size": None, "size_bytes": 4}, {"id": 301, "name": "K.zip.002", "size": True},
              "not a row", {"id": 302, "name": "K.jpg", "size": 0}, {"id": 303, "name": "K.jpg", "size": 1, "record": None}]},
    {"name": "MIME from the name, else the row, else the record",
     "rows": [vol(400, "L.weird.001", 1, record={"mime": "x/rec"}), vol(401, "L.weird.002", 1), vol(410, "M.weird.001", 1, mime="x/row"),
              vol(411, "M.weird.002", 1), vol(420, "N.MP4.001", 1, mime="x/row"), vol(421, "N.MP4.002", 1), vol(430, "O.mkv.001", 1),
              vol(431, "O.mkv.002", 1)]},
]

PARTS = [{"part_index": 1, "message_id": 11, "size_bytes": 10, "telegram_filename": "dir/A.mkv.001"},
         {"part_index": 2, "message_id": 12, "size_bytes": 5, "telegram_filename": "A.mkv.002"},
         {"part_index": 3, "message_id": 13, "size_bytes": 20, "telegram_filename": None}]

RANGES = [
    {"parts": PARTS, "start": 0, "end": 0}, {"parts": PARTS, "start": 0, "end": 34}, {"parts": PARTS, "start": 9, "end": 10},
    {"parts": PARTS, "start": 10, "end": 14}, {"parts": PARTS, "start": 14, "end": 15}, {"parts": PARTS, "start": 5, "end": 10**9},
    {"parts": PARTS, "start": 34, "end": 34}, {"parts": PARTS, "start": 35, "end": 40}, {"parts": PARTS, "start": -1, "end": 3},
    {"parts": PARTS, "start": 5, "end": 4}, {"parts": PARTS, "start": 0, "end": 3, "total": 35}, {"parts": PARTS, "start": 0, "end": 3, "total": 36},
    {"parts": list(reversed(PARTS)), "start": 8, "end": 20}, {"parts": [], "start": 0, "end": 0},
    {"parts": [PARTS[0], PARTS[2]], "start": 0, "end": 0}, {"parts": [PARTS[0], dict(PARTS[1], part_index=1)], "start": 0, "end": 0},
    {"parts": [PARTS[0], dict(PARTS[1], size_bytes=0)], "start": 0, "end": 0},
    {"parts": [PARTS[0], dict(PARTS[1], message_id=0)], "start": 0, "end": 3}, {"parts": [PARTS[0], dict(PARTS[1], message_id=0)], "start": 0, "end": 12},
    {"parts": [dict(PARTS[0], part_index="1"), dict(PARTS[1], part_index=2.0, size_bytes="5", message_id="12")], "start": 3, "end": 12},
]

PACKETS = [
    {"name": "cuts before each part grows past the target",
     "vprobe": "0\n", "packets": "0,0.000000,0.000000,100,K__\n1,0.010000,N/A,10,K_\n0,1.000000,1.0,100,__\n0,2.000000,2.0,100,K_\n"
                                 "0,3.000000,3.0,100,__\n0,4.000000,4.0,100,K_\n0,5.0,5.0,100,K_\n0,6.0,6.0,100,K_\n", "target": 250},
    {"name": "the video stream is not the first", "vprobe": "1", "packets": "0,0,0,50,K\n1,0,0,50,K\n1,1,1,50,K\n1,2,2,50,K\n0,2.5,,999,K\n1,3,3,50,K",
     "target": 60},
    {"name": "N/A pts uses dts, bad lines are skipped", "vprobe": "0",
     "packets": "0,N/A,0.5,10,K\n0,,1.5,10,K\nbad\n0,x,1,10,K\n0,2.5,2.5,ten,K\n0,3.5,3.5,10,K\n0,4.5,4.5,10\n", "target": 15},
    {"name": "one keyframe is not enough", "vprobe": "0", "packets": "0,0,0,10,K\n0,1,1,10,_", "target": 1},
    {"name": "no packets", "vprobe": "0", "packets": "", "target": 1},
    {"name": "an empty stream index means 0", "vprobe": "", "packets": "0,0,0,10,K\n0,1,1,10,K\n0,2,2,10,K\n0,3,3,10,K", "target": 5},
    {"name": "a blank stream index stops it", "vprobe": " \n", "packets": "0,0,0,10,K\n0,1,1,10,K\n0,2,2,10,K", "target": 5},
    {"name": "a bad stream index stops it", "vprobe": "v", "packets": "0,0,0,10,K\n0,1,1,10,K", "target": 5},
    {"name": "FFprobe failing", "vprobe": "0", "vprobe_code": 1, "packets": "0,0,0,10,K\n0,1,1,10,K", "target": 5},
    {"name": "packets unsorted", "vprobe": "0", "packets": "0,3,3,10,K\n0,1,1,10,K\n0,0,0,10,K\n0,2,2,10,K\n0,4,4,10,K", "target": 15},
    {"name": "keyframes at the same time are cut once, never at 0", "vprobe": "0",
     "packets": "0,0,0,100,K\n0,0,0,100,K\n0,1,1,100,K\n0,1,1,100,K\n0,2,2,100,K\n0,2,2,100,K\n0,3,3,100,K", "target": 50},
    {"name": "a big first part", "vprobe": "0", "packets": "0,0,0,1000,K\n0,1,1,10,K\n0,2,2,10,K\n0,3,3,10,K", "target": 5},
]

VIDEO_PROBE = json.dumps({"format": {"duration": "100.0"}, "streams": [{"codec_type": "video"}, {"codec_type": "audio"}]})
GOOD_PACKETS = "".join(f"0,{t}.0,{t}.0,10,K\n" for t in range(0, 100))

SPLITS = [
    {"name": "fits first time (packed cuts)", "source": "Movie.mkv", "size": 1000, "limit": 400,
     "probe": {"stdout": VIDEO_PROBE}, "vprobe": {"stdout": "0\n"}, "packets": {"stdout": GOOD_PACKETS}, "ffmpeg": [{"sizes": [350, 350, 300]}]},
    {"name": "an mp4 keeps mp4 and its own logical name", "source": "clip.MOV", "size": 1000, "limit": 400, "logical": "dir/Holiday.mov",
     "probe": {"stdout": VIDEO_PROBE}, "vprobe": {"stdout": "0"}, "packets": {"stdout": ""}, "ffmpeg": [{"sizes": [300, 300, 300, 100]}]},
    {"name": "a part too big re-packs with a smaller target", "source": "Movie.mkv", "size": 1000, "limit": 400,
     "probe": {"stdout": VIDEO_PROBE}, "vprobe": {"stdout": "0"}, "packets": {"stdout": GOOD_PACKETS},
     "ffmpeg": [{"sizes": [500, 500]}, {"sizes": [390, 0, 390, 220]}]},
    {"name": "a part of exactly the limit fits", "source": "Movie.mkv", "size": 1000, "limit": 400, "probe": {"stdout": VIDEO_PROBE},
     "vprobe": {"code": 1}, "packets": {"stdout": ""}, "ffmpeg": [{"sizes": [400, 400, 200]}]},
    {"name": "by time, then shorter segments", "source": "Movie.avi", "size": 1000, "limit": 400,
     "probe": {"stdout": VIDEO_PROBE}, "vprobe": {"code": 1}, "packets": {"stdout": ""},
     "ffmpeg": [{"sizes": [600, 400]}, {"sizes": [380, 380, 240]}]},
    {"name": "a keyframe interval above the limit", "source": "Movie.avi", "size": 1000, "limit": 400,
     "probe": {"stdout": json.dumps({"format": {"duration": "4"}, "streams": [{"codec_type": "video"}]})}, "vprobe": {"code": 1},
     "packets": {"stdout": ""}, "ffmpeg": [{"sizes": [800, 200]}]},
    {"name": "eight tries are not enough", "source": "Movie.mkv", "size": 10**6, "limit": 1000,
     "probe": {"stdout": json.dumps({"format": {"duration": "100000"}, "streams": [{"codec_type": "video"}]})}, "vprobe": {"code": 1},
     "packets": {"stdout": ""}, "ffmpeg": [{"sizes": [1001]}] * 8},
    {"name": "FFmpeg failing", "source": "Movie.mkv", "size": 1000, "limit": 400, "probe": {"stdout": VIDEO_PROBE}, "vprobe": {"code": 1},
     "packets": {"stdout": ""}, "ffmpeg": [{"code": 1, "stderr": "  boom " + "x" * 600, "sizes": [10]}]},
    {"name": "FFmpeg making nothing", "source": "Movie.mkv", "size": 1000, "limit": 400, "probe": {"stdout": VIDEO_PROBE},
     "vprobe": {"code": 1}, "packets": {"stdout": ""}, "ffmpeg": [{"sizes": [0]}]},
    {"name": "FFprobe failing", "source": "Movie.mkv", "size": 1000, "limit": 400, "probe": {"code": 2}},
    {"name": "no duration", "source": "Movie.mkv", "size": 1000, "limit": 400, "probe": {"stdout": json.dumps({"format": {}, "streams": []})}},
    {"name": "no video", "source": "Movie.mkv", "size": 1000, "limit": 400,
     "probe": {"stdout": json.dumps({"format": {"duration": 5}, "streams": [{"codec_type": "audio"}]})}},
    {"name": "an empty FFprobe answer", "source": "Movie.mkv", "size": 1000, "limit": 400, "probe": {"stdout": ""}},
    {"name": "no limit", "source": "Movie.mkv", "size": 1000, "limit": 0},
    {"name": "an empty source", "source": "Movie.mkv", "size": 0, "limit": 10},
    {"name": "a missing source", "source": None, "limit": 10},
    {"name": "no safe name", "source": "Movie.mkv", "size": 10, "limit": 10, "logical": "a/.."},
]


class Script:
    """FFmpeg and FFprobe as a case says they answer."""

    def __init__(self, case, root: Path):
        self.case, self.root, self.ffmpeg_calls, self.log = case, root, 0, []

    def shown(self, a: str) -> str:
        return a.replace(str(self.root), "<root>")

    def run(self, args, capture_output=True, text=True, check=False):
        args = [str(a) for a in args]
        self.log.append([self.shown(a) for a in args])
        if args[0] == "ffmpeg":
            step = self.case["ffmpeg"][min(self.ffmpeg_calls, len(self.case["ffmpeg"]) - 1)]
            self.ffmpeg_calls += 1
            pattern = args[-1]
            for i, size in enumerate(step.get("sizes", [])):
                with open(pattern.replace("%05d", f"{i:05d}"), "wb") as f:
                    f.truncate(size)
            out = step
        elif "-show_format" in args:
            out = self.case["probe"]
        elif "-select_streams" in args:
            out = self.case["vprobe"]
        else:
            out = self.case["packets"]
        code = int(out.get("code", 0))
        if check and code:
            raise subprocess.CalledProcessError(code, args)
        return SimpleNamespace(returncode=code, stdout=out.get("stdout", ""), stderr=out.get("stderr", ""))


def split_case(case) -> dict:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        script = Script(case, root)
        sf.subprocess = SimpleNamespace(run=script.run, CalledProcessError=subprocess.CalledProcessError)
        source = root / "in" / (case["source"] or "absent.mkv")
        source.parent.mkdir()
        if case["source"] is not None:
            with open(source, "wb") as f:
                f.truncate(case["size"])
        out = root / "out"
        try:
            got = sf.split_video_into_playable_parts(source, out, case["limit"], logical_filename=case.get("logical"),
                                                     ffmpeg_path=case.get("ffmpeg_path", "ffmpeg"), ffprobe_path="ffprobe")
            answer = {"logical_filename": got.logical_filename, "total_size": got.total_size,
                      "volumes": [[v.index, script.shown(str(v.path)), v.size] for v in got.volumes]}
        except Exception as e:  # noqa: BLE001 - the class is what is recorded
            answer = {"error": type(e).__name__, "text": script.shown(str(e))}
        left = sorted(str(p.relative_to(root)) + ("/" if p.is_dir() else f" {p.stat().st_size}") for p in root.rglob("*"))
    sf.subprocess = subprocess
    return {**case, "answer": answer, "commands": script.log, "left": left}


def packed(case) -> list:
    script = Script({"vprobe": {"stdout": case["vprobe"], "code": case.get("vprobe_code", 0)}, "packets": {"stdout": case["packets"]}},
                    Path("/nowhere"))
    sf.subprocess = SimpleNamespace(run=script.run, CalledProcessError=subprocess.CalledProcessError)
    try:
        return {"cuts": sf._size_packed_cut_times("ffprobe", Path("in.mkv"), case["target"]), "runs": len(script.log)}
    finally:
        sf.subprocess = subprocess


def ranged(case) -> dict:
    try:
        got = sf.map_split_range(case["parts"], case["start"], case["end"], total_size=case.get("total"))
        return {"ranges": [vars(r) for r in got]}
    except ValueError as e:
        return {"error": type(e).__name__, "text": str(e)}


def build() -> str:
    def recognized(n):
        v = sf.recognize_split_volume(n)
        return None if v is None else [v.logical_filename, v.index, v.suffix_width]
    cases = {
        "names": [[n, recognized(n)] for n in NAMES],
        "expected": [[*e, sf.split_part_expected_name(*e)] for e in EXPECTED],
        "inventories": [{**c, "groups": sf.discover_telegram_split_groups(c["rows"])} for c in INVENTORIES],
        "ranges": [{**c, **ranged(c)} for c in RANGES],
        "packets": [{**c, **packed(c)} for c in PACKETS],
        "splits": [split_case(c) for c in SPLITS],
    }
    return json.dumps(cases, indent=1, sort_keys=True, ensure_ascii=False) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text() != text:
            sys.exit(f"{OUT} is out of date: run python tools/parity/gen_split_files_vectors.py")
        print("up to date")
        return
    OUT.write_text(text)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
