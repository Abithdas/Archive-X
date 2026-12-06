"""Telegram answers "message not modified" when the video already has the cover being attached. That is success, and it used to fail the upload."""
import asyncio
from types import SimpleNamespace

import pytest

from telegram_archive.engines import telegram_sender as ts


class MessageNotModifiedError(Exception):
    pass


class _Client:
    def __init__(self, has_cover_after):
        self.calls = 0
        self.after = has_cover_after

    async def __call__(self, request):
        self.calls += 1
        raise MessageNotModifiedError("Content of the message was not modified")

    async def get_messages(self, _entity, ids):
        media = SimpleNamespace(video_cover=object() if self.after else None, document=SimpleNamespace(video_cover=None))
        return SimpleNamespace(id=ids, media=media)


def _message():
    return SimpleNamespace(id=7, document=SimpleNamespace(id=1, access_hash=2, file_reference=b"x"), media=None)


@pytest.fixture(autouse=True)
def _telethon_input(monkeypatch):
    from telethon import utils
    monkeypatch.setattr(utils, "get_input_document", lambda d: object())


def test_not_modified_with_the_cover_in_place_is_success():
    client = _Client(has_cover_after=True)
    got = asyncio.run(ts._attach_local_video_cover(client, object(), _message(), object()))
    assert got.id == 7 and client.calls == 1, "it must not ask again"


def test_not_modified_without_a_cover_still_fails():
    client = _Client(has_cover_after=False)
    with pytest.raises(ts.LocalVideoCoverError):
        asyncio.run(ts._attach_local_video_cover(client, object(), _message(), object()))
