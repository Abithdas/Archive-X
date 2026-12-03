"""A long Telegram wait on a caption edit is reported to the sweep, which stops instead of meeting the same wait for every video."""
import asyncio
import os
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

os.environ.update(ARCHIVE_X_DATA_DIR=tempfile.mkdtemp(prefix="axcap_"), ARCHIVE_X_AUTO_OPEN_BROWSER="0")
sys.path.insert(0, str(Path(__file__).resolve().parents[2]))


class _Flood(Exception):
    seconds = 858


class _Client:
    async def get_entity(self, *_a, **_k):
        raise _Flood("A wait of 858 seconds is required (caused by EditMessageRequest)")


def test_the_sync_reports_the_flood_wait(tmp_path):
    from telegram_archive.core.database import Database
    from telegram_archive.engines.caption_sync import sync_catalogue_caption
    db = Database(tmp_path / "t.db")
    with db.lock:
        db.conn.execute("INSERT INTO media(id,source_channel,source_message_id,filename,title,status) VALUES(1,'-1001',10,'v.mp4','V','ACTIVE')")
        db.conn.commit()
    telegram = SimpleNamespace(connected=True, client=_Client())
    out = asyncio.run(sync_catalogue_caption(db, telegram, 1))
    assert out["ok"] is False
    assert out["flood_seconds"] == 858
    db.close()
