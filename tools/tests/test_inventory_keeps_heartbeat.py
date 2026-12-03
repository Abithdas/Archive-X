"""The channel inventory's blocking reads and writes keep the job's heartbeat while they wait for the database lock.

A transfer was stopped by the watchdog ("heartbeat_lag" after 90 s, the child job then ended CANCELLED) because the inventory's last steps waited for the
write lock with nothing telling the watchdog the job was alive."""
import asyncio
import inspect
import os
import re
import sys
import tempfile
import threading
from pathlib import Path

os.environ.update(ARCHIVE_X_DATA_DIR=tempfile.mkdtemp(prefix="axinv_"), ARCHIVE_X_AUTO_OPEN_BROWSER="0", ARCHIVE_X_LOCAL_RESCAN="0")
sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from telegram_archive.engines import metadata_channel_pipeline as mcp  # noqa: E402


class _Ctx:
    def __init__(self):
        self.seen = []

    async def cancellable(self, factory, *, timeout=None, activity=False):
        self.seen.append(activity)
        return await factory()


def test_off_loop_runs_in_a_thread_as_supervised_activity():
    ctx = _Ctx()
    main = threading.get_ident()
    got = asyncio.run(mcp._off_loop(ctx, lambda a, b: (a + b, threading.get_ident()), 2, 3))
    assert got[0] == 5 and got[1] != main
    assert ctx.seen == [True]


def test_the_inventory_has_no_bare_thread_hops_or_loop_side_lock_holds():
    src = inspect.getsource(mcp._discover_and_store_inventory)
    assert "await asyncio.to_thread" not in src
    # the only lock holds left on the loop are the rare error path of a broken split group
    assert len(re.findall(r"^\s{8,16}with ctx\.db\.lock:", src, re.M)) <= 12
