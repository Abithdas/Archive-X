"""The Collection: what is wanted, the release chosen, the file downloaded through the streaming server and filed, and the rounds that tie it together."""
import json
import threading
from datetime import date
from pathlib import Path

import pytest

from telegram_archive.core.database import Database
from telegram_archive.engines import collection as col
from telegram_archive.engines import collection_rules as rules
from telegram_archive.engines import screen_identify as sid
from test_torrent_streams import FakeStremioServer, HASH, VIDEO

TODAY = date(2026, 11, 28)
BIG = bytes(range(256)) * 8192            # 2 MB: more than the smallest download that is believed


@pytest.fixture
def db(tmp_path):
    d = Database(tmp_path / "c.db")
    d.set_setting("collection_dir", str(tmp_path / "Collection"))
    return d


def meta_series(*eps):
    return {"name": "Dark", "videos": [{"season": s, "episode": e, "title": f"Ep {e}", "released": r} for s, e, r in eps]}


def library(db, imdb, kind, pairs):
    """Matched library files for a title: (season, episode) pairs."""
    tid = sid.store_title(db, {"kind": "tv" if kind == "series" else "movie", "tmdb_id": abs(hash(imdb)) % 10 ** 6, "imdb_id": imdb, "title": "T", "year": 2020})
    with db.lock:
        db.conn.execute("INSERT OR IGNORE INTO channels(telegram_id,title,role,in_library,content_rating,holds,updated_at) VALUES('-9000000000009','L','local',1,'sfw','videos','2026-01-01')")
        for n, (s, e) in enumerate(pairs, 100):
            db.conn.execute("INSERT INTO media(id,source_channel,source_message_id,filename,title,status) VALUES(?,?,?,?,?,'SCANNED')", (n, "-9000000000009", n, f"f{n}.mkv", f"f{n}"))
            db.conn.execute("INSERT INTO media_screen(media_id,title_id,season,episode,state,confidence,updated_at) VALUES(?,?,?,?,'MATCHED',1,'2026-01-01')", (n, tid, s or None, e or None))
        db.conn.commit()


def title(db, kind="series", imdb="tt5753856", scope="all", **kw):
    col.add_title(db, kind, imdb, kw.get("name", "Dark"), 2017, "", scope)
    with db.lock:
        db.conn.execute("UPDATE collection_titles SET added_at=? WHERE imdb=?", (kw.get("added", "2026-01-01T00:00:00"), imdb))
        db.conn.commit()


def items(db):
    return [dict(r) for r in db.conn.execute("SELECT * FROM collection_items ORDER BY season, episode").fetchall()]


# ---- what is wanted ------------------------------------------------------------------------------------------------------------------------------
def test_a_show_wants_every_aired_episode_the_library_lacks_and_not_the_ones_to_come(db):
    title(db)
    library(db, "tt5753856", "series", [(1, 1)])
    meta = meta_series((1, 1, "2020-01-01"), (1, 2, "2020-01-08"), (1, 3, "2026-12-25"), (0, 1, "2020-01-01"), (1, 4, ""))
    assert col.refresh(db, lambda k, i: meta, today=TODAY) == 1
    assert [(i["season"], i["episode"], i["state"]) for i in items(db)] == [(1, 2, "WANTED")]      # 1x1 is here, 1x3 has not aired, specials and undated are left out


def test_a_show_kept_from_now_on_ignores_episodes_that_aired_before(db):
    title(db, scope="new", added="2026-11-20T00:00:00")
    meta = meta_series((1, 1, "2020-01-01"), (1, 2, "2026-11-25"))
    col.refresh(db, lambda k, i: meta, today=TODAY)
    assert [(i["season"], i["episode"]) for i in items(db)] == [(1, 2)]


def test_a_movie_waits_for_its_release_plus_two_weeks_and_is_not_wanted_when_the_library_has_it(db):
    title(db, "movie", "tt0133093", name="The Matrix")
    assert col.refresh(db, lambda k, i: {"released": "2026-11-20"}, today=TODAY, force=True) == 0           # a cam-recording season
    assert col.refresh(db, lambda k, i: {"released": "2026-10-01"}, today=TODAY, force=True) == 1
    title(db, "movie", "tt0111161", name="Shawshank")
    library(db, "tt0111161", "movie", [(0, 0)])
    col.refresh(db, lambda k, i: {"released": "1994-09-23"}, today=TODAY, force=True)
    assert [i["title_id"] for i in items(db)] == [1]


def test_a_title_is_read_again_only_after_a_few_hours_and_an_item_the_library_got_meanwhile_is_done(db):
    title(db)
    calls = []
    meta = meta_series((1, 1, "2020-01-01"))
    col.refresh(db, lambda k, i: calls.append(1) or meta, today=TODAY)
    col.refresh(db, lambda k, i: calls.append(1) or meta, today=TODAY)
    assert len(calls) == 1
    library(db, "tt5753856", "series", [(1, 1)])
    col.refresh(db, lambda k, i: meta, today=TODAY, force=True)
    assert [(i["state"], i["note"]) for i in items(db)] == [("DONE", "In your library")]


# ---- finding ---------------------------------------------------------------------------------------------------------------------------------------
def cand(name, h, seeders=50, height=1080, size=2 * rules.GB, **kw):
    return {"kind": "torrent", "name": name, "infoHash": h * 40, "seeders": seeders, "height": height, "size": size, "trackers": ["udp://t:1"], **kw}


def one_item(db, **kw):
    title(db)
    col.refresh(db, lambda k, i: meta_series((1, 1, "2020-01-01")), today=TODAY)
    return items(db)[0]


def test_the_best_release_is_chosen_and_remembered_on_the_item(db):
    it = one_item(db)
    asked = []
    finder = lambda kind, imdb, s, e: asked.append((kind, imdb, s, e)) or [cand("Dark S01E01 720p", "a", 900, 720), cand("Dark S01E01 1080p", "b", 40), cand("Dark.S01E01.HDCAM", "c", 900)]  # noqa: E731
    assert col.search_item(db, it, finder) is True
    got = items(db)[0]
    assert asked == [("series", "tt5753856", 1, 1)]
    assert (got["state"], got["info_hash"], got["attempts"]) == ("DOWNLOADING", "b" * 40, 1) and json.loads(got["trackers"]) == ["udp://t:1"]


def test_nothing_found_backs_off_and_says_so(db):
    it = one_item(db)
    assert col.search_item(db, it, lambda *a: []) is False
    got = items(db)[0]
    assert got["state"] == "WANTED" and got["note"] == "No release found yet" and got["next_at"] and got["attempts"] == 1
    col.search_item(db, {**it, "attempts": 4}, lambda *a: [cand("Dark 1080p", "d", 0)])
    assert "No acceptable release" in items(db)[0]["note"]
    assert col.backoff_hours(1) == 1 and col.backoff_hours(99) == 24


def test_an_add_on_that_fails_is_reported_not_raised(db):
    it = one_item(db)
    def boom(*a):
        raise OSError("down")
    assert col.search_item(db, it, boom) is False and "could not be asked" in items(db)[0]["note"]


def test_a_movie_has_a_larger_size_limit_than_an_episode(db):
    title(db, "movie", "tt0133093", name="M")
    col.refresh(db, lambda k, i: {"released": "2000-01-01"}, today=TODAY)
    it = items(db)[0]
    big = [cand("M 1080p", "e", 90, size=9 * rules.GB)]
    assert col.search_item(db, it, lambda *a: big) is True                                                    # 9 GB: fine for a film (limit 12)
    col.fail_item(db, items(db)[0], "x")
    title(db, imdb="tt0000001", name="S")
    col.refresh(db, lambda k, i: meta_series((1, 1, "2020-01-01")), today=TODAY, force=True)
    ep = [i for i in items(db) if i["season"] == 1][0]
    assert col.search_item(db, ep, lambda *a: big) is False                                                   # the same 9 GB is too much for an episode (limit 4)


# ---- downloading -----------------------------------------------------------------------------------------------------------------------------------
@pytest.fixture
def server():
    s = FakeStremioServer()
    yield s
    s.close()


def chosen(db):
    it = one_item(db)
    col.search_item(db, it, lambda *a: [{**cand("Dark S01E01 1080p", "x"), "infoHash": HASH, "fileIdx": 3}])
    return items(db)[0]


def test_the_file_is_downloaded_through_the_streaming_server_and_filed_under_the_show(db, server, monkeypatch):
    import telegram_archive.metadata.streaming_server as ss
    monkeypatch.setattr(ss, "reachable", lambda base: True)
    big = BIG
    class Resp:
        def __init__(self, data): self.data, self.pos = data, 0; self.headers = {"Content-Length": str(len(data)), "Content-Type": "video/x-matroska"}; self.status = 200
        def read(self, n): chunk = self.data[self.pos:self.pos + n]; self.pos += len(chunk); return chunk
        def __enter__(self): return self
        def __exit__(self, *a): return False
    opened = []
    it = chosen(db)
    path = col.download_item(db, it, server.url, open_torrent=lambda base, url, rng: opened.append((url, rng)) or Resp(big))
    assert path.replace("\\", "/").endswith("/Series/Dark (2017)/Season 01/Dark - S01E01.mkv")
    assert open(path, "rb").read() == big and opened[0][1] == "" and f"/{HASH}/3" in opened[0][0]
    assert not col._part_path(db, it["id"]).exists()


def test_a_download_that_was_interrupted_resumes_where_it_stopped(db, server):
    it = chosen(db)
    col._part_path(db, it["id"]).parent.mkdir(parents=True, exist_ok=True)
    col._part_path(db, it["id"]).write_bytes(BIG[:1024 * 1024])
    seen = {}
    class Resp:
        status = 206
        headers = {"Content-Length": str(len(BIG) - 1024 * 1024), "Content-Range": f"bytes {1024 * 1024}-{len(BIG) - 1}/{len(BIG)}", "Content-Type": "video/mp4"}
        pos = 1024 * 1024
        def read(self, n): chunk = BIG[self.pos:self.pos + n]; self.pos += len(chunk); return chunk
        def __enter__(self): return self
        def __exit__(self, *a): return False
    path = col.download_item(db, it, server.url, open_torrent=lambda base, url, rng: seen.setdefault("range", rng) and Resp())
    assert seen["range"] == f"bytes={1024 * 1024}-" and open(path, "rb").read() == BIG and path.endswith(".mp4")


def test_a_stop_keeps_the_partial_file_and_the_item_stays_downloading(db, server):
    it = chosen(db)
    class Resp:
        status, headers, pos = 200, {"Content-Length": str(len(BIG)), "Content-Type": "video/mp4"}, 0
        def read(self, n): chunk = BIG[self.pos:self.pos + n]; self.pos += len(chunk); return chunk
        def __enter__(self): return self
        def __exit__(self, *a): return False
    calls = {"n": 0}
    def stop():
        calls["n"] += 1
        return calls["n"] > 1
    with pytest.raises(col.Stopped):
        col.download_item(db, it, server.url, open_torrent=lambda *a: Resp(), should_stop=stop)
    assert col._part_path(db, it["id"]).exists() and items(db)[0]["state"] == "DOWNLOADING"


def test_failures_are_plain_and_a_failed_release_is_never_tried_again(db, server):
    it = chosen(db)
    class Short:
        status, headers = 200, {"Content-Length": str(10 * 1024 * 1024)}
        def read(self, n): return b"" if getattr(self, "done", False) else (setattr(self, "done", True) or b"x" * 2048)
        def __enter__(self): return self
        def __exit__(self, *a): return False
    with pytest.raises(RuntimeError, match="ended early"):
        col.download_item(db, it, server.url, open_torrent=lambda *a: Short())
    col.fail_item(db, it, "The download ended early.")
    got = items(db)[0]
    assert got["state"] == "WANTED" and got["info_hash"] == "" and HASH in json.loads(got["avoid"]) and got["note"] == "The download ended early." and not col._part_path(db, it["id"]).exists()
    assert col.search_item(db, {**got, "next_at": ""}, lambda *a: [{**cand("same", "x"), "infoHash": HASH}]) is False      # the only release is the one that failed


def test_an_unreachable_server_is_a_plain_reason(db):
    it = chosen(db)
    def refuse(*a):
        raise OSError("connection refused")
    with pytest.raises(RuntimeError, match="could not open the torrent"):
        col.download_item(db, it, "http://127.0.0.1:9", open_torrent=refuse)


# ---- a round ---------------------------------------------------------------------------------------------------------------------------------------
def test_a_round_finds_downloads_and_brings_the_file_into_the_library(db, server):
    title(db)
    db.set_setting("collection_on", "1")
    imported = []
    class Resp:
        status, headers, pos = 200, {"Content-Length": str(len(BIG)), "Content-Type": "video/x-matroska"}, 0
        def read(self, n): chunk = BIG[self.pos:self.pos + n]; self.pos += len(chunk); return chunk
        def __enter__(self): return self
        def __exit__(self, *a): return False
    out = col.tick(db, meta_of=lambda k, i: meta_series((1, 1, "2020-01-01")), finder=lambda *a: [{**cand("Dark S01E01 1080p", "x"), "infoHash": HASH, "fileIdx": 1}],
                   server_base=server.url, ensure_server=lambda: (True, ""), download=lambda d, it, base, **kw: col.download_item(d, it, base, open_torrent=lambda *a: Resp(), **kw),
                   import_files=lambda d, root: imported.append(root), today=TODAY)
    assert out == {"new": 1, "searched": 1, "downloaded": 1} and imported == [col.settings(db)["dir"]]
    got = items(db)[0]
    assert got["state"] == "DONE" and got["path"].endswith("Dark - S01E01.mkv")


def test_a_round_does_not_download_when_the_streaming_server_cannot_be_reached(db):
    title(db)
    db.set_setting("collection_on", "1")
    out = col.tick(db, meta_of=lambda k, i: meta_series((1, 1, "2020-01-01")), finder=lambda *a: [{**cand("Dark 1080p", "x"), "infoHash": HASH}], server_base="http://127.0.0.1:9",
                   ensure_server=lambda: (False, "The streaming server is not running."), import_files=lambda d, r: None, today=TODAY)
    assert out["downloaded"] == 0
    got = items(db)[0]
    assert got["state"] == "DOWNLOADING" and "not running" in got["note"]


def test_a_failed_download_goes_back_to_wanted_and_the_round_goes_on(db, server):
    title(db)
    db.set_setting("collection_on", "1")
    def broken(d, it, base, **kw):
        raise RuntimeError("The download stalled.")
    out = col.tick(db, meta_of=lambda k, i: meta_series((1, 1, "2020-01-01")), finder=lambda *a: [{**cand("Dark 1080p", "x"), "infoHash": HASH}], server_base=server.url,
                   ensure_server=lambda: (True, ""), download=broken, import_files=lambda d, r: None, today=TODAY)
    assert out["downloaded"] == 0 and items(db)[0]["state"] == "WANTED" and items(db)[0]["note"] == "The download stalled."


def test_a_round_that_is_told_to_stop_does_nothing_more(db, server):
    title(db)
    stop = threading.Event()
    stop.set()
    out = col.tick(db, meta_of=lambda k, i: meta_series((1, 1, "2020-01-01")), finder=lambda *a: [], server_base=server.url, ensure_server=lambda: (True, ""), stop=stop,
                   import_files=lambda d, r: None, today=TODAY)
    assert out["searched"] == 0 and out["downloaded"] == 0


# ---- the folder ------------------------------------------------------------------------------------------------------------------------------------
def test_the_collection_folder_becomes_an_sfw_library_folder_once(db, tmp_path):
    root = str(tmp_path / "Collection")
    sid_ = col.ensure_source(db, root)
    assert sid_ and col.ensure_source(db, root) == sid_ and col.ensure_source(db, root + "/Series/x") == sid_       # found again, and a folder inside is covered
    row = db.conn.execute("SELECT content_rating, holds FROM channels WHERE role='local'").fetchone()
    assert (row["content_rating"], row["holds"]) == ("sfw", "videos")
    other = tmp_path / "Library"
    (other / "Collection").mkdir(parents=True)
    col.ensure_source(db, str(other / "Collection"))
    assert col.ensure_source(db, str(other)) is None                                                               # it would swallow a folder that is already a source


def test_settings_validate_and_the_overview_lists_titles_with_counts(db):
    assert col.settings(db)["on"] is False and col.settings(db)["quality"] == 1080
    out = col.save_settings(db, {"on": True, "quality": 720, "max_gb_movie": 20})
    assert out["on"] is True and out["quality"] == 720 and out["max_gb_movie"] == 20
    with pytest.raises(ValueError):
        col.save_settings(db, {"quality": 999})
    with pytest.raises(ValueError):
        col.save_settings(db, {"dir": str(__import__("telegram_archive").config.USER_DATA_DIR)})
    title(db)
    col.refresh(db, lambda k, i: meta_series((1, 1, "2020-01-01"), (1, 2, "2020-01-08")), today=TODAY)
    ov = col.overview(db)
    assert ov["titles"][0]["counts"]["WANTED"] == 2 and ov["titles"][0]["items"][0]["label"] == "S01E01 · Ep 1"
    assert col.remove_title(db, ov["titles"][0]["id"]) is True and col.overview(db)["titles"] == [] and items(db) == []


# ---- a download chosen by hand (the Download button on a stream) -------------------------------------------------------------------------------------
def test_a_chosen_stream_is_downloaded_without_automatic_downloads_and_nothing_else_is_looked_for(db, server):
    got = col.enqueue_stream(db, "series", "tt5753856", "Dark", 2017, "", 1, 2, release="Dark S01E02 1080p", info_hash=HASH, file_idx=1, trackers=["udp://t"], name="Alone")
    assert col.settings(db)["on"] is False and col.has_downloads(db)
    class Resp:
        status, headers, pos = 200, {"Content-Length": str(len(BIG)), "Content-Type": "video/x-matroska"}, 0
        def read(self, n): chunk = BIG[self.pos:self.pos + n]; self.pos += len(chunk); return chunk
        def __enter__(self): return self
        def __exit__(self, *a): return False
    searched = []
    out = col.tick(db, meta_of=lambda k, i: (_ for _ in ()).throw(AssertionError("nothing is read while automatic downloads are off")), finder=lambda *a: searched.append(a) or [],
                   server_base=server.url, ensure_server=lambda: (True, ""), download=lambda d, it, base, **kw: col.download_item(d, it, base, open_torrent=lambda *a: Resp(), **kw),
                   import_files=lambda d, r: None, today=TODAY)
    assert out == {"new": 0, "searched": 0, "downloaded": 1} and searched == []
    row = items(db)[0]
    assert row["id"] == got["item_id"] and row["state"] == "DONE" and row["path"].endswith("Dark - S01E02.mkv")
    title_row = col.overview(db)["titles"][0]
    assert title_row["manual"] is True and title_row["monitored"] is False and not col.has_downloads(db)


def test_the_same_stream_cannot_be_started_twice_and_a_saved_one_says_so(db):
    args = ("series", "tt5753856", "Dark", 2017, "", 1, 2)
    kw = dict(release="r", info_hash=HASH, file_idx=None, trackers=[])
    col.enqueue_stream(db, *args, **kw)
    with pytest.raises(ValueError, match="already downloading"):
        col.enqueue_stream(db, *args, **kw)
    with db.lock:
        db.conn.execute("UPDATE collection_items SET state='DONE'")
        db.conn.commit()
    with pytest.raises(ValueError, match="already saved"):
        col.enqueue_stream(db, *args, **kw)


def test_a_chosen_download_that_fails_stays_as_failed_with_its_release_and_can_be_started_again(db):
    got = col.enqueue_stream(db, "movie", "tt0133093", "The Matrix", 1999, "", 0, 0, release="The Matrix 1080p", info_hash=HASH, file_idx=None, trackers=[])
    item = dict(items(db)[0])
    col.fail_item(db, item, "The download stalled.")
    row = items(db)[0]
    assert row["state"] == "FAILED" and row["note"] == "The download stalled." and row["release"] == "The Matrix 1080p" and row["info_hash"] == HASH
    col.enqueue_stream(db, "movie", "tt0133093", "The Matrix", 1999, "", 0, 0, release="The Matrix 1080p", info_hash=HASH, file_idx=None, trackers=[])
    assert items(db)[0]["state"] == "DOWNLOADING" and items(db)[0]["id"] == got["item_id"]


def test_removing_the_only_item_of_a_manual_download_removes_its_title_and_a_kept_title_stays(db):
    col.enqueue_stream(db, "movie", "tt0133093", "The Matrix", 1999, "", 0, 0, release="r", info_hash=HASH, file_idx=None, trackers=[])
    assert col.delete_item(db, items(db)[0]["id"]) is True and col.overview(db)["titles"] == []
    assert col.delete_item(db, 999) is False
    col.add_title(db, "movie", "tt0133093", "The Matrix", 1999)
    col.enqueue_stream(db, "movie", "tt0133093", "The Matrix", 1999, "", 0, 0, release="r", info_hash=HASH, file_idx=None, trackers=[])
    col.delete_item(db, items(db)[0]["id"])
    assert [t["title"] for t in col.overview(db)["titles"]] == ["The Matrix"]


def test_a_download_that_is_removed_while_it_runs_is_stopped_and_the_round_goes_on(db, server):
    col.enqueue_stream(db, "movie", "tt0133093", "The Matrix", 1999, "", 0, 0, release="r", info_hash=HASH, file_idx=None, trackers=[])
    col.enqueue_stream(db, "movie", "tt0111161", "Other", 1994, "", 0, 0, release="o", info_hash="b" * 40, file_idx=None, trackers=[])
    first = items(db)[0]["id"]
    ticks = {"n": 0}
    class Resp:
        status, headers = 200, {"Content-Length": str(len(BIG) * 3), "Content-Type": "video/x-matroska"}
        def read(self, n):
            ticks["n"] += 1
            if ticks["n"] == 2:
                col.delete_item(db, first)                          # the person presses Delete while it downloads
            return BIG[:n] if ticks["n"] <= 6 else b""              # the other download is a short one
        def __enter__(self): return self
        def __exit__(self, *a): return False
    clock = {"t": 0.0}
    def now():
        clock["t"] += 2.5                                           # every read counts as a progress step
        return clock["t"]
    def download(d, it, base, **kw):
        return col.download_item(d, it, base, open_torrent=lambda *a: Resp(), now=now, **kw)
    col.tick(db, meta_of=lambda k, i: {}, finder=lambda *a: [], server_base=server.url, ensure_server=lambda: (True, ""), download=download, import_files=lambda d, r: None, today=TODAY)
    assert first not in [i["id"] for i in items(db)]                 # gone, and the other one was still attempted (it failed or finished, but is no longer waiting)
    assert all(i["state"] != "DOWNLOADING" for i in items(db))


# ---- pause and resume, plain links, and several downloads at once --------------------------------------------------------------------------------
class _Body:
    """A download that serves BIG from the byte asked for (like the streaming server), and runs `hook(n)` before the n-th read."""
    def __init__(self, rng="", hook=None):
        start = int(rng[6:].rstrip("-")) if rng.startswith("bytes=") else 0
        self.data, self.hook, self.n, self.start = BIG[start:], hook, 0, start
        self.status = 206 if start else 200
        self.headers = {"Content-Length": str(len(self.data)), "Content-Type": "video/x-matroska", **({"Content-Range": f"bytes {start}-{len(BIG) - 1}/{len(BIG)}"} if start else {})}
        self.pos = 0
    def read(self, n):
        self.n += 1
        if self.hook:
            self.hook(self.n)
        chunk = self.data[self.pos:self.pos + min(n, 300_000)]
        self.pos += len(chunk)
        return chunk
    def __enter__(self): return self
    def __exit__(self, *a): return False


def _clock():
    t = {"v": 0.0}
    def now():
        t["v"] += 2.5
        return t["v"]
    return now


def test_a_paused_download_keeps_what_it_has_and_carries_on_from_there_when_resumed(db, server):
    got = col.enqueue_stream(db, "movie", "tt0133093", "The Matrix", 1999, "", 0, 0, release="r", info_hash=HASH, file_idx=None, trackers=[])
    iid = got["item_id"]
    seen = []
    def open_torrent(base, url, rng):
        seen.append(rng)
        return _Body(rng, hook=(lambda n: col.pause_item(db, iid)) if not rng else None)       # the person presses Pause at the first read
    run = lambda: col.tick(db, meta_of=lambda k, i: {}, finder=lambda *a: [], server_base=server.url, ensure_server=lambda: (True, ""), import_files=lambda d, r: None, today=TODAY,
                           download=lambda d, it, base, **kw: col.download_item(d, it, base, open_torrent=open_torrent, now=_clock(), **kw))
    run()
    assert items(db)[0]["state"] == "PAUSED"
    part = col._part_path(db, iid)
    kept = part.stat().st_size
    assert 0 < kept < len(BIG)                                                              # what was fetched is kept
    assert col.pause_item(db, iid) is False                                                # not running any more
    assert col.resume_item(db, iid) is True and col.resume_item(db, iid) is False
    run()
    assert seen[-1] == f"bytes={kept}-"                                                    # it asked for the rest only
    row = items(db)[0]
    assert row["state"] == "DONE" and Path(row["path"]).stat().st_size == len(BIG)


def test_a_plain_link_is_downloaded_as_it_is_with_the_same_resume_and_filing(db, server):
    col.enqueue_stream(db, "movie", "tt0133093", "The Matrix", 1999, "", 0, 0, release="Matrix 1080p", url="https://cdn.example/m.mkv")
    row = items(db)[0]
    assert row["source_url"] == "https://cdn.example/m.mkv" and row["info_hash"] == ""
    asked = []
    def open_direct(url, rng):
        asked.append((url, rng))
        return _Body(rng)
    col.tick(db, meta_of=lambda k, i: {}, finder=lambda *a: [], server_base=server.url, ensure_server=lambda: (True, ""), import_files=lambda d, r: None, today=TODAY,
             download=lambda d, it, base, **kw: col.download_item(d, it, base, open_direct=open_direct, open_torrent=lambda *a: (_ for _ in ()).throw(AssertionError("not a torrent")), **kw))
    assert asked == [("https://cdn.example/m.mkv", "")]
    done = items(db)[0]
    assert done["state"] == "DONE" and done["path"].endswith("The Matrix (1999).mkv")


def test_a_plain_link_that_may_not_be_opened_fails_with_a_plain_reason(db):
    col.enqueue_stream(db, "movie", "tt0133093", "The Matrix", 1999, "", 0, 0, release="r", url="http://127.0.0.1:9/x.mkv")
    item = dict(items(db)[0])
    with pytest.raises(RuntimeError, match="The link could not be opened"):
        col.download_item(db, item, "http://127.0.0.1:11470")


def test_downloads_run_one_after_another_unless_the_person_allows_more_at_once(db, server):
    for n in range(3):
        col.enqueue_stream(db, "movie", f"tt01000{n}0", f"Film {n}", 2000 + n, "", 0, 0, release=f"r{n}", info_hash=f"{n}" * 40, file_idx=None, trackers=[])
    assert col.settings(db)["parallel"] == 1
    import threading
    live, peak = [0], [0]
    gate = threading.Lock()
    def download(d, it, base, **kw):
        with gate:
            live[0] += 1; peak[0] = max(peak[0], live[0])
        import time as _t; _t.sleep(0.15)
        with gate:
            live[0] -= 1
        return str(Path(col.settings(d)["dir"]) / f"{it['id']}.mkv")
    run = lambda: col.tick(db, meta_of=lambda k, i: {}, finder=lambda *a: [], server_base=server.url, ensure_server=lambda: (True, ""), import_files=lambda d, r: None, today=TODAY, download=download)
    assert run()["downloaded"] == 3 and peak[0] == 1
    for it in items(db):
        with db.lock:
            db.conn.execute("UPDATE collection_items SET state='DOWNLOADING' WHERE id=?", (it["id"],)); db.conn.commit()
    col.save_settings(db, {"parallel": 2})
    live[0] = peak[0] = 0
    assert run()["downloaded"] == 3 and peak[0] == 2                                        # two at a time, never more


def test_the_number_of_downloads_at_once_is_kept_between_one_and_four(db):
    for given, kept in ((2, 2), ("3", 3), (0, 1), (9, 4), ("x", 1)):
        col.save_settings(db, {"parallel": given})
        assert col.settings(db)["parallel"] == kept


# ---- a finished download shows in SFW ------------------------------------------------------------------------------------------------------------
def test_a_collection_folder_inside_an_nsfw_folder_is_refused_and_said(db, tmp_path):
    """Files inside a folder marked NSFW belong to it: they would never show in SFW. The old code took that folder over without a word."""
    adult = tmp_path / "Private"
    (adult / "Movies").mkdir(parents=True)
    from telegram_archive.engines import local_scanner as ls
    now = "2026-01-01"
    with db.lock:
        cur = db.conn.execute("INSERT INTO local_sources(path,recursive,created_at) VALUES(?,1,?)", (str(adult), now))
        db.conn.execute("INSERT INTO channels(telegram_id,title,role,in_library,content_rating,holds,updated_at) VALUES(?,?,?,1,'nsfw','videos',?)", (ls.channel_id(cur.lastrowid), "Private", "local", now))
        db.conn.commit()
    assert col.ensure_source(db, str(adult / "Movies")) is None
    with db.lock:
        db._flush_event_buffer_locked()             # (log lines are written in small batches)
    assert any("marked NSFW" in r["message"] for r in db.conn.execute("SELECT message FROM events").fetchall())


def test_a_finished_download_is_named_from_the_collections_own_record_and_listed_in_sfw(db, tmp_path, monkeypatch):
    from telegram_archive.engines import local_scanner as ls, local_videos
    root = tmp_path / "Collection"
    f = root / "Dark (2017)" / "Season 01" / "Dark - S01E02.mkv"
    f.parent.mkdir(parents=True)
    f.write_bytes(BIG)
    monkeypatch.setattr(local_videos, "process", lambda *a, **k: {})            # no ffmpeg work: this is about naming and showing
    title(db)
    with db.lock:
        db.conn.execute("INSERT INTO collection_items(title_id,season,episode,name,state,path,updated_at) VALUES(1,1,2,'x','DONE',?,'t')", (str(f),))
        db.conn.commit()
    seen = []

    def fake_choose(_db, media_id, kind, tmdb_id, season=None, episode=None, fetch=None, imdb_id=None):
        seen.append((kind, season, episode, imdb_id))
        tid = sid.store_title(_db, {"kind": kind, "tmdb_id": 700, "imdb_id": imdb_id, "title": "Dark", "year": 2017})
        with _db.lock:
            _db.conn.execute("INSERT INTO media_screen(media_id,title_id,season,episode,state,confidence,updated_at) VALUES(?,?,?,?,'MATCHED',1,'t')", (media_id, tid, season, episode))
            _db.conn.commit()
        return {"title": "Dark"}
    monkeypatch.setattr(sid, "choose", fake_choose)
    monkeypatch.setattr(sid, "configured", lambda _db: False)                    # filename identification is NOT what names it here
    col.import_new(db, str(root))
    assert seen == [("tv", 1, 2, "tt5753856")]
    sfw = db.conn.execute("SELECT c.content_rating FROM media m JOIN channels c ON c.telegram_id=m.source_channel WHERE m.filename='Dark - S01E02.mkv'").fetchone()
    assert sfw["content_rating"] == "sfw"
    with db.reading() as c:                                                      # the SFW view (the default mode) lists it, with its title
        from telegram_archive.core.content_mode import FILTER_ACTIVE
        tok = FILTER_ACTIVE.set(True)
        try:
            with db.reading() as fc:
                rows = fc.execute("SELECT t.title FROM media_screen s JOIN media m ON m.id=s.media_id JOIN screen_titles t ON t.id=s.title_id WHERE s.state='MATCHED'").fetchall()
        finally:
            FILTER_ACTIVE.reset(tok)
    assert [r["title"] for r in rows] == ["Dark"]
    assert col.match_finished(db) == 0                                           # already named: not asked again


def test_a_round_imports_earlier_finished_downloads_that_were_never_named(db, tmp_path):
    f = tmp_path / "Collection" / "Movie (2020).mkv"
    f.parent.mkdir(parents=True)
    f.write_bytes(BIG)
    title(db, kind="movie", imdb="tt1234567", name="Movie")
    with db.lock:
        db.conn.execute("INSERT INTO collection_items(title_id,season,episode,name,state,path,updated_at) VALUES(1,0,0,'x','DONE',?,'t')", (str(f),))
        db.conn.commit()
    assert col.unnamed_finished(db) is True
    calls = []
    col.tick(db, meta_of=lambda k, i: {}, finder=lambda *a: [], server_base="", ensure_server=lambda: (True, ""), import_files=lambda d, r: calls.append(r), today=TODAY)
    assert calls == [str(tmp_path / "Collection")]
    f.unlink()
    assert col.unnamed_finished(db) is False                                    # a file that is gone is not waited for
