"""A name guessed from the first words of a file name must not veto a provider scene whose cast fits part of it."""
import os
import sys
import tempfile
from pathlib import Path

os.environ.update(ARCHIVE_X_DATA_DIR=tempfile.mkdtemp(prefix="axtent_"), ARCHIVE_X_AUTO_OPEN_BROWSER="0", ARCHIVE_X_LOCAL_RESCAN="0")
sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from telegram_archive.metadata.pipeline import _filename_performer_conflict as conflict  # noqa: E402


def best(*names):
    return {"performers": list(names)}


def test_a_title_word_after_the_first_name_is_not_a_conflict():
    assert not conflict("PurexxxFilms - 2019.05.24 Ella Finds Trouble 1080p.mp4", best("Ella Hughes"), {}, {})


def test_a_whole_guess_in_the_cast_is_not_a_conflict():
    assert not conflict("Vixen_25_11_08_Bella_Spark_Beautiful_Blonde_Bella_Has_Wild_Outdoor.mp4", best("Bella Spark", "Jax"), {}, {})


def test_a_different_person_still_blocks_a_weak_match():
    assert conflict("Nubiles_24_12_25_Nikoletta_Title_XXX.mp4", best("Eden Ivy", "Marcus"), {"score": 0.5}, {})


def test_a_strong_match_outweighs_a_guessed_name():
    assert not conflict("Nubiles_24_12_25_Nikoletta_Title_XXX.mp4", best("Eden Ivy", "Marcus"), {"score": 0.95}, {})


def test_the_file_names_studio_picks_one_of_several_site_records():
    from telegram_archive.metadata.matching import _pick_by_filename_studio as pick
    a = {"id": "1", "studio": "Vixen"}
    b = {"id": "2", "studio": "Tushy"}
    assert pick([a, b], {"studio": "Vixen", "studio_candidates": ["Vixen"]}) is a
    assert pick([a, b], {"studio": "Vixen.com"}) is a
    assert pick([a, b], {"studio": "Blacked"}) is None
    assert pick([a, {"id": "3", "studio": "Vixen"}], {"studio": "Vixen"}) is None
    assert pick([a, b], {}) is None
