"""Telegram shortens file names and drops brackets without leaving a space. The upload is still the right file: it must verify, so the source is removed."""
import asyncio
from types import SimpleNamespace

from telegram_archive.engines.media_utils import verify_destination_pair


class _Client:
    def __init__(self, video_name, video_id=10):
        self.msgs = {
            video_id: SimpleNamespace(id=video_id, video=object(), file=SimpleNamespace(name=video_name, size=1), photo=None, document=None),
            video_id + 1: SimpleNamespace(id=video_id + 1, video=None, file=SimpleNamespace(name=None, size=1), photo=object(), document=None),
        }

    async def get_messages(self, _dest, ids):
        return self.msgs.get(ids)


def _verify(expected, got):
    return asyncio.run(verify_destination_pair(_Client(got), 1, 10, 11, expected_video_name=expected))


def test_brackets_dropped_without_a_space_still_verify():
    ok, why = _verify("[Site](720P - Lq][Date] Starring - Title Stormy Daniels Hardcore Sex Tape With Keiran Lee - Hornyfanz.MP4",
                      "Site720P_LqDate_Starring_Title_Stormy_Daniels_Hardcore_Sex_Tape.MP4")
    assert ok, why


def test_a_comma_list_cut_short_still_verifies():
    ok, why = _verify("360p_RayVeness[Pornstar, Hardcore, Anal, DP. Deepthroat, Blowjob, Big Tits, Ass to mouth, Pussy to mouth, Cum swallow].mp4",
                      "360p_RayVenessPornstar,_Hardcore,_Anal,_DP_Deepthroat,_Blowjob,.mp4")
    assert ok, why


def test_a_different_file_still_fails():
    ok, why = _verify("Some Long Title About One Thing Entirely.mp4", "Another Long Title About Something Else Entirely.mp4")
    assert not ok and "filename mismatch" in why
