"""Record what Python's `metadata/screen_ids.parse_name` gives for movie and episode file names.

    python tools/parity/gen_screen_names_vectors.py          # rewrite crates/ax-core/tests/screen_names_cases.json
    python tools/parity/gen_screen_names_vectors.py --check  # fail if the file is out of date

The names are the conventions the function documents (SxxEyy, 1x02, a year, ids written into the name, season folders, bare episode numbers),
release tags, and names built to trip Python's own rules for words, digits, spaces and case (`İ`, `ı`, `ſ`, the Kelvin sign, Arabic-Indic and
full-width digits, no-break spaces, U+001C), plus a seeded random mix of the pieces. Names with a line break are left out: the Rust version
hands those to Python (`$` also matches before a final one).
"""
import json
import random
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-core" / "tests" / "screen_names_cases.json"

NAMES = [
    "", " ", ".", "..", ".mkv", "..mkv", "a", "a.b.c", "The.Matrix.1999.1080p.BluRay.x264-SPARKS.mkv", "The Matrix (1999).mkv", "The Matrix [1999].mkv",
    "2001 A Space Odyssey 1968.mkv", "1917 (2019).mp4", "2012.mkv", "1984.avi", "Blade Runner 2049 (2017) 2160p UHD HDR10 DV.mkv",
    "Breaking.Bad.S01E02.720p.HDTV.x264.mkv", "breaking bad s1e2.mkv", "Breaking Bad - S01E02E03 - Cat's in the Bag.mkv", "Show.1x02.mkv", "Show 10x123.mkv",
    "Show.S01.E02.mkv", "Show.S01_E02.mkv", "Show S01-E02-E03.mkv", "ShowS01E02.mkv", "xS01E02x.mkv", "S01E02.mkv", "s01e02", "Show Name/Season 1/S01E02.mkv",
    "Show Name/Season 01/S01E02.mkv", "Show Name/S2/S01E05.mkv", "Show Name/Season 2/07.mkv", "Show Name/Season 2/E07.mkv", "Show Name/Season 2/ep 7.mkv",
    "Show Name/Season 2/Episode.07.mkv", "Show Name/Series 3/12.mkv", "Show Name/Season 2/1234.mkv", "Season 2/07.mkv", "/Season 2/07.mkv", "Show//Season 2//07.mkv",
    "C:\\Media\\Show Name\\Season 1\\S01E02.mkv", "D:\\Films\\Heat (1995)\\Heat.1995.mkv", "Show Name/Season 1/Specials/S00E01.mkv",
    "The Office (US) {tmdb-2316} - S02E01.mkv", "Heat [tmdbid-949].mkv", "Heat tmdbid=949.mkv", "Heat (tmdb 949).mkv", "Heat tt0113277.mkv", "Heat [imdbid-tt0113277].mkv",
    "Heat {imdb-tt0113277} {tmdb-949} 1995.mkv", "tt0113277", "TMDB-949", "Heat TT0113277.mkv", "Heat tt12345.mkv", "Heat tt1234567890.mkv", "a tmdb949 b tmdb949.mkv",
    "Movie.Name.2020.PROPER.REPACK.EXTENDED.UNRATED.Directors.Cut.mkv", "Movie [Group] Name [x265].mkv", "Movie - .mkv", "- Movie -.mkv", "Movie.-.Part.mkv",
    "Movie.Name.2020.MULTi.DUAL.AUDiO.mkv", "Movie.NF.AMZN.HMAX.DSNP.ATVP.WEB-DL.mkv", "Movie YIFY YTS RARBG.mkv", "Movie (2020", "Movie [2020", "Movie (2020) (",
    "Movie 2020 [", "1999", "(1999)", "19999", "1899.mkv", "2100.mkv", "Movie 1999 2000.mkv", "Movie.1999.Remastered.2020.mkv", "AB1999.mkv", "A 1999.mkv",
    "Amélie (2001).mkv", "Léon.The.Professional.1994.mkv", "千と千尋の神隠し (2001).mkv", "Старик S01E02.mkv", "Show S٠١E٠٢.mkv", "Movie ٢٠٢١.mkv",
    "Movie (２０２１).mkv", "Movie 20２1.mkv", "Show １x02.mkv", "İstanbul S01E02.mkv", "ıstanbul s01e02.mkv", "ſhow ſ01e02.mkv", "Show Ｓ01E02.mkv",
    "Kelvin 4K.mkv", "Movie 4K.mkv", "Movie.HDR10.HDR.DV.mkv", "Movie\u00a0Name\u00a02020.mkv", "Movie\x1cName 2020.mkv", "Movie\u2028Name.mkv", "Movie\u0085Name.mkv",
    "Show/Ｓeason 2/07.mkv", "Show/season ٢/07.mkv", "Show/Season 2/٠٧.mkv", "Show/SEASON 2/E07.mkv", "Show/Seaſon 2/07.mkv", "Show/Serİes 3/12.mkv", "Show/serıes 3/12.mkv", "Show/SERİES 3/S01E02.mkv", "Show/Season 1/epİsode 4.mkv", "Show/Season 1/ıd.mkv", "Show/ Season 2 /07.mkv",
    "Movie_Name_2020.mkv", "Movie__Name.mkv", "Movie...Name.mkv", "Show.S01E02.Title.2019.mkv", "Show (2019) S01E02.mkv", "Show 2019 S01E02.mkv",
    "e01.mkv", "Show/Season 1/e1.mkv", "Show/Season 1/x.mkv", "Show/Season 1/Show.mkv", "Movie.mkv.mkv", "Movie.", "Movie.tar.gz", "Show Name/Season 2/",
]
PIECES = ["Show", "Movie", "Name", "The", "S01E02", "s1e2", "1x02", "S01", "E02", "Season 2", "/", "\\", "2020", "(1999)", "[2019]", "tt0113277", "{tmdb-949}",
          "1080p", "x264", "WEB-DL", "HDR", "[Group]", " - ", ".", "_", " ", "-", "(", ")", "[", "]", "07", "ep", "İ", "ı", "ſ", "K", "é", "٢", "２", "\u00a0", "\x1c",
          ".mkv", ".mp4", "mkv", "a", "Specials", "Series 3"]


def main():
    from telegram_archive.metadata.screen_ids import parse_name
    rng = random.Random(20261215)
    names = list(NAMES)
    for _ in range(2000):
        names.append("".join(rng.choice(PIECES) for _ in range(rng.randint(1, 10))))
    out = [{"name": n, "parsed": parse_name(n)} for n in names if "\n" not in n]
    return json.dumps(out, ensure_ascii=False, indent=0) + "\n"


if __name__ == "__main__":
    text = main()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            sys.exit(f"{OUT.relative_to(ROOT)} is out of date: run python tools/parity/gen_screen_names_vectors.py")
        print("up to date")
    else:
        OUT.write_text(text, encoding="utf-8")
        print("wrote", OUT.relative_to(ROOT), f"({len(text) // 1024} KiB)")
