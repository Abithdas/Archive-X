"""Telegram's free-account download limit is one allowance for the whole account: a wait on the video being watched also holds the background downloads."""
import time

from telegram_archive.core.database import Database
from telegram_archive.core.governor import TransferGovernor


def test_a_wait_on_the_playback_lane_also_pauses_the_background_range_lane(tmp_path):
    g = TransferGovernor(Database(tmp_path / "g.db"))
    g.note_download_floodwait(12, lane="playback", request="GetFile", channel_id=-100, message_id=5)
    now = time.time()
    assert g._download_lane_pause_until["playback"] > now + 10
    assert g._download_lane_pause_until["range"] > now + 10          # snapshots and byte caches wait it out too


def test_a_wait_on_a_background_lane_does_not_stop_the_video(tmp_path):
    g = TransferGovernor(Database(tmp_path / "g2.db"))
    g.note_download_floodwait(9, lane="range", request="GetFile")
    assert g._download_lane_pause_until["range"] > time.time() + 5
    assert g._download_lane_pause_until["playback"] == 0.0
