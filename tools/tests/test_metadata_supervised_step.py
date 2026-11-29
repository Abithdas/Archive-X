"""A long worker-thread step of the metadata run keeps the job's watchdog fed, and is skipped (not fatal) when it runs too long."""
import asyncio

from telegram_archive.engines import metadata_sync as ms


class _Log:
    def __init__(self): self.lines = []
    def log(self, message, level="INFO", **_): self.lines.append((level, message))


class _Ctx:
    def __init__(self, timeout_error=False):
        self.db = _Log(); self.seen = None; self.timeout_error = timeout_error
    async def cancellable(self, factory, *, timeout=None, activity=False):
        self.seen = (timeout, activity)                    # supervised: a timeout, and counted as active work
        if self.timeout_error:
            raise TimeoutError("too long")
        return await factory()


def test_a_step_runs_on_a_thread_under_the_jobs_supervision():
    ctx = _Ctx()
    got = asyncio.run(ms._supervised(ctx, lambda a, b: a + b, 2, 3, timeout=30.0))
    assert got == 5 and ctx.seen == (30.0, True)


def test_a_step_that_runs_too_long_is_skipped_with_a_log_line_not_failed():
    ctx = _Ctx(timeout_error=True)
    assert asyncio.run(ms._supervised(ctx, lambda: 1, timeout=5.0, what="Snapshot look")) is None
    assert ctx.db.lines and ctx.db.lines[0][0] == "WARN" and "Snapshot look" in ctx.db.lines[0][1]
