"""The fake Telegram (fake_telegram.py) under Archive X's own code: the shared range reader (`core/aligned_telegram_range.py`) runs on it
unpatched, so what it does with Telegram's rules (precise ranges, an expired file reference, a FloodWait) is seen here without an account."""
from __future__ import annotations

import asyncio

import pytest
from telethon import errors, functions, types

from fake_telegram import ONE_KIB, ONE_MIB, FakeTelegram, FakeUpload, document_bytes
from telegram_archive.core import aligned_telegram_range as atr

CHANNEL = -1001000000001
DOC = 7001
SIZE = 3 * ONE_MIB + 500


def world(**extra):
    return {"channels": [{"id": CHANNEL, "title": "Source", "messages": [
        {"id": 10, "text": "clip", "document": {"id": DOC, "name": "clip.mp4", "mime": "video/mp4", "size": SIZE,
                                                "video": {"w": 1280, "h": 720, "duration": 30.0}}}]}], **extra}


async def message(tg):
    return await tg.get_messages(CHANNEL, ids=10)


def read(tg, msg, offset, amount):
    return asyncio.run(atr.fetch_aligned_range(tg, msg, offset, amount, cache_policy="none"))


def test_a_read_across_megabytes_at_an_odd_offset_gives_the_exact_bytes_in_precise_requests():
    tg = FakeTelegram(world())
    msg = asyncio.run(message(tg))
    data = read(tg, msg, 1_000_001, 2_100_000)
    assert data == document_bytes(DOC, 1_000_001, 2_100_000)
    assert tg.calls["get_file"] == 3          # split at the 1 MiB boundaries: ..1 MiB, 1..2 MiB, 2 MiB..the end
    tail = read(tg, msg, SIZE - 100, 1000)    # past the end: only what the file has
    assert tail == document_bytes(DOC, SIZE - 100, 100)


def test_an_expired_file_reference_is_refreshed_once_from_the_message_and_the_read_completes():
    tg = FakeTelegram(world(reference_lifetime=2))
    msg = asyncio.run(message(tg))
    assert read(tg, msg, 0, 3 * ONE_MIB) == document_bytes(DOC, 0, 3 * ONE_MIB)
    assert tg.calls["get_messages"] == 2      # the first read of the message, then one refresh when the reference expired
    assert msg.document.file_reference == tg.reference(DOC)


def test_a_floodwait_is_waited_once_and_the_second_reaches_the_caller(monkeypatch):
    slept = []

    async def sleep(seconds, *_a, **_k):
        slept.append(seconds)

    tg = FakeTelegram(world(faults=[{"method": "get_file", "call": 1, "error": "flood_wait", "seconds": 7},
                                    {"method": "get_file", "call": 3, "error": "flood_wait", "seconds": 9},
                                    {"method": "get_file", "call": 4, "error": "flood_wait", "seconds": 11}]))
    msg = asyncio.run(message(tg))
    monkeypatch.setattr(atr.asyncio, "sleep", sleep)
    assert read(tg, msg, 0, ONE_MIB) == document_bytes(DOC, 0, ONE_MIB)
    assert slept == [7]
    with pytest.raises(errors.FloodWaitError) as raised:
        read(tg, msg, 0, ONE_MIB)
    assert raised.value.seconds == 11 and slept == [7, 9]


def test_telegram_refuses_ranges_that_are_not_precise():
    tg = FakeTelegram(world())
    doc = asyncio.run(message(tg)).document
    loc = types.InputDocumentFileLocation(id=doc.id, access_hash=doc.access_hash, file_reference=doc.file_reference, thumb_size="")

    def get(offset, limit):
        return asyncio.run(tg(functions.upload.GetFileRequest(location=loc, offset=offset, limit=limit, precise=True)))

    with pytest.raises(errors.OffsetInvalidError):
        get(512, ONE_KIB)
    with pytest.raises(errors.LimitInvalidError):
        get(ONE_MIB - ONE_KIB, 2 * ONE_KIB)   # crosses a 1 MiB boundary
    with pytest.raises(errors.LimitInvalidError):
        get(0, 1000)
    assert len(get(ONE_MIB - ONE_KIB, ONE_KIB).bytes) == ONE_KIB


def test_history_comes_newest_first_in_pages_of_a_hundred():
    tg = FakeTelegram({"channels": [{"id": CHANNEL, "messages": [{"id": i, "text": str(i)} for i in range(1, 251)]}]})

    async def all_ids():
        return [m.id async for m in tg.iter_messages(CHANNEL)]

    assert asyncio.run(all_ids()) == list(range(250, 0, -1))
    assert tg.calls["get_history"] == 3


def test_upload_forward_edit_and_delete_change_the_world():
    tg = FakeTelegram({"channels": [{"id": CHANNEL, "messages": []}, {"id": -1001000000002, "messages": []}]})

    async def go():
        sent = await tg.send_file(CHANNEL, FakeUpload("big.mkv", 4 * 1024**3, "video/x-matroska"), caption="Big")
        moved = await tg.forward_messages(-1001000000002, sent, from_peer=CHANNEL)
        await tg.edit_message(-1001000000002, moved, "Big (2026)")
        with pytest.raises(errors.MessageNotModifiedError):
            await tg.edit_message(-1001000000002, moved, "Big (2026)")
        await tg.delete_messages(CHANNEL, [sent.id])
        return sent, await tg.get_messages(-1001000000002, ids=moved.id), await tg.get_messages(CHANNEL, ids=sent.id)

    sent, moved, gone = asyncio.run(go())
    assert sent.file.size == 4 * 1024**3 and gone is None
    assert moved.text == "Big (2026)" and moved.document.id == sent.document.id and moved.fwd_from is not None


def test_the_blocking_range_reader_reaches_telegram_and_shares_its_blocks():
    """`DirectTelegramRangeSource` (core/telegram_range_transport.py), the reader of metadata matching, page enrichment and the
    settings and entity probes. It used to claim a block in the shared cache, then ask for it with `cache_policy="coalesce"`,
    which saw its own claim and waited 90 s for itself, retried, and never asked Telegram."""
    import importlib
    import threading

    from telegram_archive.core import scan_range_cache
    from telegram_archive.core.telegram_range_transport import DirectTelegramRangeSource

    importlib.reload(scan_range_cache)
    tg = FakeTelegram(world())
    loop = asyncio.new_event_loop()
    thread = threading.Thread(target=loop.run_forever, daemon=True)
    thread.start()
    try:
        msg = asyncio.run_coroutine_threadsafe(message(tg), loop).result(5)
        source = DirectTelegramRangeSource(tg, msg, loop)
        got: list = []
        reader = threading.Thread(target=lambda: got.append(source.get_range_sync(1000, 600_000)), daemon=True)
        reader.start()
        reader.join(10)
        assert got, "the reader is still waiting after 10 s"
        assert got[0] == document_bytes(DOC, 1000, 600_000)
        assert tg.calls["get_file"] == 2                     # two 512 KiB blocks
        again = DirectTelegramRangeSource(tg, msg, loop)     # another reader: the shared cache answers
        assert again.get_range_sync(5000, 10_000) == document_bytes(DOC, 5000, 10_000)
        assert tg.calls["get_file"] == 2
        assert scan_range_cache.stats()["inflight_ranges"] == 0
    finally:
        loop.call_soon_threadsafe(loop.stop)
        thread.join(5)
        importlib.reload(scan_range_cache)


def test_the_blocking_range_reader_refreshes_an_expired_file_reference():
    """Telegram expires a file reference; the reader reads the message again and goes on. It used to look up `self.entity`, which
    it never had: the refresh failed quietly and so did the read."""
    import importlib
    import threading

    from telegram_archive.core import scan_range_cache
    from telegram_archive.core.telegram_range_transport import DirectTelegramRangeSource

    importlib.reload(scan_range_cache)
    tg = FakeTelegram(world(reference_lifetime=1))
    loop = asyncio.new_event_loop()
    thread = threading.Thread(target=loop.run_forever, daemon=True)
    thread.start()
    try:
        msg = asyncio.run_coroutine_threadsafe(message(tg), loop).result(5)
        source = DirectTelegramRangeSource(tg, msg, loop)
        got: list = []
        reader = threading.Thread(target=lambda: got.append(source.get_range_sync(0, 2 * ONE_MIB)), daemon=True)
        reader.start()
        reader.join(10)
        assert got, "the reader failed, or is still busy after 10 s"
        assert got[0] == document_bytes(DOC, 0, 2 * ONE_MIB)
        assert tg.calls["get_messages"] >= 2                 # the first read, then one refresh per expiry
    finally:
        loop.call_soon_threadsafe(loop.stop)
        thread.join(5)
        importlib.reload(scan_range_cache)
