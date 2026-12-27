"""What the page is sent when something fails is Archive X's own words; the reason (an exception's text, a provider's or the system's
reply) goes to the log. And a reader that may be logged or written to a file reads plain settings only, never a secret."""
import os
import sys
import tempfile

import pytest

os.environ.update(ARCHIVE_X_DATA_DIR=tempfile.mkdtemp(prefix="axerrlog_"), ARCHIVE_X_AUTO_OPEN_BROWSER="0", ARCHIVE_X_LOCAL_RESCAN="0")
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.dirname(__file__))))

from telegram_archive import config  # noqa: E402
from telegram_archive.core import job_results, media_deps, swallowed  # noqa: E402
from telegram_archive.core.database import Database  # noqa: E402
from telegram_archive.engines import screen_identify as sid  # noqa: E402


@pytest.fixture()
def db():
    d = Database(os.path.join(tempfile.mkdtemp(prefix="axerrlog_db_"), "archive.sqlite3"))
    yield d
    d.close()


def test_a_plain_setting_is_read_and_a_secret_is_refused(db):
    db.set_setting("collection_dir", "D:/Collection")
    assert db.plain_setting("collection_dir") == "D:/Collection" and db.plain_setting("missing", "x") == "x"
    secret = sorted(config.SECRET_KEYS)[0]
    db.set_setting(secret, "s3cr3t-value")
    assert db.setting(secret) == "s3cr3t-value"                       # the secrets store still answers setting()
    with pytest.raises(ValueError, match="is a secret"):
        db.plain_setting(secret)


def test_job_state_and_results_read_plain_settings(db):
    db.set_setting(job_results._key("j1"), {"ok": True})
    assert job_results.read(db, "j1") == {"ok": True}


def test_the_key_check_says_what_to_do_without_repeating_the_provider():
    reply = "Invalid API key! internal-trace-id 0xdeadbeef"
    for provider, status in (("omdb", 401), ("tmdb", 401), ("opensubtitles", 403), ("tmdb", 500)):
        said = sid.key_trouble(provider, sid.ProviderError(status, reply))
        assert reply not in said and "0xdeadbeef" not in said
    assert sid.key_trouble("omdb", sid.ProviderError(401, reply)).startswith("OMDb does not recognise this key")
    assert sid.key_trouble("tmdb", sid.ProviderError(500, reply)) == "The provider answered 500. What it said is in the activity log."
    assert sid.key_trouble("omdb", OSError("[Errno 111] Connection refused at 10.0.0.7")) == "Could not reach the provider. The reason is in the activity log."


def test_a_module_that_cannot_be_imported_is_said_and_its_reason_logged():
    ok, error, version = media_deps._try_import("archive_x_no_such_module_here")
    assert (ok, error, version) == (False, media_deps.IMPORT_FAILED, None)
    noted = [row for row in swallowed.snapshot() if row["where"] == "media_deps.import archive_x_no_such_module_here"]
    assert noted and noted[0]["error"] == "ModuleNotFoundError" and "archive_x_no_such_module_here" in noted[0]["message"]


def test_a_speech_model_that_cannot_load_is_said_and_its_reason_logged():
    import asyncio

    from telegram_archive.playback import captions

    class Broken:
        def prepare(self):
            raise RuntimeError("CUDA driver 12.9 at C:/secret/path not found")

    svc = captions.CaptionService(tempfile.mkdtemp(prefix="axerrlog_cap_"), engine=Broken())
    svc.model_state = "preparing"
    asyncio.run(svc._prepare())
    assert (svc.model_state, svc.model_error) == ("error", captions.MODEL_FAILED)
    assert any(row["where"] == "captions.prepare" and "CUDA driver" in row["message"] for row in swallowed.snapshot())
