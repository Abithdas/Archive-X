"""File names in the release shapes the general parser used to miss still give a studio, date and performer clue (search evidence only)."""
import os
import sys
import tempfile
from pathlib import Path

import pytest

os.environ.update(ARCHIVE_X_DATA_DIR=tempfile.mkdtemp(prefix="axrel_"), ARCHIVE_X_AUTO_OPEN_BROWSER="0", ARCHIVE_X_LOCAL_RESCAN="0")
sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from telegram_archive.metadata.filename_matching import extract_filename_parameters as extract  # noqa: E402


def clue(name):
    r = extract(None, name)
    return r["studio"], r["date"], (r["performers"] or r["performer_candidates"] or [None])[0]


@pytest.mark.parametrize("name,studio,date,who", [
    # a studio name that ends in digits no longer swallows the date
    ("BangBros18.24.12.29.Cheerleader.Kait.XXX.1080p.HEVC.x265.PRT.mp4", "BangBros18", "2024-12-29", "Cheerleader Kait"),
    ("AllOver30.25.01.04.Isadora.Silva.XXX.1080p.HEVC.x265.PRT.mp4", "AllOver30", "2025-01-04", "Isadora Silva"),
    # a scene code or episode number before the name
    ("GangbangCreampie_24_04_26_G412_Sona_Bella_XXX_1080p_HEVC_x265_PRT.mp4", "GangbangCreampie", "2024-04-26", "Sona Bella"),
    ("HookupHotshot_24_12_27_Episode_406_Natalie_Brooks_XXX_1080p_HEVC.mp4", "HookupHotshot", "2024-12-27", "Natalie Brooks"),
    # a single capital initial belongs to the name
    ("GirlsOutWest.24.12.29.Bella.D.Bride.XXX.1080p.HEVC.x265.PRT.mp4", "GirlsOutWest", "2024-12-29", "Bella D"),
    # an episode number instead of a date
    ("FuckingPornstars.E68.Sara.Retali.XXX.1080p.HEVC.x265.PRT.mp4", "FuckingPornstars", None, "Sara Retali"),
    # platform and year, then the creator
    ("OnlyFans_2023_Musclebarbie_Primal_Instincts_XXX_1080p.mp4", "OnlyFans", None, "Musclebarbie Primal"),
    # the site first, then the cast
    ("AnalMom_com_Natasha_Nice_Have_Yourself_a_Merry_Anal_Xmas.mp4", "AnalMom.com", None, "Natasha Nice"),
    # a network, a series, a number
    ("PDP_HerLimit_Polly_Pons_Asian_Girl_Destroyed_In_Anal_Sex.mp4", "PDP HerLimit", None, "Polly Pons"),
    # a date at the end of the name
    ("Assylum_Leah_Winters_Sadistic_Sustenance_24_04_2020_1080P01.mp4", "Assylum", "2020-04-24", "Leah Winters"),
    # a dash straight after the bracket, and a textual date
    ("[Brazzers.com] Tru Kait - Blindfolded Cheater Oct 30, 2020.mp4", "Brazzers.com", "2020-10-30", None),
])
def test_release_shapes_give_clues(name, studio, date, who):
    got_studio, got_date, got_who = clue(name)
    assert got_studio and got_studio.strip("[]") == studio
    assert got_date == date
    if who:
        assert got_who == who


def test_names_the_general_parser_already_read_are_unchanged():
    got = clue("Blacked.24.05.01.Emily.Willis.Title.Words.XXX.1080p.mp4")
    assert got[0] == "Blacked" and got[1] == "2024-05-01" and got[2] and got[2].startswith("Emily")


def test_initials_are_not_a_performer():
    assert clue("[AnalMom.com] SV - Some Title.mp4")[2] in (None, "")


def test_a_title_word_is_not_taken_as_a_second_name():
    assert clue("Nubiles_24_12_25_Nikoletta_I_Missed_You_XXX_1080p.mp4")[2] == "Nikoletta"
