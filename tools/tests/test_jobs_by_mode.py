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


def test_the_diagnostics_summary_in_sfw_names_no_adult_file_or_channel(world):
    """The Operations page polls the diagnostics summary in either mode. Like the logs (refused in SFW), its job details and recent events
    carry file and channel names, so in SFW none of the other mode's tasks may appear in it."""
    db, c = world
    adult = job(db, "TELEGRAM_TRANSFER", NSFW, detail={"destination_channel": NSFW, "source_channels": [NSFW]})
    with db.lock:
        db.conn.execute("UPDATE jobs SET current_item='Adult.Secret.Scene.mp4', error='Adult.Secret.Scene.mp4 failed' WHERE id=?", (adult,))
        db.conn.commit()
    mode(c, "nsfw")
    assert "Adult.Secret.Scene" in c.get("/api/diagnostics/summary").text      # the NSFW mode shows it
    mode(c, "sfw")
    text = c.get("/api/diagnostics/summary").text
    assert "Adult.Secret.Scene" not in text and adult not in text and NSFW not in text


def test_the_diagnostics_summary_in_sfw_keeps_the_sfw_jobs_and_the_counts(world):
    db, c = world
    mine = job(db, "TELEGRAM_TRANSFER", SFW, detail={"destination_channel": SFW})
    theirs = job(db, "TELEGRAM_TRANSFER", NSFW)
    mode(c, "sfw")
    body = c.get("/api/diagnostics/summary").json()
    listed_ids = {x["job_id"] for x in body["telegram_transfer"]["active"] + body["telegram_transfer"]["recent"]}
    assert mine in listed_ids and theirs not in listed_ids
    assert all(x["current_item"] == "" and x["error"] == "" for x in body["telegram_transfer"]["active"])
    assert body["recent"] == [] and body["recent_errors"] == [] and "levels" in body and "http" in body
    assert theirs not in json.dumps(body["watchdogs"]) and theirs not in json.dumps(body["active_jobs"])


class _OpenVideoStatus(_OpenVideo):
    """The engine as it reports itself, with the open video's name."""

    def status(self):
        return {**super().status(), "running": True,
                "current_video": {"channel_id": int(NSFW), "message_id": 77, "title": "Adult.Scene.mp4"}}


def test_the_play_status_and_playback_diagnostics_in_sfw_do_not_name_the_open_video(world):
    db, c = world
    c.app.state._player_state["engine"] = _OpenVideoStatus()
    from telegram_archive.core import diagnostics
    diagnostics.record_event(event="playback.message", level="WARN", message="Range of Adult.Scene.mp4 stalled", details={"component": "playback"})
    mode(c, "nsfw")
    assert c.get("/api/play/status").json()["current_video"]["title"] == "Adult.Scene.mp4"
    assert "Adult.Scene" in c.get("/api/diagnostics/playback").text
    mode(c, "sfw")
    status = c.get("/api/play/status").json()
    assert status["current_video"] == {"channel_id": int(NSFW), "message_id": 77, "title": ""}   # still shown as open, so it can be stopped
    assert "Adult" not in c.get("/api/diagnostics/playback").text
    incident = c.post("/api/diagnostics/playback-incident", json={"reason": "stall"}, headers=H).json()
    assert incident["ok"] and "Adult" not in json.dumps(incident)


def test_ignored_errors_in_sfw_keep_where_and_how_often_but_not_the_text(world):
    db, c = world
    from telegram_archive.core import swallowed
    try:
        raise FileNotFoundError("/media/Adult.Scene.mp4")
    except FileNotFoundError:
        swallowed.note("tests.adult_file")
    mode(c, "nsfw")
    assert any("Adult.Scene" in r["message"] for r in c.get("/api/diagnostics/ignored-errors").json()["items"])
    mode(c, "sfw")
    rows = [r for r in c.get("/api/diagnostics/ignored-errors").json()["items"] if r["where"] == "tests.adult_file"]
    assert rows and rows[0]["message"] == "" and rows[0]["error"] == "FileNotFoundError" and rows[0]["count"] >= 1
    assert "Adult" not in c.get("/api/diagnostics/summary").text


class _Watchdogs:
    """The job watchdogs, with a row for each task and the operation a child reports."""

    def __init__(self, *ids):
        self.ids = ids

    def snapshot(self):
        return {"overall": "HEALTHY", "jobs": [{"name": i, "state": "HEALTHY", "reason": "ok",
                                                "metadata": {"active_child_operations": [f"Uploading Adult.Scene.mp4 for {i}"], "active_child_count": 1}}
                                               for i in self.ids]}


def test_watchdogs_list_only_the_open_modes_tasks_and_in_sfw_no_child_operations(world):
    db, c = world
    mine = job(db, "TELEGRAM_TRANSFER", SFW, detail={"destination_channel": SFW})
    theirs = job(db, "TELEGRAM_TRANSFER", NSFW)
    both = job(db, "CONTENT_AUTOMATION")
    c.app.state.jobs.watchdogs = _Watchdogs(mine, theirs, both)
    mode(c, "nsfw")
    names = {w["name"] for w in c.get("/api/watchdogs").json()["jobs"]}
    assert names == {theirs, both} and "Adult.Scene" in c.get("/api/watchdogs").text
    mode(c, "sfw")
    rows = c.get("/api/watchdogs").json()["jobs"]
    assert {w["name"] for w in rows} == {mine, both}
    assert all(w["metadata"]["active_child_operations"] == [] and w["metadata"]["active_child_count"] == 1 for w in rows)
    for url in ("/api/status", "/api/diagnostics/summary", "/api/watchdogs"):
        assert "Adult" not in c.get(url).text and theirs not in json.dumps(c.get(url).json().get("watchdogs", c.get(url).json())), url


def _failed_adult_job_and_log(db):
    jid = job(db, "TELEGRAM_TRANSFER", source=NSFW, status="FAILED")
    with db.lock:
        db.conn.execute("UPDATE jobs SET error=? WHERE id=?", ("Could not copy /media/Adult/secret_clip.mp4", jid))
        db.conn.commit()
    db.log("Could not read /media/Adult/secret_clip.mp4 at byte 7", "WARN", event="transfer.read")
    db.log("ffmpeg failed on Adult/secret_clip.mp4", "ERROR", event="media.probe")
    return jid


def test_the_issue_digest_in_sfw_names_no_file_and_counts_the_other_modes_failed_jobs(world):
    from telegram_archive.core import issue_digest, swallowed
    db, c = world
    _failed_adult_job_and_log(db)
    swallowed.reset()
    mode(c, "nsfw")
    nsfw = c.get("/api/ai/digest").json()
    assert "secret_clip" in json.dumps(nsfw)                                  # NSFW reads the lines, as before
    mode(c, "sfw")
    sfw = c.get("/api/ai/digest").json()
    assert "secret_clip" not in json.dumps(sfw) and "Adult" not in json.dumps(sfw)
    d = sfw["digest"]
    assert d["text_hidden"] is True and d["looked_at"]["other_mode_failed_jobs"] == 1
    ids = {i["id"] for i in d["issues"]}
    assert "ffmpeg" in ids and "log-warnings" in ids and not any(i["evidence"] for i in d["issues"])   # still named and counted
    assert "the log lines are left out" in sfw["text"]
    assert issue_digest.build(db, sfw=False)["looked_at"].get("other_mode_failed_jobs") is None


def test_the_assistants_log_job_and_diagnostics_tools_in_sfw_name_no_adult_file(world):
    from telegram_archive.ai.ai_tools import AIToolRegistry
    db, c = world
    adult = _failed_adult_job_and_log(db)
    own = job(db, "TELEGRAM_TRANSFER", source=SFW, status="RUNNING")
    with db.lock:
        db.conn.execute("UPDATE jobs SET current_operation='Copying /media/Films/clip.mp4', error='x' WHERE id=?", (own,))
        db.conn.commit()
    tools = AIToolRegistry(db)
    mode(c, "nsfw")
    assert "secret_clip" in json.dumps(tools.execute("search_logs", {"query": "secret_clip"}))
    assert tools.execute("get_job", {"job_id": adult})["found"] is True
    mode(c, "sfw")
    seen = json.dumps([tools.execute(name, args) for name, args in (("search_logs", {"query": "secret_clip"}), ("search_logs", {}), ("get_jobs", {}),
                                                                    ("get_job", {"job_id": adult}), ("get_job", {"job_id": own}),
                                                                    ("get_diagnostics_summary", {}), ("get_issue_digest", {}))])
    assert "secret_clip" not in seen and "Adult" not in seen and "clip.mp4" not in seen
    assert tools.execute("get_job", {"job_id": adult}) == {"found": False, "job_id": adult}       # not even that it exists
    mine = tools.execute("get_job", {"job_id": own})
    assert mine["found"] is True and mine["job"]["status"] == "RUNNING" and "events" not in mine["job"]
    jobs = tools.execute("get_jobs")
    assert [j["id"] for j in jobs["jobs"] if j.get("id")] == [own] and jobs["other_mode"]["count"] == 0     # the adult one has finished


def test_the_assistants_notebook_and_conversations_are_kept_apart_by_mode(world):
    """What the assistant wrote down or was asked in NSFW names adult files: SFW has its own notebook and investigations."""
    from telegram_archive.ai.ai_knowledge import Findings
    db, c = world
    mode(c, "nsfw")
    Findings(db).record("issue", "Thumbnails missing for Adult channel", "seen on Adult/secret_clip.mp4")
    adult = c.post("/api/ai/investigations", json={"title": "Why Adult/secret_clip.mp4 stops"}, headers=H).json()["investigation"]["id"]
    db.ai_add_chat_message("c", "user", "look at Adult/secret_clip.mp4", investigation_id=adult)
    assert "secret_clip" in c.get("/api/ai/findings").text and "secret_clip" in c.get("/api/ai/investigations").text
    mode(c, "sfw")
    for url in ("/api/ai/findings", "/api/ai/investigations", "/api/ai/history"):
        assert "secret_clip" not in c.get(url).text and "Adult" not in c.get(url).text, url
    assert c.post("/api/ai/investigations/select", json={"investigation_id": adult}, headers=H).status_code == 404
    finding = Findings(db).list(None, 50)
    assert finding == [] and Findings(db).counts()["OPEN"] == 0
    assert Findings(db).record("issue", "Thumbnails missing for Adult channel")["repeat"] is False   # SFW's own, not the NSFW one
    mode(c, "nsfw")
    assert c.get("/api/ai/history").json()["investigation"]["id"] == adult                    # each mode keeps its own choice
    assert len(Findings(db).list(None, 50)) == 1
