"""A caption model prepare that is cancelled (its event loop went away) does not leave the service "preparing" for good."""
import asyncio
import os
import sys
import threading

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.dirname(__file__))))

from telegram_archive.playback.captions import CaptionService  # noqa: E402


class SlowEngine:
    def __init__(self):
        self.release = threading.Event()
        self.calls = 0

    def prepare(self):
        self.calls += 1
        self.release.wait(1)


def test_a_cancelled_prepare_is_started_again(tmp_path):
    engine = SlowEngine()
    svc = CaptionService(tmp_path, engine=engine)
    assert svc.model_state == "idle"

    async def first():
        assert svc.ensure_ready() is False
        await asyncio.sleep(0.05)
        svc._prep.cancel()                       # what happens when the loop running it is closed mid-way
        await asyncio.sleep(0.05)

    asyncio.run(first())
    assert svc.model_state == "idle", svc.model_state
    engine.release.set()

    async def second():
        assert svc.ensure_ready() is False       # started again, not stuck
        await svc._prep
    asyncio.run(second())
    assert svc.model_state == "ready" and engine.calls == 2
