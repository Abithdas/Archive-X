"""The player feed answers this PC only unless the user opened it to the network; a video whose Telegram data centre could not be connected to is reported as unreachable."""
import time
from types import SimpleNamespace

from telegram_archive import config
from telegram_archive.playback.stream_server import PlaybackEngine


def test_feed_default_is_this_pc_only(monkeypatch):
    import importlib
    monkeypatch.delenv("TELEGRAM_ARCHIVE_PLAYER_HOST", raising=False)
    assert importlib.reload(config).LOCAL_PLAYER_HOST == "127.0.0.1"
    monkeypatch.setenv("TELEGRAM_ARCHIVE_PLAYER_HOST", "0.0.0.0")
    assert importlib.reload(config).LOCAL_PLAYER_HOST == "0.0.0.0"
    monkeypatch.delenv("TELEGRAM_ARCHIVE_PLAYER_HOST")
    importlib.reload(config)


def _engine(dc, failed_ago=None, warm=False):
    e = object.__new__(PlaybackEngine)
    e.messages = {(1, 2): SimpleNamespace(document=SimpleNamespace(dc_id=dc))}
    if failed_ago is not None:
        e.__dict__["_unreachable_dcs"] = {dc: time.monotonic() - failed_ago}
    if warm:
        e.__dict__["_warm_dcs"] = {dc}
    return e


def test_unreachable_dc_is_reported_only_while_it_is_recent_and_not_connected():
    assert _engine(4, failed_ago=5).unreachable_dc(1, 2) == 4
    assert _engine(4, failed_ago=5, warm=True).unreachable_dc(1, 2) == 0        # it connected since
    assert _engine(4, failed_ago=5000).unreachable_dc(1, 2) == 0                # too long ago to say
    assert _engine(4).unreachable_dc(1, 2) == 0                                 # never failed
    assert _engine(4).unreachable_dc(9, 9) == 0                                 # unknown video
