"""Each content mode lists only its own tasks (Operations, Transfers, the activity indicators); the other mode's tasks are only counted."""
import json

import pytest

from telegram_archive.core import job_mode
from telegram_archive.core.database import Database
from test_screen_home import H, _client

SFW, NSFW, UNKNOWN = "-1009000000001", "-1009000000002", "-1009000000099"


@pytest.fixture
def world(tmp_path):
    db = Database(tmp_path / "j.db")
    with db.lock:
        for cid, title, rating in ((SFW, "Films", "sfw"), (NSFW, "Adult", "nsfw")):
            db.conn.execute("INSERT INTO channels(telegram_id,title,role,in_library,content_rating,holds,updated_at) VALUES(?,?,'source',1,?,'video','2026-01-01')", (cid, title, rating))
        db.conn.commit()
    return db, _client(db)


def job(db, kind, source="", dest="", detail=None, status="RUNNING"):
    jid = db.create_job(kind, source, dest, False, detail=json.dumps(detail or {}))
    with db.lock:
        db.conn.execute("UPDATE jobs SET status=? WHERE id=?", (status, jid))
        db.conn.commit()
    return jid


def listed(c, url="/api/status"):
    return {j["id"] for j in c.get(url).json()["jobs"]}


def mode(c, which):
    assert c.post("/api/content-mode", json={"mode": which}, headers=H).json()["mode"] == which


def test_a_job_belongs_to_the_mode_of_its_channels(world):
    db, _ = world
    jobs = [
        {"id": "a", "source_channel": SFW, "destination_channel": "", "detail": "{}"},
        {"id": "b", "source_channel": NSFW, "destination_channel": "", "detail": "{}"},
        {"id": "c", "source_channel": "", "destination_channel": "", "detail": json.dumps({"source_channels": [int(SFW)], "destination_channel": SFW})},
        {"id": "d", "source_channel": f"{SFW},{NSFW}", "destination_channel": "", "detail": "{}"},       # one adult channel makes it an adult job
        {"id": "e", "source_channel": "", "destination_channel": "", "detail": "{}"},                      # names no channel: both
        {"id": "f", "source_channel": UNKNOWN, "destination_channel": "", "detail": "{}"},                 # unknown counts as NSFW, like everywhere else
        {"id": "g", "source_channel": "all indexed photos", "destination_channel": "", "detail": "not json"},
        {"id": "h", "source_channel": SFW, "destination_channel": "", "detail": json.dumps({"destination_channel": NSFW})},    # SFW source, NSFW destination
    ]
    assert job_mode.modes_of(db, jobs) == {"a": "sfw", "b": "nsfw", "c": "sfw", "d": "nsfw", "e": "", "f": "nsfw", "g": "", "h": "nsfw"}


def test_a_channel_rated_anything_but_sfw_makes_an_adult_job(world):
    """Like the content filter, which shows a channel only when its rating equals the mode, a job is SFW only when every channel it names
    is rated sfw: a rating that is neither (a typo, an old value) must not put a job in front of the SFW mode."""
    db, _ = world
    odd = "-1009000000003"
    with db.lock:
        db.conn.execute("INSERT INTO channels(telegram_id,title,role,in_library,content_rating,holds,updated_at) VALUES(?,?,'source',1,'mixed','video','2026-01-01')", (odd, "Odd"))
        db.conn.commit()
    jobs = [{"id": "a", "source_channel": odd, "destination_channel": "", "detail": "{}"},
            {"id": "b", "source_channel": f"{SFW},{odd}", "destination_channel": "", "detail": "{}"},
            {"id": "c", "source_channel": SFW, "destination_channel": "", "detail": "{}"}]
    assert job_mode.modes_of(db, jobs) == {"a": "nsfw", "b": "nsfw", "c": "sfw"}


def test_status_lists_only_the_open_modes_tasks_and_counts_the_other(world):
    db, c = world
    mine = job(db, "TELEGRAM_TRANSFER", SFW)
    theirs = job(db, "TELEGRAM_TRANSFER", NSFW, detail={"destination_channel": NSFW})
    queued = job(db, "TELEGRAM_TRANSFER", NSFW, status="QUEUED")
    shared = job(db, "CONTENT_AUTOMATION")
    mode(c, "sfw")
    body = c.get("/api/status").json()
    assert {j["id"] for j in body["jobs"]} == {mine, shared}
    assert body["other_mode_jobs"] == {"count": 2, "running": 1}
    assert body["current_job"]["id"] in {mine, shared}                    # never the other mode's task
    assert theirs not in json.dumps(body["watchdogs"]) and theirs not in json.dumps(body["jobs"])
    mode(c, "nsfw")
    body = c.get("/api/status").json()
    assert {j["id"] for j in body["jobs"]} == {theirs, queued, shared}
    assert body["other_mode_jobs"] == {"count": 1, "running": 1}


def test_the_transfer_lanes_and_the_operations_diagnostics_follow_the_mode_too(world):
    db, c = world
    mine = job(db, "TELEGRAM_TRANSFER", SFW)
    theirs = job(db, "MEDIA_MANAGER", NSFW)
    mode(c, "sfw")
    lanes = c.get("/api/telegram-transfer/lanes").json()
    assert {j["id"] for j in lanes["jobs"]} == {mine} and lanes["other_mode_jobs"] == {"count": 1, "running": 1}
    assert {j["id"] for j in c.get("/api/diagnostics/summary").json()["active_jobs"]} == {mine}
    mode(c, "nsfw")                                                       # the answer kept for a few seconds is not the other mode's
    lanes = c.get("/api/telegram-transfer/lanes").json()
    assert {j["id"] for j in lanes["jobs"]} == {theirs} and lanes["other_mode_jobs"] == {"count": 1, "running": 1}
    assert {j["id"] for j in c.get("/api/diagnostics/summary").json()["active_jobs"]} == {theirs}


def test_with_nothing_running_in_the_other_mode_the_count_is_zero(world):
    db, c = world
    job(db, "TELEGRAM_TRANSFER", SFW)
    mode(c, "sfw")
    assert c.get("/api/status").json()["other_mode_jobs"] == {"count": 0, "running": 0}
    assert c.get("/api/telegram-transfer/lanes").json()["other_mode_jobs"] == {"count": 0, "running": 0}


class _OpenVideo:
    """The shared playback engine with an adult video still open, as it is right after a switch to SFW (the switch does not close it)."""
    running, active_http_requests, bytes_served = True, 1, 4096
    current_key = (NSFW, 77)

    def __init__(self):
        file = type("F", (), {"name": "Adult.Scene.mp4"})()
        self.messages = {self.current_key: type("M", (), {"file": file, "message": "Adult caption"})()}

    def status(self):
        return {"queued": 0, "active": 1, "http_streams": 1, "speed": "4 MB/s", "playback_qos": {"state": "PLAYING"}}


def test_an_adult_video_still_open_after_the_switch_to_sfw_is_listed_without_its_name(world):
    db, c = world
    c.app.state._player_state["engine"] = _OpenVideo()
    mode(c, "sfw")
    rows = [j for j in c.get("/api/status").json()["jobs"] if j["id"] == "playback"]
    assert rows and rows[0]["item"] == "" and rows[0]["playback"]["title"] == ""        # it can still be stopped from the list
    assert "Adult" not in json.dumps(c.get("/api/status").json())
    mode(c, "nsfw")
    rows = [j for j in c.get("/api/status").json()["jobs"] if j["id"] == "playback"]
    assert rows[0]["item"] == "Adult.Scene.mp4" and rows[0]["playback"]["title"] == "Adult.Scene.mp4"
