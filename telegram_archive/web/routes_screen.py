"""Movies and TV (the SFW side): provider keys, running the identification, and the person's choices for uncertain matches."""
from __future__ import annotations

import asyncio
import json
import re
import threading

from fastapi import APIRouter, HTTPException, Query, Request, Response
from fastapi.responses import StreamingResponse

from ..engines import screen_identify as sid
from ..metadata import screen_ids as si

KEYS = {"tmdb_api_key": "tmdb", "omdb_api_key": "omdb", "opensubtitles_api_key": "opensubtitles"}


def clean_key(field: str, raw) -> str:
    """The key itself from what was pasted: no spaces, quotes or hidden characters, and the key out of a URL or a "key: …" sentence (an e-mail
    from the provider, a copied address). Raises ValueError, in words, for text that is plainly not a key (OMDb's activation link)."""
    text = re.sub(r"[\s\u200b\u200c\u200d\ufeff\u00a0]+", " ", str(raw or "")).strip().strip("\"'`<>").strip()
    if not text:
        return ""
    if field == "omdb_api_key":
        if "verifykey" in text.lower():
            raise ValueError("That is OMDb's activation link, not the key. Open the link once to activate the key, then paste the key itself: 8 letters and digits, from the same e-mail.")
        found = re.search(r"apikey=([A-Za-z0-9]+)", text, re.I) or re.search(r"\bkey\b\W{0,4}(?:is\W{0,3})?([A-Za-z0-9]{6,12})\b", text, re.I)
        if found:
            text = found.group(1)
        text = text.replace(" ", "")
        if not re.fullmatch(r"[A-Za-z0-9]{6,12}", text):
            raise ValueError("An OMDb key is 8 letters and digits (for example 1a2b3c4d). Copy just the key from OMDb's e-mail.")
        return text
    found = re.search(r"api[_-]?key=([A-Za-z0-9._-]+)", text, re.I)
    if found:
        text = found.group(1)
    text = re.sub(r"^(bearer|token)\s+", "", text, flags=re.I).replace(" ", "")
    return text


def _mask(k: str) -> str:
    return (k[:4] + "…" + k[-4:]) if len(k) > 8 else ("set" if k else "")


def _ics_text(v: str) -> str:
    return str(v).replace("\\", "\\\\").replace(";", "\\;").replace(",", "\\,").replace("\r", "").replace("\n", "\\n")


def _ics_fold(line: str) -> str:
    out, data = [], line.encode("utf-8")
    while len(data) > 75:
        cut = 75
        while cut > 0 and (data[cut] & 0xC0) == 0x80:      # never split a multi-byte character
            cut -= 1
        out.append(data[:cut].decode("utf-8"))
        data = b" " + data[cut:]
    out.append(data.decode("utf-8"))
    return "\r\n".join(out)


def ics_calendar(events: list[dict]) -> str:
    """An iCalendar file of all-day events: `uid`, `date` (YYYY-MM-DD), `title`, `note`."""
    lines = ["BEGIN:VCALENDAR", "VERSION:2.0", "PRODID:-//Archive X//Airing//EN", "CALSCALE:GREGORIAN", "X-WR-CALNAME:Archive X: airing"]
    for e in events:
        day = str(e["date"]).replace("-", "")[:8]
        if len(day) != 8 or not day.isdigit():
            continue
        lines += ["BEGIN:VEVENT", f"UID:{e['uid']}", f"DTSTAMP:{day}T000000Z", f"DTSTART;VALUE=DATE:{day}", f"SUMMARY:{_ics_text(e['title'])}"]
        if e.get("note"):
            lines.append(f"DESCRIPTION:{_ics_text(e['note'])}")
        lines.append("END:VEVENT")
    lines.append("END:VCALENDAR")
    return "\r\n".join(_ics_fold(x) for x in lines) + "\r\n"


def register_screen_routes(router: APIRouter, *, db, require_auth, fetch=None):
    run_lock = threading.Lock()

    def start(channel: str | None) -> bool:
        if not run_lock.acquire(blocking=False):
            return False

        def work():
            try:
                sid.run(db, channel, fetch)
            except Exception as exc:
                db.log(f"Movie and show identification failed: {type(exc).__name__}: {exc}"[:300], "WARN")
            finally:
                run_lock.release()
        threading.Thread(target=work, name="screen-identify", daemon=True).start()
        return True

    wake = {"at": None}

    def wake_identify() -> bool:
        """Videos of SFW channels that were never named (Telegram channels get no scan of their own that names them) are named in the background when the
        Home, Movies or Series page is opened, at most every ten minutes. Nothing happens without a TMDB key or when nothing waits."""
        import time as _wake_time
        now = _wake_time.monotonic()
        if wake["at"] is not None and now - wake["at"] < 600:
            return False
        wake["at"] = now
        if not sid.configured(db) or not sid.pending(db):
            return False
        return start(None)

    @router.get("/api/screen/settings")
    async def screen_settings(request: Request):
        require_auth(request)
        out = {}
        for key in KEYS:
            v = str(db.setting(key) or "")
            out[key] = _mask(v)
            out[key.replace("_api_key", "") + "_configured"] = bool(v)
        out["tvmaze_enabled"] = sid.tvmaze_on(db)
        out["cinemeta_enabled"] = sid.catalogues_on(db)
        return out

    @router.post("/api/screen/settings")
    async def screen_settings_save(request: Request):
        """Save keys (a blank field keeps what is saved). `clear` lists keys to remove."""
        require_auth(request)
        body = await request.json()
        body = body if isinstance(body, dict) else {}
        saved = []
        cleaned: dict[str, str] = {}
        for key in KEYS:
            try:
                v = clean_key(key, body.get(key))
            except ValueError as exc:
                raise HTTPException(400, str(exc))   # nothing is saved when one of the keys is plainly wrong
            if v:
                cleaned[key] = v
        for key, v in cleaned.items():
            db.set_setting(key, v)
            saved.append(key)
        if "tvmaze_enabled" in body:
            db.set_setting("tvmaze_enabled", "1" if body["tvmaze_enabled"] else "0")
            saved.append("tvmaze_enabled")
        if "cinemeta_enabled" in body:
            db.set_setting("cinemeta_enabled", "1" if body["cinemeta_enabled"] else "0")
            saved.append("cinemeta_enabled")
        for key in body.get("clear") or []:
            if key in KEYS:
                db.set_setting(key, "")
        return {"ok": True, "saved": saved}

    @router.post("/api/screen/check")
    async def screen_check(request: Request):
        """Try a saved key against its provider with one harmless request."""
        require_auth(request)
        body = await request.json()
        provider = str((body or {}).get("provider") or "")
        screen = sid.make_screen(db, fetch)
        screen.cache = None   # a key test always asks the provider itself: an old answer says nothing about the key as it is now

        def work():
            if provider == "tmdb":
                if not screen.tmdb:
                    return {"ok": False, "error": "No TMDB key saved"}
                got = screen._t("/configuration")
                return {"ok": True} if got else {"ok": False, "error": "TMDB did not answer the test"}
            if provider == "omdb":
                if not screen.omdb:
                    return {"ok": False, "error": "No OMDb key saved"}
                got = screen.fetch(si.OMDB, {"i": "tt0111161", "apikey": screen.omdb}, {}) or {}
                if got.get("Response") == "True":
                    return {"ok": True}
                raise sid.ProviderError(401, str(got.get("Error") or "no answer"))
            if provider == "opensubtitles":
                if not screen.os_key:
                    return {"ok": False, "error": "No OpenSubtitles key saved"}
                screen.fetch(si.OPENSUBTITLES, {"moviehash": "0000000000000000"}, {"Api-Key": screen.os_key, "Accept": "application/json", "User-Agent": "ArchiveX v1"})
                return {"ok": True}
            raise HTTPException(400, "provider must be tmdb, omdb or opensubtitles")
        try:
            return await asyncio.to_thread(work)
        except HTTPException:
            raise
        except Exception as exc:
            db.log(f"Provider key check failed ({provider}): {type(exc).__name__}: {exc}"[:300], "WARN")
            return {"ok": False, "error": sid.key_trouble(provider, exc)}

    @router.post("/api/screen/identify")
    async def screen_identify_start(request: Request):
        """Identify every video of the SFW folders that has no answer yet (or those of one folder: `channel`)."""
        require_auth(request)
        body = await request.json() if request.headers.get("content-length") not in (None, "0") else {}
        if not await asyncio.to_thread(sid.configured, db):
            raise HTTPException(400, "Add a TMDB key first (Settings → Metadata)")
        return {"ok": True, "started": start((body or {}).get("channel"))}

    @router.get("/api/screen/status")
    async def screen_status(request: Request):
        require_auth(request)

        def read():
            with db.reading() as c:
                rows = c.execute("SELECT s.state, COUNT(*) n FROM media_screen s JOIN media m ON m.id=s.media_id GROUP BY s.state").fetchall()
            return {r["state"]: r["n"] for r in rows}
        return {"progress": sid.progress(), "counts": await asyncio.to_thread(read), "pending": len(await asyncio.to_thread(sid.pending, db)), "configured": sid.configured(db)}

    @router.get("/api/screen/search")
    async def screen_search(request: Request, q: str = "", kind: str = "movie"):
        """Look a title up by what was typed (a name, or an IMDb id tt…), to settle a video by hand."""
        require_auth(request)
        if kind not in ("movie", "tv"):
            raise HTTPException(400, "kind must be movie or tv")
        if len(q) > 200:
            raise HTTPException(400, "That is too long to be a title")
        try:
            return {"items": await asyncio.to_thread(sid.search_titles, db, q, kind, fetch)}
        except Exception as exc:
            db.log(f"Title search failed: {type(exc).__name__}: {exc}"[:300], "WARN")
            raise HTTPException(502, "The provider could not be reached")

    @router.get("/api/screen/review")
    async def screen_review(request: Request):
        """Videos the providers could not settle: with the candidates found, for the person to pick."""
        require_auth(request)

        def read():
            with db.reading() as c:
                rows = c.execute(
                    "SELECT m.id, m.filename, m.title, s.state, s.season, s.episode, s.candidates FROM media_screen s JOIN media m ON m.id=s.media_id "
                    "WHERE s.state IN ('REVIEW','UNMATCHED') ORDER BY s.state, m.filename LIMIT 500").fetchall()
            out = []
            for r in rows:
                d = dict(r)
                d["candidates"] = json.loads(d["candidates"] or "[]")
                d["parsed"] = si.parse_name(d["filename"] or "")
                out.append(d)
            return out
        return {"items": await asyncio.to_thread(read)}

    @router.post("/api/screen/review/{media_id}")
    async def screen_choose(media_id: int, request: Request):
        """Settle one video: `kind` (movie / tv), `tmdb_id`, and for a show `season` and `episode`."""
        require_auth(request)
        body = await request.json()
        body = body if isinstance(body, dict) else {}
        kind = str(body.get("kind") or "")
        if kind not in ("movie", "tv"):
            raise HTTPException(400, "kind must be movie or tv")
        try:
            tmdb_id = int(body["tmdb_id"]) if body.get("tmdb_id") not in (None, "") else None
            season = int(body["season"]) if body.get("season") is not None else None
            episode = int(body["episode"]) if body.get("episode") is not None else None
        except (TypeError, ValueError):
            raise HTTPException(400, "tmdb_id, season and episode must be numbers")
        imdb = str(body.get("imdb_id") or "").strip().lower() or None
        if imdb and not (imdb.startswith("tt") and imdb[2:].isdigit()):
            raise HTTPException(400, "An IMDb id looks like tt0133093")
        if tmdb_id is None and not imdb:
            raise HTTPException(400, "Give a TMDB id, an IMDb id, or pick one of the titles")
        try:
            return {"ok": True, **await asyncio.to_thread(sid.choose, db, int(media_id), kind, tmdb_id, season, episode, fetch, imdb)}
        except LookupError as exc:
            raise HTTPException(404, str(exc))
        except Exception as exc:
            db.log(f"Choosing a title failed: {type(exc).__name__}: {exc}"[:300], "WARN")
            raise HTTPException(502, "The provider could not be reached")


    # ------------------------------------------------------------------
    # Home and Discover (SFW): what to continue, what airs this week, what was added, and what to find in Cinemeta's open catalogues.
    # ------------------------------------------------------------------
    import time as _time
    discover_cache: dict[str, tuple[float, object]] = {}
    GENRES = {"Action", "Adventure", "Animation", "Biography", "Comedy", "Crime", "Documentary", "Drama", "Family", "Fantasy", "History", "Horror", "Mystery", "Romance", "Sci-Fi", "Sport", "Thriller", "War", "Western"}

    # Cinemeta's own lists: Popular (top), New (year), Featured (imdbRating). The streaming lists come from TMDB ("where to watch"), so they need its key.
    CATALOGS = {"popular": "top", "new": "year", "featured": "imdbRating"}
    SERVICES = {"netflix": 8, "hbomax": 1899, "disney": 337, "prime": 119, "apple": 350}            # TMDB's "where to watch" numbers (the backup source)
    STREAM_LISTS = {"netflix": "nfx", "hbomax": "hbm", "disney": "dnp", "prime": "amp", "apple": "atp"}   # the same services in the Streaming Catalogs add-on
    ANIME_LISTS = {"anime-airing": "myanimelist_top-airing", "anime-series": "myanimelist_top-series", "anime-movies": "myanimelist_top-movies"}
    PAGE = 50
    TMDB_GENRES = {
        "movie": {"Action": 28, "Adventure": 12, "Animation": 16, "Comedy": 35, "Crime": 80, "Documentary": 99, "Drama": 18, "Family": 10751, "Fantasy": 14, "History": 36, "Horror": 27, "Mystery": 9648,
                  "Romance": 10749, "Sci-Fi": 878, "Thriller": 53, "War": 10752, "Western": 37},
        "tv": {"Action": 10759, "Adventure": 10759, "Animation": 16, "Comedy": 35, "Crime": 80, "Documentary": 99, "Drama": 18, "Family": 10751, "Fantasy": 10765, "Mystery": 9648, "Sci-Fi": 10765,
               "War": 10768, "Western": 37},
    }

    def _catalog_get(path: str, base: str = ""):
        """One catalogue answer (Cinemeta unless another add-on's address is given), kept ten minutes: the catalogues change slowly, and the page asks for the same few again and again."""
        key = (base or si.CINEMETA) + path
        hit = discover_cache.get(key)
        if hit and _time.monotonic() - hit[0] < 600:
            return hit[1]
        got, failure = None, None
        for attempt in (0, 1):                  # a list's host that answers 504 or times out often answers a moment later: one more try
            try:
                got = (fetch or sid.http_fetch)(key, {}, {})
                failure = None
                break
            except Exception as exc:
                failure = exc
                if attempt == 0:
                    _time.sleep(1.0)
        if failure is not None:
            if hit:                             # still down: the last good answer (however old) beats an empty row
                db.log(f"A catalogue list could not be reached ({type(failure).__name__}); the last good answer is shown", "INFO")
                return hit[1]
            raise failure
        if len(discover_cache) > 200:
            # (only the oldest half goes: the last good answers are what keeps a row filled while its host is down)
            for old in sorted(discover_cache, key=lambda k: discover_cache[k][0])[:100]:
                discover_cache.pop(old, None)
        discover_cache[key] = (_time.monotonic(), got)
        return got

    def _in_library(imdb_ids: list[str]) -> dict[str, dict]:
        """Which of these IMDb ids are already in the library (visible in the current mode): imdb -> {kind, id}."""
        ids = [i for i in dict.fromkeys(imdb_ids) if re.fullmatch(r"tt\d{5,10}", i or "")]
        if not ids:
            return {}
        with db.reading() as c:
            rows = c.execute(
                f"SELECT DISTINCT t.id,t.kind,t.imdb_id FROM screen_titles t JOIN media_screen s ON s.title_id=t.id AND s.state='MATCHED' JOIN media m ON m.id=s.media_id "
                f"WHERE t.imdb_id IN ({','.join('?' for _ in ids)})", ids).fetchall()
        return {r["imdb_id"]: {"kind": r["kind"], "id": r["id"]} for r in rows}

    def _in_library_tmdb(media: str, ids: list[int]) -> dict[int, dict]:
        """Which of these TMDB ids (movies or shows) are already in the library: tmdb id -> {kind, id}."""
        ids = [int(i) for i in dict.fromkeys(ids) if i]
        if not ids:
            return {}
        with db.reading() as c:
            rows = c.execute(
                f"SELECT DISTINCT t.id,t.kind,t.tmdb_id FROM screen_titles t JOIN media_screen s ON s.title_id=t.id AND s.state='MATCHED' JOIN media m ON m.id=s.media_id "
                f"WHERE t.kind=? AND t.tmdb_id IN ({','.join('?' for _ in ids)})", [media, *ids]).fetchall()
        return {int(r["tmdb_id"]): {"kind": r["kind"], "id": r["id"]} for r in rows}

    def _tmdb_card(r: dict, media: str, mine: dict[int, dict]) -> dict:
        tid = int(r.get("id") or 0)
        date = str(r.get("release_date") or r.get("first_air_date") or "")[:4]
        vote = float(r.get("vote_average") or 0)
        return {"imdb": f"tmdb-{tid}", "kind": "tv" if media == "tv" else "movie", "title": r.get("title") or r.get("name") or "", "year": int(date) if date.isdigit() else None,
                "poster": si.image_url(r.get("poster_path") or "", "w500"), "background": si.image_url(r.get("backdrop_path") or "", "w780"), "rating": f"{vote:.1f}" if vote else "",
                "overview": r.get("overview") or "", "genres": [], "library": mine.get(tid)}

    def _genre_names(raw) -> list[str]:
        """The genres of a stored title (a JSON list of names or of {name} objects) as up to four names."""
        try:
            items = json.loads(raw or "[]")
        except (TypeError, ValueError):
            return []
        return [str(g.get("name") if isinstance(g, dict) else g) for g in items if g][:4] if isinstance(items, list) else []

    def _card(m: dict, mine: dict[str, dict]) -> dict:
        imdb = str(m.get("imdb_id") or m.get("id") or "")
        year = str(m.get("year") or m.get("releaseInfo") or "")[:4]
        return {"imdb": imdb, "kind": "tv" if m.get("type") == "series" else "movie", "title": m.get("name") or "", "year": int(year) if year.isdigit() else None,
                "poster": m.get("poster") or "", "background": m.get("background") or "", "rating": str(m.get("imdbRating") or ""),
                "overview": m.get("description") or "", "genres": [g for g in (m.get("genres") or []) if isinstance(g, str)][:4], "library": mine.get(imdb)}

    # ------------------------------------------------------------------
    # Add-ons the person adds (Settings, Addons): extra Stremio catalogue add-ons whose lists show in Discover.
    # ------------------------------------------------------------------
    import hashlib as _hashlib
    from ..metadata import addon_client as ac, reviews as rv, streaming_server as ss, stremio_runtime as _runtime
    MAX_ADDONS = 12
    from ..core import content_mode as _cm_addons

    def _sfw_only() -> None:
        """Add-ons are an SFW feature: in NSFW mode nothing is shown of them and nothing is asked of them (no title or file name leaves for an add-on)."""
        if _cm_addons.get_mode(db) != "sfw":
            raise HTTPException(409, "Add-ons are available in SFW mode only.")

    def _in_sfw() -> bool:
        return _cm_addons.get_mode(db) == "sfw"

    def _saved_addons() -> list[dict]:
        raw = db.setting("catalog_addons")
        out = []
        for a in raw if isinstance(raw, list) else []:
            if isinstance(a, dict) and isinstance(a.get("url"), str) and re.fullmatch(r"[0-9a-f]{10}", str(a.get("id") or "")):
                out.append({"id": a["id"], "url": a["url"], "name": str(a.get("name") or "")[:60]})
        return out

    def _sync_local() -> bool:
        on = str(db.setting("addons_allow_local") or "") in {"1", "true", "True"}
        ac.set_allow_local(on)
        return on

    def _addon_json(url: str):
        """An add-on's answer, kept ten minutes like the other catalogues."""
        _sync_local()
        hit = discover_cache.get(url)
        if hit and _time.monotonic() - hit[0] < 600:
            return hit[1]
        got = ac.get_json(url)
        if len(discover_cache) > 200:
            discover_cache.clear()
        discover_cache[url] = (_time.monotonic(), got)
        return got

    def _addons_view() -> dict:
        items = []
        _sync_local()
        for a in _saved_addons():
            try:
                items.append({"id": a["id"], "url": a["url"], **ac.parse_manifest(_addon_json(a["url"] + "/manifest.json"))})
            except Exception as exc:
                items.append({"id": a["id"], "url": a["url"], "name": a["name"] or a["url"].split("/")[2], "description": "", "version": "", "lists": [], "error": str(exc)[:160] or "It could not be reached."})
        gone = sid.removed_builtins(db)
        return {"builtin": [{"id": k, "name": n, "what": w} for k, n, w in sid.BUILTIN_ADDONS if k not in gone],
                "removed": [{"id": k, "name": n, "what": w} for k, n, w in sid.BUILTIN_ADDONS if k in gone],
                "items": items, "allow_local": _sync_local()}

    @router.get("/api/screen/addons")
    async def addons_list(request: Request):
        require_auth(request)
        _sfw_only()
        return await asyncio.to_thread(_addons_view)

    # ------------------------------------------------------------------
    # Streams from the person's add-ons (a title's page): links that open elsewhere, and direct streams from their own sources or public-domain hosts.
    # ------------------------------------------------------------------
    import secrets as _secrets
    stream_tokens: dict[str, tuple[float, str]] = {}

    def _asks_for(manifest: dict, resource: str, kind: str, ident: str) -> bool:
        for r in manifest.get("resources") or []:
            name = r if isinstance(r, str) else (r or {}).get("name")
            if name != resource:
                continue
            types = (manifest.get("types") or []) if isinstance(r, str) else ((r or {}).get("types") or manifest.get("types") or [])
            prefixes = (manifest.get("idPrefixes") or []) if isinstance(r, str) else ((r or {}).get("idPrefixes") or manifest.get("idPrefixes") or [])
            if types and kind not in types:
                return False
            return not prefixes or any(ident.startswith(str(x)) for x in prefixes)
        return False

    server_seen: dict[str, tuple[float, bool]] = {}

    def _server_up(base: str, fresh: bool = False) -> bool:
        """Is the streaming server answering? Asked at most every 15 seconds (the title page asks for streams often)."""
        now = _time.monotonic()
        hit = server_seen.get(base)
        if hit and not fresh and now - hit[0] < 15:
            return hit[1]
        up = ss.reachable(base)
        server_seen[base] = (now, up)
        return up

    def _stream_token(url: str) -> str:
        now = _time.monotonic()
        for k in [k for k, (at, _u) in stream_tokens.items() if now - at > 7200]:
            stream_tokens.pop(k, None)
        if len(stream_tokens) > 400:
            stream_tokens.clear()
        token = _secrets.token_urlsafe(18)
        stream_tokens[token] = (now, url)
        return token

    @router.get("/api/screen/streams/{kind}/{ident}")
    async def title_streams(kind: str, ident: str, request: Request, season: int | None = None, episode: int | None = None):
        """What the person's add-ons offer for a title: links that open elsewhere (a YouTube id, an external page), and direct streams. A direct stream plays here only from their own
        sources or a public HTTPS host; any other is listed as not played. A torrent plays through the person's Stremio streaming server (Settings, Addons) when it is running. Only add-ons that answer for streams are asked."""
        require_auth(request)
        _sfw_only()
        if kind not in ("movie", "series") or not re.fullmatch(r"tt\d{5,10}", ident):
            raise HTTPException(400, "Unknown title")
        sid_ = ident if kind == "movie" else (f"{ident}:{int(season)}:{int(episode)}" if season is not None and episode is not None else "")

        def work():
            _sync_local()
            items: list[dict] = []
            skipped = 0
            asked: list[str] = []
            for a in _saved_addons():
                try:
                    manifest = _addon_json(a["url"] + "/manifest.json")
                    if not isinstance(manifest, dict) or not _asks_for(manifest, "stream", kind, ident) or not sid_:
                        continue
                    name = str(manifest.get("name") or a["name"] or "Add-on")[:40]
                    got = _addon_json(f"{a['url']}/stream/{kind}/{si.quote(sid_, safe='')}.json")
                    found, skip = ac.classify_streams((got or {}).get("streams") if isinstance(got, dict) else [], name)
                    for stream in found:
                        tags = si.quality_of(stream.get("name") or "")
                        stream.update({"height": tags["height"], "quality": tags["resolution"], "source": tags["source"], "hdr": tags["hdr"], "languages": tags["languages"]})
                except Exception:
                    continue
                asked.append(name)
                skipped += skip
                items.extend(found)
            server = ss.configured(db)
            if any(i["kind"] == "torrent" for i in items) and not _server_up(server):
                # a streaming server that Archive X set up itself is started now, in the background: by the time a stream is chosen it is usually answering
                from ..metadata import stremio_runtime as _rt
                if _rt.warm(server == ss.DEFAULT, False):
                    _server_up(server, True)
            for it in items:
                if it["kind"] == "torrent":
                    # a torrent plays through the person's own Stremio streaming server, when it is there; without it the stream is listed and says what is missing
                    hash_, idx, trackers = it.pop("infoHash", ""), it.pop("fileIdx", None), it.pop("trackers", [])
                    it["torrent"] = True
                    if _server_up(server):
                        it["kind"], it["url"] = "play", ss.torrent_url(server, hash_, idx, trackers)
                    else:
                        it["kind"], it["url"], it["host"] = "blocked", "", "streaming server"
                url = it.pop("url", "")
                if it["kind"] == "play" and url:
                    it["play"] = f"/api/screen/stream/{_stream_token(url)}"
            return {"ok": True, "items": items[:80], "skipped": skipped, "addons": asked, "torrents": any(i.get("torrent") for i in items),
                    "streaming_server": {"url": server, "up": _server_up(server)} if any(i.get("torrent") for i in items) else None}
        return await asyncio.to_thread(work)

    @router.post("/api/screen/stream-download")
    async def download_stream(request: Request):
        """Download one listed stream to this computer (the Download button on a stream; a torrent, or a plain link that may be played here): `play` is the stream's own address from the list, with the title it belongs to
        (`kind`, `ident`, and for a show `season` and `episode`). It is saved into the Collection folder and shown in Downloads. Nothing else of the title is looked for."""
        require_auth(request)
        _sfw_only()
        from ..engines import collection as col
        from ..engines import collection_worker as cw
        body = await request.json()
        body = body if isinstance(body, dict) else {}
        kind, ident = str(body.get("kind") or ""), str(body.get("ident") or "")
        if kind not in ("movie", "series") or not re.fullmatch(r"tt\d{5,10}", ident):
            raise HTTPException(400, "A movie or show with an IMDb number is required.")
        token = str(body.get("play") or "").rsplit("/", 1)[-1]
        hit = stream_tokens.get(token)
        if not hit:
            raise HTTPException(404, "That stream is no longer available. Open the title's page again.")
        server = ss.configured(db)
        direct = ""
        try:
            info_hash, file_idx, trackers = ss.parse_torrent_url(server, hit[1])
            if not info_hash:
                raise HTTPException(400, "That is not a torrent hash.")
        except ValueError:
            # not a torrent: a plain link (a debrid or direct file) is downloaded as it is, from the places a stream may be played from and nowhere else
            if not ac.stream_origin(hit[1]):
                raise HTTPException(400, "That stream cannot be downloaded.")
            info_hash, file_idx, trackers, direct = "", None, [], hit[1]
        season = body.get("season") if isinstance(body.get("season"), int) else 0
        episode = body.get("episode") if isinstance(body.get("episode"), int) else 0
        if kind == "series" and not (season >= 0 and episode >= 1):
            raise HTTPException(400, "A show needs its season and episode.")

        def work():
            meta = {}
            try:
                meta = cw.meta_of_factory(db)(kind, ident)
            except Exception:
                pass
            title = str(meta.get("name") or body.get("title") or "").strip()
            digits = re.match(r"\d{4}", str(meta.get("releaseInfo") or meta.get("year") or ""))
            year = int(digits.group(0)) if digits else (int(body["year"]) if isinstance(body.get("year"), int) else None)
            if not title:
                raise HTTPException(502, "The catalogue could not name that title. Try again in a moment.")
            try:
                return col.enqueue_stream(db, kind, ident, title, year, str(meta.get("poster") or body.get("poster") or ""), season, episode,
                                          release=str(body.get("name") or ""), info_hash=info_hash, file_idx=file_idx, trackers=trackers, url=direct)
            except ValueError as exc:
                raise HTTPException(409, str(exc))
        out = await asyncio.to_thread(work)
        cw.start_for(db)
        cw.worker_for(db).kick()
        return {"ok": True, **out}

    _stream_notes: dict[str, float] = {}

    def _stream_note(url: str, message: str, level: str = "INFO", *, server=None) -> None:
        """One line in the log about a listed stream (its kind and host, never its address: it can carry a key), at most one of each message a minute."""
        try:
            kind = "torrent" if ss.is_torrent_url(server if server is not None else ss.configured(db), url) else "direct"
            from urllib.parse import urlsplit
            host = (urlsplit(url).netloc.rsplit("@", 1)[-1] or "-")[:60]   # (no user name or key that may sit before the @)
            line = f"Stream ({kind}, {host}): {message}"[:400]
            now = _time.monotonic()
            if now - _stream_notes.get(line[:120], -1e9) >= 60:
                _stream_notes[line[:120]] = now
                db.log(line, level)
        except Exception:
            pass

    @router.get("/api/screen/stream/{token}")
    async def play_stream(token: str, request: Request):
        """Plays a direct stream that was listed as playable, passing its bytes on (and the range the player asks for). Only the addresses this app listed can be played."""
        require_auth(request)
        hit = stream_tokens.get(token)
        if not hit:
            raise HTTPException(404, "That stream is no longer available. Open the title's page again.")
        url = hit[1]

        server = ss.configured(db)

        def opened():
            _sync_local()
            if ss.is_torrent_url(server, url):          # a torrent link of the streaming server: only that address, no redirects
                return ss.open_torrent(server, url, request.headers.get("range", ""))
            return ac.open_stream(url, request.headers.get("range", ""))
        started = _time.monotonic()
        try:
            resp = await asyncio.to_thread(opened)
        except Exception as exc:
            _stream_note(url, f"The stream could not be opened after {_time.monotonic() - started:.1f}s: {type(exc).__name__}: {exc}", "WARN", server=server)
            raise HTTPException(502, "The stream could not be reached.") from exc
        if _time.monotonic() - started >= 4.0:      # a slow start (a torrent finding its first peers, a busy host) is worth a line: it is what "it keeps loading" is made of
            _stream_note(url, f"The stream took {_time.monotonic() - started:.1f}s to start (status {getattr(resp, 'status', 200)})", "INFO", server=server)
        headers = {k: v for k, v in ((h, resp.headers.get(h)) for h in ("Content-Type", "Content-Length", "Content-Range", "Accept-Ranges")) if v}

        async def body():
            try:
                while True:
                    chunk = await asyncio.to_thread(resp.read, 65536)
                    if not chunk:
                        break
                    yield chunk
            finally:
                resp.close()
        return StreamingResponse(body(), status_code=getattr(resp, "status", 200) or 200, headers=headers)

    compat_info: dict[str, dict] = {}

    async def _compat_probe(url: str, token: str) -> dict:
        """What ffprobe says about a listed stream (asked once per stream, and remembered while the stream is listed)."""
        from ..playback import media_tools
        if token not in compat_info:
            if len(compat_info) > 200:
                compat_info.clear()
            try:
                compat_info[token] = await media_tools.probe(url, 45.0)
            except FileNotFoundError as exc:
                raise HTTPException(503, "ffmpeg is needed to convert this video for the browser.") from exc
            except Exception as exc:
                _stream_note(url, f"ffprobe could not read the stream: {type(exc).__name__}: {exc}", "WARN")
                raise HTTPException(502, "The stream could not be read.") from exc
        return compat_info[token]

    @router.get("/api/screen/stream-compat/{token}/info")
    async def stream_compat_info(token: str, request: Request):
        """The length and codecs of a listed stream, for the player when it plays the converted version (the converted stream is live, so it cannot tell its own length)."""
        require_auth(request)
        _sfw_only()
        hit = stream_tokens.get(token)
        if not hit:
            raise HTTPException(404, "That stream is no longer available. Open the title's page again.")
        info = await _compat_probe(hit[1], token)
        return {"duration": info.get("duration") or 0, "vcodec": info.get("vcodec") or "", "acodec": info.get("acodec") or "", "height": info.get("height") or 0}

    @router.get("/api/screen/stream-compat/{token}")
    async def stream_compat(token: str, request: Request, t: float = 0.0):
        """A listed stream converted on this PC into a fragmented MP4 every browser plays (what Stremio's streaming server does for the player): video is copied when it is H.264 and
        converted otherwise, audio becomes AAC unless it already plays. `t` starts at that second, which is how the player seeks."""
        require_auth(request)
        _sfw_only()
        from ..playback import media_tools
        hit = stream_tokens.get(token)
        if not hit:
            raise HTTPException(404, "That stream is no longer available. Open the title's page again.")
        ffmpeg = media_tools.find_ffmpeg()
        if not ffmpeg:
            raise HTTPException(503, "ffmpeg is needed to convert this video for the browser.")
        info = await _compat_probe(hit[1], token)
        t0 = max(0.0, min(float(t), float(info.get("duration") or 0) or 1e9)) if t == t else 0.0
        encoder = await media_tools.best_h264_encoder()
        hevc_copy = request.query_params.get("hevc") == "1"   # the player says this web view decodes HEVC: the video is copied, only the sound is converted
        plan = media_tools.plan_compat(info, hevc_copy)
        if not plan["copy_video"] and encoder == "copy":
            encoder = "libx264"
        cmd = media_tools.compat_command(ffmpeg, hit[1], info, t0, "copy" if plan["copy_video"] else encoder, hevc_copy=hevc_copy)
        proc = await asyncio.create_subprocess_exec(*cmd, stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE, creationflags=media_tools._NO_WINDOW)
        try:
            first = await asyncio.wait_for(proc.stdout.read(256 * 1024), timeout=25.0)
        except asyncio.TimeoutError:
            first = b""
        if not first:
            try:
                proc.kill()
            except ProcessLookupError:
                pass
            try:
                tail = (await asyncio.wait_for(proc.stderr.read(2000), timeout=2.0)).decode("utf-8", "ignore").strip()[-300:]
            except Exception:
                tail = ""
            _stream_note(hit[1], f"The conversion produced nothing within 25 s (ffmpeg: {tail or 'no message'})", "WARN")
            raise HTTPException(502, "This video could not be converted.")

        async def body():
            try:
                yield first
                while True:
                    chunk = await proc.stdout.read(256 * 1024)
                    if not chunk:
                        break
                    yield chunk
            finally:
                if proc.returncode is None:
                    try:
                        proc.kill()
                    except ProcessLookupError:
                        pass
                try:
                    await asyncio.wait_for(proc.wait(), timeout=3)
                except Exception:
                    pass
        return StreamingResponse(body(), media_type="video/mp4", headers={"Accept-Ranges": "none", "Cache-Control": "no-store", "X-Accel-Buffering": "no", "X-Compat-Start": f"{t0:.3f}"})

    @router.get("/api/screen/cast/{name}")
    async def cast_person(name: str, request: Request):
        """What a cast member is in: the movies and shows of the library that list them, and their other work from TMDB. Asked by name, from a title's cast list."""
        require_auth(request)
        if not _in_sfw():
            return {"ok": True, "name": name, "image": "", "library": [], "items": [], "reason": ""}
        name = " ".join(name.split())[:120]

        def work():
            with db.reading() as c:
                row = c.execute("SELECT id, name, image, tmdb_id FROM performers WHERE content_rating='sfw' AND LOWER(name)=LOWER(?) ORDER BY id LIMIT 1", (name,)).fetchone()
                library = []
                if row:
                    library = [{"id": r["id"], "kind": r["kind"], "title": r["title"], "year": r["year"], "poster": si.image_url(r["poster"], "w342")} for r in c.execute(
                        "SELECT DISTINCT t.id,t.kind,t.title,t.year,t.poster FROM video_performers vp JOIN media_screen s ON s.media_id=vp.video_id AND s.state='MATCHED' "
                        "JOIN screen_titles t ON t.id=s.title_id WHERE vp.performer_id=? ORDER BY t.title", (row["id"],)).fetchall()]
            tid = str(row["tmdb_id"] or "").strip() if row else ""
            scr = sid.make_screen(db, fetch)
            image = si.image_url(row["image"], "w185") if row and row["image"] and not str(row["image"]).startswith(("http", "/")) else ""
            if not scr.tmdb:
                return {"ok": True, "name": name, "image": image, "library": library, "items": [], "reason": "tmdb"}
            if not tid.isdigit():                                       # not in the library or not linked: the best-known person with exactly that name
                hits = [r for r in (scr._t("/search/person", query=name).get("results") or []) if si._norm_title(r.get("name", "")) == si._norm_title(name)]
                hits.sort(key=lambda r: -float(r.get("popularity") or 0))
                tid = str(hits[0]["id"]) if hits else ""
                if hits and not image:
                    image = si.image_url(hits[0].get("profile_path") or "", "w185")
            if not tid.isdigit():
                return {"ok": True, "name": name, "image": image, "library": library, "items": [], "reason": "unlinked"}
            return {"ok": True, "name": name, "image": image, "library": library, "items": _credits_of(scr, int(tid)), "reason": ""}
        try:
            return await asyncio.to_thread(work)
        except Exception as exc:
            db.log(f"Cast lookup failed: {type(exc).__name__}: {exc}"[:300], "WARN")
            return {"ok": True, "name": name, "image": "", "library": [], "items": [], "reason": "unreachable"}

    def _credits_of(scr, tid: int) -> list[dict]:
        got = scr._t(f"/person/{tid}/combined_credits")
        rows = [r for r in (got.get("cast") or []) if r.get("media_type") in ("movie", "tv") and not (set(r.get("genre_ids") or []) & {10767, 10763})]   # no talk shows or news appearances
        rows.sort(key=lambda r: -float(r.get("popularity") or 0))
        seen: set[tuple] = set()
        uniq = []
        for r in rows:
            key = (r["media_type"], r.get("id"))
            if key not in seen:
                seen.add(key)
                uniq.append(r)
        items = []
        for media in ("movie", "tv"):
            part = [r for r in uniq if r["media_type"] == media]
            mine = _in_library_tmdb(media, [int(r.get("id") or 0) for r in part])
            for r in part:
                if int(r.get("id") or 0) in mine:
                    continue
                card = _tmdb_card(r, media, mine)
                card["character"] = str(r.get("character") or "")[:80]
                card["_pop"] = float(r.get("popularity") or 0)
                items.append(card)
        items.sort(key=lambda x: -x.pop("_pop"))
        return items[:30]

    @router.get("/api/screen/person-credits/{performer_id}")
    async def person_credits(performer_id: int, request: Request):
        """The other movies and shows an actor of the SFW library is in (TMDB's credits for that person), most popular first, without the ones already in the library: they are listed above."""
        require_auth(request)
        if not _in_sfw():
            return {"ok": True, "items": [], "reason": ""}

        def work():
            with db.reading() as c:
                row = c.execute("SELECT name, tmdb_id, content_rating FROM performers WHERE id=?", (performer_id,)).fetchone()
            if not row or (row["content_rating"] or "nsfw") != "sfw":
                return {"ok": True, "items": [], "reason": ""}
            tid = str(row["tmdb_id"] or "").strip()
            scr = sid.make_screen(db, fetch)
            if not scr.tmdb or not tid.isdigit():
                return {"ok": True, "items": [], "reason": "tmdb" if not scr.tmdb else "unlinked"}
            return {"ok": True, "items": _credits_of(scr, int(tid)), "reason": ""}
        try:
            return await asyncio.to_thread(work)
        except Exception as exc:
            db.log(f"Credits lookup failed: {type(exc).__name__}: {exc}"[:300], "WARN")
            return {"ok": True, "items": [], "reason": "unreachable"}

    @router.get("/api/screen/reviews/{kind}/{ident}")
    async def title_reviews(kind: str, ident: str, request: Request):
        """Critics' scores (Rotten Tomatoes, Metacritic) and the opening of what critics said, from Wikidata and Wikipedia: no key, only the IMDb number is sent."""
        require_auth(request)
        if not _in_sfw():
            return {"ok": True, "scores": [], "summary": None}
        if kind not in ("movie", "series") or not re.fullmatch(r"tt\d{5,10}", ident):
            raise HTTPException(400, "Unknown title")
        return {"ok": True, **await asyncio.to_thread(rv.reviews_for, ident)}

    @router.get("/api/screen/addon-meta/{kind}/{ident}")
    async def addon_meta(kind: str, ident: str, request: Request):
        """Extra details about a title from the person's add-ons that answer for details (ratings, cast and production notes, post-credit scenes and the like): plain text and https links."""
        require_auth(request)
        if not _in_sfw():
            return {"ok": True, "items": []}
        if kind not in ("movie", "series") or not re.fullmatch(r"tt\d{5,10}", ident):
            raise HTTPException(400, "Unknown title")

        def work():
            _sync_local()
            out: list[dict] = []
            for a in _saved_addons():
                try:
                    manifest = _addon_json(a["url"] + "/manifest.json")
                    if not isinstance(manifest, dict) or not _asks_for(manifest, "meta", kind, ident):
                        continue
                    name = str(manifest.get("name") or a["name"] or "Add-on")[:40]
                    got = _addon_json(f"{a['url']}/meta/{kind}/{ident}.json")
                except Exception:
                    continue
                meta = (got or {}).get("meta") if isinstance(got, dict) else None
                if not isinstance(meta, dict):
                    continue
                text = str(meta.get("description") or "").strip()[:2500]
                rating = str(meta.get("imdbRating") or "")[:8]
                links = [{"name": str(x.get("name") or "")[:60], "category": str(x.get("category") or "")[:30], "url": x["url"]} for x in (meta.get("links") or [])[:40]
                         if isinstance(x, dict) and isinstance(x.get("url"), str) and x["url"].startswith("https://") and len(x["url"]) < 400 and x.get("name")][:12]
                if text or links:
                    out.append({"addon": name, "text": text, "rating": rating, "links": links})
            return {"ok": True, "items": out[:8]}
        return await asyncio.to_thread(work)

    # ------------------------------------------------------------------
    # Subtitles from the person's add-ons (the official OpenSubtitles add-on and others) for a video of the library whose title has an IMDb number.
    # ------------------------------------------------------------------
    sub_tokens: dict[str, tuple[float, str]] = {}
    LANGS = {"eng": "English", "spa": "Spanish", "fre": "French", "fra": "French", "ger": "German", "deu": "German", "ita": "Italian", "por": "Portuguese", "pob": "Portuguese (Brazil)",
             "rus": "Russian", "jpn": "Japanese", "kor": "Korean", "chi": "Chinese", "zho": "Chinese", "ara": "Arabic", "hin": "Hindi", "tur": "Turkish", "dut": "Dutch", "nld": "Dutch",
             "pol": "Polish", "swe": "Swedish", "ind": "Indonesian", "vie": "Vietnamese", "tha": "Thai", "ben": "Bengali", "tam": "Tamil", "tel": "Telugu", "heb": "Hebrew", "gre": "Greek"}

    def _subs_for(kind: str, ident: str, sid_: str, filename: str, size: int) -> dict:
        """Subtitle files the person's add-ons list for one title (and episode), as tokens: the address behind each is only ever read through the token."""
        _sync_local()
        items: list[dict] = []
        now = _time.monotonic()
        for k in [k for k, (at, _u) in sub_tokens.items() if now - at > 7200]:
            sub_tokens.pop(k, None)
        # Stremio's own subtitle add-on is built in (removable like the other built-in ones), so subtitles are there before any add-on is installed.
        sources = _saved_addons() + ([{"id": "", "url": sid.OPENSUBTITLES_URL, "name": "OpenSubtitles"}] if sid.builtin_on(db, "subtitles") else [])
        for a in sources:
            try:
                manifest = _addon_json(a["url"] + "/manifest.json")
                if not isinstance(manifest, dict) or not _asks_for(manifest, "subtitles", kind, ident):
                    continue
                name = str(manifest.get("name") or a["name"] or "Add-on")[:40]
                extra = "&".join(p for p in (f"filename={si.quote(filename, safe='')}" if filename else "", f"videoSize={int(size)}" if size else "") if p)   # what the add-on matches the file by
                got = _addon_json(f"{a['url']}/subtitles/{kind}/{si.quote(sid_, safe='')}" + (f"/{extra}" if extra else "") + ".json")
            except Exception:
                continue
            for sub in ((got or {}).get("subtitles") or [])[:120] if isinstance(got, dict) else []:
                if not isinstance(sub, dict) or not isinstance(sub.get("url"), str) or not ac.stream_origin(sub["url"]):
                    continue
                lang = str(sub.get("lang") or "")[:12]
                if len(sub_tokens) > 600:
                    sub_tokens.clear()
                token = _secrets.token_urlsafe(12)
                sub_tokens[token] = (now, sub["url"])
                items.append({"token": token, "language": lang, "label": f"{LANGS.get(lang.lower(), lang.upper() or 'Unknown')} · {name}"})
        items.sort(key=lambda x: (x["language"].lower() != "eng", x["label"]))
        return {"ok": True, "items": items[:60]}

    @router.get("/api/screen/subtitles/{cid}/{mid}")
    async def addon_subtitles(cid: str, mid: int, request: Request):
        """Subtitle files the person's add-ons have for this video (by its IMDb number, and season and episode for a show), listed by language. Nothing is fetched until one is chosen."""
        require_auth(request)
        if not _in_sfw():
            return {"ok": True, "items": []}

        def work():
            with db.reading() as c:
                row = c.execute("SELECT t.imdb_id, t.kind, s.season, s.episode, m.filename, m.size FROM media m JOIN media_screen s ON s.media_id=m.id AND s.state='MATCHED' JOIN screen_titles t ON t.id=s.title_id "
                                "WHERE m.source_channel=? AND m.source_message_id=?", (cid, mid)).fetchone()
            if not row or not re.fullmatch(r"tt\d{5,10}", str(row["imdb_id"] or "")):
                return {"ok": True, "items": []}
            kind = "series" if row["kind"] == "tv" else "movie"
            ident = row["imdb_id"]
            sid_ = ident if kind == "movie" else (f"{ident}:{int(row['season'])}:{int(row['episode'])}" if row["season"] is not None and row["episode"] is not None else "")
            if not sid_:
                return {"ok": True, "items": []}
            return _subs_for(kind, ident, sid_, str(row["filename"] or ""), int(row["size"] or 0))
        return await asyncio.to_thread(work)

    @router.get("/api/screen/subtitles-for/{kind}/{ident}")
    async def addon_subtitles_for(kind: str, ident: str, request: Request, season: int | None = None, episode: int | None = None, filename: str = ""):
        """The same list for a title being played from an add-on stream rather than from the library."""
        require_auth(request)
        if not _in_sfw():
            return {"ok": True, "items": []}
        if kind not in ("movie", "series") or not re.fullmatch(r"tt\d{5,10}", ident):
            raise HTTPException(400, "Unknown title")
        sid_ = ident if kind == "movie" else (f"{ident}:{int(season)}:{int(episode)}" if season is not None and episode is not None else "")
        if not sid_:
            return {"ok": True, "items": []}
        return await asyncio.to_thread(_subs_for, kind, ident, sid_, filename[:300], 0)

    @router.get("/api/screen/subtitle/{token}")
    async def addon_subtitle_file(token: str, request: Request):
        """One subtitle file that was listed, as text the player reads (SRT or WebVTT)."""
        require_auth(request)
        _sfw_only()
        hit = sub_tokens.get(token)
        if not hit:
            raise HTTPException(404, "That subtitle is no longer available. Open the video again.")

        def read():
            _sync_local()
            return ac.subtitle_text(hit[1])
        try:
            text = await asyncio.to_thread(read)
        except Exception as exc:
            raise HTTPException(502, "The subtitle could not be fetched.") from exc
        return Response(content=text, media_type="text/vtt; charset=utf-8", headers={"Cache-Control": "no-store"})

    @router.get("/api/screen/streaming-server")
    async def streaming_server_status(request: Request):
        """The streaming server that plays torrents: its address (the usual one until another is saved) and whether it is answering."""
        require_auth(request)
        _sfw_only()
        base = ss.configured(db)
        return {"url": base, "default": ss.DEFAULT, "saved": bool(str(db.setting(ss.SETTING) or "").strip()), "up": await asyncio.to_thread(_server_up, base, True),
                "installed": bool(await asyncio.to_thread(ss.installed_program)), "download": ss.DOWNLOAD_PAGE,
                "ready": bool(await asyncio.to_thread(_runtime.ready)), "setup": _runtime.state()}

    @router.get("/api/screen/streaming-server/setup")
    async def streaming_server_setup_state(request: Request):
        require_auth(request)
        _sfw_only()
        return {"ok": True, **_runtime.state(), "ready": bool(await asyncio.to_thread(_runtime.ready))}

    @router.post("/api/screen/streaming-server/setup")
    async def streaming_server_setup(request: Request):
        """Download and set up Stremio's streaming server (server.js and a Node.js to run it) in the background; the state is polled from the GET."""
        require_auth(request)
        _sfw_only()
        return {"ok": True, **_runtime.setup_in_background()}

    @router.post("/api/screen/streaming-server/start")
    async def streaming_server_start(request: Request):
        """Start the streaming server installed on this PC (Windows) and wait until it answers."""
        require_auth(request)
        _sfw_only()
        base = ss.configured(db)
        out = await asyncio.to_thread(ss.start, base)
        server_seen.pop(base, None)       # the next look asks again
        out.pop("program", None)          # a file path on the person's PC is not something the page needs
        return {"ok": True, **out, "download": ss.DOWNLOAD_PAGE}

    @router.post("/api/screen/streaming-server")
    async def streaming_server_save(request: Request):
        """Save the streaming server's address (empty: back to the usual one). It may only be on this PC or the person's network."""
        require_auth(request)
        _sfw_only()
        body = await request.json()
        text = str((body or {}).get("url") or "").strip()
        try:
            base = ss.clean_url(text) if text else ""
        except ValueError as exc:
            raise HTTPException(400, str(exc)) from exc
        await asyncio.to_thread(db.set_setting, ss.SETTING, base)
        shown = base or ss.DEFAULT
        return {"url": shown, "default": ss.DEFAULT, "saved": bool(base), "up": await asyncio.to_thread(_server_up, shown, True)}

    @router.post("/api/screen/addons/settings")
    async def addons_settings(request: Request):
        """The switch for add-ons on this PC or network."""
        require_auth(request)
        _sfw_only()
        body = await request.json()
        await asyncio.to_thread(db.set_setting, "addons_allow_local", "1" if (body or {}).get("allow_local") else "0")
        return await asyncio.to_thread(_addons_view)

    @router.post("/api/screen/addons")
    async def addons_add(request: Request):
        """Add a catalogue add-on by its address (a manifest link, or a stremio:// link): it must answer as an add-on with lists to browse."""
        require_auth(request)
        _sfw_only()
        body = await request.json()
        saved = _saved_addons()
        if len(saved) >= MAX_ADDONS:
            raise HTTPException(400, f"At most {MAX_ADDONS} add-ons.")

        def work():
            _sync_local()
            base = ac.base_of(str((body or {}).get("url") or ""))
            manifest = ac.parse_manifest(ac.get_json(base + "/manifest.json"))
            return base, manifest
        try:
            base, manifest = await asyncio.to_thread(work)
        except (ValueError, OSError, json.JSONDecodeError) as exc:
            raise HTTPException(400, str(exc) if isinstance(exc, ValueError) else "That address did not answer as an add-on.") from exc
        aid = _hashlib.sha1(base.encode()).hexdigest()[:10]
        if any(a["id"] == aid for a in saved):
            raise HTTPException(400, "That add-on is already added.")
        await asyncio.to_thread(db.set_setting, "catalog_addons", [*saved, {"id": aid, "url": base, "name": manifest["name"]}])
        return await asyncio.to_thread(_addons_view)

    @router.delete("/api/screen/addons/{addon_id}")
    async def addons_remove(addon_id: str, request: Request):
        """Remove an add-on. The three that come with the app can be removed too (their lists leave Discover) and added back."""
        require_auth(request)
        _sfw_only()
        if addon_id in sid.BUILTIN_IDS:
            await asyncio.to_thread(sid.set_builtin_removed, db, addon_id, True)
            return await asyncio.to_thread(_addons_view)
        saved = _saved_addons()
        await asyncio.to_thread(db.set_setting, "catalog_addons", [a for a in saved if a["id"] != addon_id])
        return await asyncio.to_thread(_addons_view)

    @router.post("/api/screen/addons/{addon_id}/restore")
    async def addons_restore(addon_id: str, request: Request):
        """Add back a built-in add-on that was removed."""
        require_auth(request)
        _sfw_only()
        if addon_id not in sid.BUILTIN_IDS:
            raise HTTPException(404, "That is not a built-in add-on")
        await asyncio.to_thread(sid.set_builtin_removed, db, addon_id, False)
        return await asyncio.to_thread(_addons_view)

    def _addon_search(kind: str, text: str, have: set[str]) -> list[dict]:
        """Titles that the person's add-ons find for what was typed (their catalogs that can be searched), after the Cinemeta results and without repeating them."""
        _sync_local()
        found: list[dict] = []
        asked = 0
        for a in _saved_addons():
            try:
                manifest = ac.parse_manifest(_addon_json(a["url"] + "/manifest.json"))
            except Exception:
                continue
            for cat in manifest.get("searches") or []:
                if cat["type"] != kind or asked >= 4:
                    continue
                asked += 1
                try:
                    got = _addon_json(f"{a['url']}/catalog/{cat['type']}/{si.quote(cat['id'], safe='')}/search={si.quote(text, safe='')}.json")
                except Exception:
                    continue
                metas = [m for m in ((got or {}).get("metas") or [])[:40] if isinstance(m, dict) and m.get("id") and m.get("name")] if isinstance(got, dict) else []
                mine = _in_library([str(m.get("imdb_id") or m.get("id")) for m in metas])
                for m in metas:
                    card = _card(m, mine)
                    if card["imdb"] and card["imdb"] not in have:
                        have.add(card["imdb"])
                        found.append(card)
        return found[:40]

    @router.get("/api/screen/discover")
    async def discover(request: Request, kind: str = Query("movie", alias="type"), genre: str = "", skip: int = 0, search: str = "", catalog: str = "popular"):
        """Several genres (comma-separated) mean titles that have all of them: the first is asked of the source, the rest are checked on the titles."""
        wanted = [g for g in dict.fromkeys(x.strip() for x in str(genre or "").split(",")) if g][:4]
        if any(g not in GENRES for g in wanted):
            raise HTTPException(400, "Unknown genre")
        out = await _discover_one(request, kind, wanted[0] if wanted else "", skip, search, catalog, wanted)
        text_q = re.sub(r"\s+", " ", str(search or "")).strip()[:80]
        if text_q and not int(skip or 0) and isinstance(out, dict) and isinstance(out.get("items"), list) and not out.get("disabled"):
            out["items"] = out["items"] + await asyncio.to_thread(_addon_search, kind, text_q, {str(i.get("imdb")) for i in out["items"]})
        if len(wanted) > 1 and isinstance(out, dict) and isinstance(out.get("items"), list):
            rest = wanted[1:]
            out["items"] = [it for it in out["items"] if not it.get("genres") or all(g in it["genres"] for g in rest)]   # a title whose list gave no genres is kept (TMDB lists are filtered at the source)
        return out

    async def _discover_one(request: Request, kind: str, genre: str, skip: int, search: str, catalog: str, wanted: list):
        """A list of movies or series to find (Popular, New, Featured from Cinemeta; Netflix, HBO Max, Disney+, Prime Video, Apple TV+ from TMDB), by genre, or a search: what you could add, with the ones you already have marked."""
        require_auth(request)
        _sfw_only()
        if kind not in ("movie", "series"):
            raise HTTPException(400, "type must be movie or series")
        if genre and genre not in GENRES:
            raise HTTPException(400, "Unknown genre")
        if catalog not in CATALOGS and catalog not in SERVICES and catalog not in ANIME_LISTS and not re.fullmatch(r"addon:[0-9a-f]{10}:(movie|series|anime):[\w.\-%]{1,80}", catalog):
            raise HTTPException(400, "Unknown list")
        text = re.sub(r"\s+", " ", str(search or "")).strip()[:80]
        skip_n = max(0, int(skip or 0))
        if catalog.startswith("addon:") and not text:
            if not await asyncio.to_thread(sid.catalogues_on, db):
                return {"ok": True, "disabled": True, "items": []}
            _, aid, atype, cid = catalog.split(":", 3)
            addon = next((a for a in _saved_addons() if a["id"] == aid), None)
            if addon is None:
                raise HTTPException(404, "That add-on is not added")

            def addon_work():
                try:
                    listed = next((l for l in ac.parse_manifest(_addon_json(addon["url"] + "/manifest.json"))["lists"] if l["type"] == atype and l["id"] == cid), None)
                    if listed is None:
                        return None
                    extras = ([f"genre={si.quote(genre, safe='')}"] if genre and listed["genre"] else []) + ([f"skip={min(skip_n, 2000)}"] if skip_n and listed["skip"] else [])
                    got = _addon_json(addon["url"] + f"/catalog/{atype}/{si.quote(cid, safe='')}" + (("/" + "&".join(extras)) if extras else "") + ".json")
                except Exception as exc:
                    db.log(f"Discover could not reach the add-on {addon['name']}: {type(exc).__name__}: {exc}"[:300], "WARN")
                    return None
                metas = [m for m in ((got or {}).get("metas") or []) if isinstance(m, dict) and m.get("id")] if isinstance(got, dict) else []
                if genre and not listed["genre"]:
                    metas = [m for m in metas if genre in (m.get("genres") or [])]
                if listed["skip"]:
                    page, more, nxt = metas, len(metas) >= 40, min(skip_n, 2000) + len(metas)
                else:
                    start = skip_n // PAGE * PAGE
                    page, more, nxt = metas[start:start + PAGE], len(metas) > start + PAGE, start + PAGE
                mine = _in_library([str(m.get("imdb_id") or m.get("id")) for m in page])
                return [{**_card(m, mine), "kind": "movie" if atype == "movie" else "tv"} for m in page], more, nxt
            made_addon = await asyncio.to_thread(addon_work)
            if made_addon is None:
                raise HTTPException(502, "The list could not be reached")
            return {"ok": True, "disabled": False, "items": made_addon[0], "more": made_addon[1], "next": made_addon[2]}
        if catalog in ANIME_LISTS and not text:
            if not await asyncio.to_thread(sid.builtin_on, db, "anime"):
                return {"ok": True, "disabled": True, "items": []}
            extras = ([f"genre={genre}"] if genre else []) + ([f"skip={min(skip_n, 2000)}"] if skip_n else [])

            def anime_work():
                try:
                    got = _catalog_get(f"/catalog/anime/{ANIME_LISTS[catalog]}" + (("/" + "&".join(extras)) if extras else "") + ".json", si.ANIME_ADDON)
                except Exception as exc:
                    db.log(f"Discover could not reach the anime list: {type(exc).__name__}: {exc}"[:300], "WARN")
                    return None
                metas = [m for m in ((got or {}).get("metas") or []) if isinstance(m, dict) and m.get("id")] if isinstance(got, dict) else []
                return [{**_card(m, {}), "kind": "movie" if catalog == "anime-movies" else "tv"} for m in metas]
            anime = await asyncio.to_thread(anime_work)
            if anime is None:
                raise HTTPException(502, "The list could not be reached")
            return {"ok": True, "disabled": False, "items": anime, "more": len(anime) >= 90, "next": min(skip_n, 2000) + len(anime)}
        if catalog in SERVICES and not text:
            if not await asyncio.to_thread(sid.builtin_on, db, "streaming"):
                return {"ok": True, "disabled": True, "items": []}

            def stream_work():
                """The service's list from the Streaming Catalogs add-on: about a hundred whole titles with IMDb numbers, so the genre and the pages are cut here."""
                try:
                    got = _catalog_get(f"/catalog/{kind}/{STREAM_LISTS[catalog]}.json", si.STREAMING_ADDON)
                except Exception as exc:
                    db.log(f"Discover could not reach the {catalog} list: {type(exc).__name__}: {exc}"[:300], "WARN")
                    return None
                metas = [m for m in ((got or {}).get("metas") or []) if isinstance(m, dict) and re.fullmatch(r"tt\d{5,10}", str(m.get("imdb_id") or m.get("id") or ""))] if isinstance(got, dict) else []
                if genre:
                    metas = [m for m in metas if genre in (m.get("genres") or [])]
                page = metas[skip_n // PAGE * PAGE:][:PAGE]
                mine = _in_library([str(m.get("imdb_id") or m.get("id")) for m in page])
                return [_card(m, mine) for m in page], len(metas) > skip_n // PAGE * PAGE + PAGE, bool(metas)
            made = await asyncio.to_thread(stream_work)
            if made is not None and (made[2] or genre):
                return {"ok": True, "disabled": False, "items": made[0], "more": made[1], "next": skip_n // PAGE * PAGE + PAGE}
            # the add-on could not be reached (or had nothing): TMDB's "where to watch" is the backup, when its key is there
            media = "tv" if kind == "series" else "movie"
            scr = await asyncio.to_thread(sid.make_screen, db, fetch)
            if not scr.tmdb:
                if made is None:
                    raise HTTPException(502, "The list could not be reached")
                return {"ok": True, "disabled": False, "needs_key": True, "items": [], "more": False}
            found_ids = [TMDB_GENRES[media].get(g) for g in (wanted or ([genre] if genre else []))]
            uniq = list(dict.fromkeys(i for i in found_ids if i))
            ids = (uniq[0] if len(uniq) == 1 else ",".join(str(i) for i in uniq)) or None   # a comma means all of them
            if genre and (not ids or None in found_ids):
                return {"ok": True, "disabled": False, "items": [], "more": False}   # TMDB has no such genre for this kind
            page = max(0, min(int(skip or 0), 40)) + 1
            region = str(db.setting("watch_region") or "US").upper()[:2]
            params = {"with_watch_providers": SERVICES[catalog], "watch_region": region, "with_watch_monetization_types": "flatrate", "sort_by": "popularity.desc", "page": page}
            if ids:
                params["with_genres"] = ids

            def tmdb_work():
                try:
                    got = scr._t(f"/discover/{media}", **params)
                except Exception as exc:
                    db.log(f"Discover could not reach TMDB: {type(exc).__name__}: {exc}"[:300], "WARN")
                    return None
                rows = [r for r in ((got or {}).get("results") or []) if isinstance(r, dict) and r.get("id")]
                mine = _in_library_tmdb(media, [int(r["id"]) for r in rows])
                return [_tmdb_card(r, media, mine) for r in rows], int((got or {}).get("total_pages") or 1)
            made = await asyncio.to_thread(tmdb_work)
            if made is None:
                raise HTTPException(502, "The list could not be reached")
            items, pages = made
            return {"ok": True, "disabled": False, "items": items, "more": page < min(pages, 41), "next": page}
        if not await asyncio.to_thread(sid.builtin_on, db, "cinemeta"):
            return {"ok": True, "disabled": True, "items": []}
        parts = []
        if genre:
            parts.append(f"genre={genre}")
        if text:
            parts.append("search=" + si.quote(text, safe=""))
        skip = max(0, min(int(skip or 0), 950)) // 50 * 50
        if skip:
            parts.append(f"skip={skip}")
        path = f"/catalog/{kind}/{'top' if text else CATALOGS.get(catalog, 'top')}" + (("/" + "&".join(parts)) if parts else "") + ".json"

        def work():
            try:
                got = _catalog_get(path)
            except Exception as exc:
                db.log(f"Discover could not reach the catalogue: {type(exc).__name__}: {exc}"[:300], "WARN")
                return None
            metas = [m for m in ((got or {}).get("metas") or []) if isinstance(m, dict)] if isinstance(got, dict) else []
            mine = _in_library([str(m.get("imdb_id") or m.get("id") or "") for m in metas])
            return [_card(m, mine) for m in metas]
        items = await asyncio.to_thread(work)
        if items is None:
            raise HTTPException(502, "The catalogue could not be reached")
        return {"ok": True, "disabled": False, "items": items, "more": len(items) >= 50, "next": skip + 50}

    # Where each service's own search page is: "Open on Netflix" lands on Netflix's search for the title. Fixed addresses; only the title is added, encoded.
    PROVIDER_SEARCH = (
        ("netflix", "https://www.netflix.com/search?q={q}"), ("disney", "https://www.disneyplus.com/search/{q}"), ("hotstar", "https://www.hotstar.com/in/search?q={q}"),
        ("prime video", "https://www.primevideo.com/search/ref=atv_nb_sr?phrase={q}"), ("amazon", "https://www.primevideo.com/search/ref=atv_nb_sr?phrase={q}"),
        ("apple tv", "https://tv.apple.com/search?term={q}"), ("hbo max", "https://www.max.com/search?q={q}"), ("max", "https://www.max.com/search?q={q}"),
        ("hulu", "https://www.hulu.com/search?q={q}"), ("paramount", "https://www.paramountplus.com/search/?q={q}"), ("peacock", "https://www.peacocktv.com/search?q={q}"),
        ("youtube", "https://www.youtube.com/results?search_query={q}"), ("google play", "https://play.google.com/store/search?q={q}&c=movies"),
        ("crunchyroll", "https://www.crunchyroll.com/search?q={q}"), ("tubi", "https://tubitv.com/search/{q}"), ("pluto", "https://pluto.tv/search/details?q={q}"),
        ("fandango", "https://www.vudu.com/content/movies/search?searchString={q}"), ("vudu", "https://www.vudu.com/content/movies/search?searchString={q}"),
        ("zee5", "https://www.zee5.com/search?q={q}"), ("sonyliv", "https://www.sonyliv.com/search?q={q}"), ("mubi", "https://mubi.com/en/search?query={q}"),
    )

    def _provider_open(name: str, title: str) -> str:
        low = name.lower()
        for key, url in PROVIDER_SEARCH:
            if key in low:
                return url.replace("{q}", si.quote(title, safe=""))
        return ""

    WATCH_GROUPS = (("flatrate", "Stream"), ("free", "Free"), ("ads", "Free with ads"), ("rent", "Rent"), ("buy", "Buy"))

    @router.get("/api/screen/where/{kind}/{ident}")
    async def where_to_watch(kind: str, ident: str, request: Request, region: str = "US", title: str = ""):
        """Where a title can be watched legitimately: the services that offer it in a country (TMDB's "where to watch" data, which comes from JustWatch), and the address of TMDB's page about it.
        Nothing is played from here: the person opens the service. A title the library already has is not special: this is for the ones it has not."""
        require_auth(request)
        if kind not in ("movie", "series") or not re.fullmatch(r"tt\d{5,10}|tmdb-\d{1,9}", ident) or not re.fullmatch(r"[A-Za-z]{2}", region):
            raise HTTPException(400, "Unknown title")
        region = region.upper()
        media = "tv" if kind == "series" else "movie"
        title = re.sub(r"\s+", " ", str(title or "")).strip()[:120]

        def work():
            scr = sid.make_screen(db, fetch)
            if not scr.tmdb:
                return {"ok": True, "needs_key": True}
            if ident.startswith("tmdb-"):
                tid = int(ident[5:])
            else:
                found = [r for r in scr.find_imdb(ident) if r["kind"] == media]
                if not found:
                    return {"ok": True, "region": region, "groups": [], "link": ""}
                tid = int(found[0]["tmdb_id"])
            row = ((scr._t(f"/{media}/{tid}/watch/providers") or {}).get("results") or {}).get(region) or {}
            groups = []
            by_key = {key: [p for p in (row.get(key) or []) if isinstance(p, dict) and p.get("provider_name")] for key, _ in WATCH_GROUPS}
            names = lambda key: {str(p["provider_name"]).strip().lower() for p in by_key[key]}
            both = names("rent") & names("buy")   # a service that both rents and sells it is listed once, under "Rent or buy", not in two rows
            def chip(p):
                return {"name": str(p["provider_name"])[:40], "logo": si.image_url(p.get("logo_path") or "", "w92"), "open": _provider_open(str(p["provider_name"]), title) if title else ""}
            def add(key, label, rows):
                seen, out = set(), []
                for p in rows:                    # one chip per service in a row (TMDB lists some services under two entries of the same name)
                    low = str(p["provider_name"]).strip().lower()
                    if low not in seen:
                        seen.add(low); out.append(chip(p))
                if out:
                    groups.append({"key": key, "label": label, "providers": out[:12]})
            for key, label in WATCH_GROUPS:
                if key == "rent":
                    add("rentbuy", "Rent or buy", [p for p in by_key["rent"] if str(p["provider_name"]).strip().lower() in both])
                if key in ("rent", "buy"):
                    add(key, label, [p for p in by_key[key] if str(p["provider_name"]).strip().lower() not in both])
                else:
                    add(key, label, by_key[key])
            link = str(row.get("link") or "")
            if not link.startswith("https://www.themoviedb.org/"):
                link = f"https://www.themoviedb.org/{media}/{tid}/watch?locale={region}"
            return {"ok": True, "region": region, "groups": groups, "link": link}
        try:
            return await asyncio.to_thread(work)
        except Exception as exc:        # TMDB unreachable (some networks block it): the page shows no services instead of a 500 error
            db.log(f"Where-to-watch lookup failed: {type(exc).__name__}: {exc}"[:300], "WARN")
            return {"ok": True, "region": region, "groups": [], "link": "", "unreachable": True}

    def _episodes(meta: dict) -> list[dict]:
        """The seasons of a show as its catalogue lists them: each with its episodes (number, name, story, date, picture). Specials are season 0."""
        seasons: dict[int, list] = {}
        for v in (meta.get("videos") or [])[:3000]:
            if not isinstance(v, dict) or not isinstance(v.get("season"), int) or not isinstance(v.get("episode") or v.get("number"), int):
                continue
            thumb = str(v.get("thumbnail") or "")
            seasons.setdefault(v["season"], []).append({"episode": int(v.get("episode") or v.get("number")), "name": str(v.get("title") or v.get("name") or "")[:160], "overview": str(v.get("overview") or v.get("description") or "")[:1200],
                                                          "released": str(v.get("released") or "")[:10], "thumb": thumb if thumb.startswith("https://") else "",
                                                          **({"ws": v["imdbSeason"], "we": v["imdbEpisode"]} if isinstance(v.get("imdbSeason"), int) and isinstance(v.get("imdbEpisode"), int) else {})})
        return [{"season": k, "episodes": sorted(rows, key=lambda e: e["episode"])} for k, rows in sorted(seasons.items())]

    @router.get("/api/screen/discover/{kind}/{imdb}")
    async def discover_one(kind: str, imdb: str, request: Request):
        """One title from Cinemeta in full (story, cast, genres, rating, trailer), and whether the library has it."""
        require_auth(request)
        _sfw_only()
        if kind not in ("movie", "series") or not re.fullmatch(r"tt\d{5,10}|tmdb-\d{1,9}|kitsu:\d{1,9}", imdb):
            raise HTTPException(400, "Unknown title")
        if imdb.startswith("kitsu:"):
            # An anime from the anime lists: Kitsu's own catalogue knows its story and its episodes.
            if not await asyncio.to_thread(sid.builtin_on, db, "anime"):
                raise HTTPException(409, "Cinemeta is switched off in Settings, Metadata")

            def kitsu_work():
                for t in dict.fromkeys((kind, "series", "movie")):
                    try:
                        got = _catalog_get(f"/meta/{t}/{imdb}.json", si.KITSU_ADDON)
                    except Exception as exc:
                        db.log(f"Discover could not reach the anime catalogue: {type(exc).__name__}: {exc}"[:300], "WARN")
                        return None
                    meta = (got or {}).get("meta") if isinstance(got, dict) else None
                    if isinstance(meta, dict) and meta.get("name"):
                        card = _card({**meta, "type": "series" if t == "series" else "movie"}, {})
                        card["imdb"] = imdb
                        # Streams are asked for by IMDb number; the anime catalogue gives it, and the season and episode numbers IMDb uses.
                        card["watch"] = str(meta.get("imdb_id") or "") if re.fullmatch(r"tt\d{5,10}", str(meta.get("imdb_id") or "")) else ""
                        card.update({"runtime": str(meta.get("runtime") or ""), "cast": [], "director": [], "trailer": "", "library": None,
                                     "seasons": len({v.get("season") for v in (meta.get("videos") or []) if isinstance(v, dict) and (v.get("season") or 0) > 0}) if t == "series" else 0,
                                     "episodes": _episodes(meta) if t == "series" else [], "logo": meta.get("logo") if isinstance(meta.get("logo"), str) and str(meta.get("logo")).startswith("https://") else ""})
                        return card
                return {}
            card = await asyncio.to_thread(kitsu_work)
            if card is None:
                raise HTTPException(502, "The anime catalogue could not be reached")
            if not card:
                raise HTTPException(404, "That title is not in the catalogue")
            return card
        if imdb.startswith("tmdb-"):
            # A title from a streaming list: TMDB knows it by its own number; its IMDb number (for the full details) comes from TMDB too.
            media = "tv" if kind == "series" else "movie"
            tid = int(imdb[5:])

            def resolve():
                scr = sid.make_screen(db, fetch)
                if not scr.tmdb:
                    return None, {}
                ext = scr._t(f"/{media}/{tid}/external_ids")
                return str(ext.get("imdb_id") or ""), scr._t(f"/{media}/{tid}")
            found, basic = await asyncio.to_thread(resolve)
            if found is None:
                raise HTTPException(409, "Add a TMDB key in Settings, Metadata")
            if not re.fullmatch(r"tt\d{5,10}", found or ""):
                mine = await asyncio.to_thread(_in_library_tmdb, media, [tid])
                card = _tmdb_card({**basic, "id": tid}, media, mine)
                card.update({"genres": [g.get("name") for g in (basic.get("genres") or []) if isinstance(g, dict) and g.get("name")][:4], "runtime": f"{basic.get('runtime')} min" if basic.get("runtime") else "",
                             "cast": [], "director": [], "trailer": "", "seasons": int(basic.get("number_of_seasons") or 0)})
                return card
            imdb = found
        if not await asyncio.to_thread(sid.builtin_on, db, "cinemeta"):
            raise HTTPException(409, "Cinemeta is switched off in Settings, Metadata")

        def work():
            got = _catalog_get(f"/meta/{kind}/{imdb}.json")
            meta = (got or {}).get("meta") if isinstance(got, dict) else None
            if not isinstance(meta, dict):
                return None
            card = _card(meta, _in_library([imdb]))
            trailers = [t.get("source") for t in (meta.get("trailers") or []) if isinstance(t, dict) and re.fullmatch(r"[\w-]{6,16}", str(t.get("source") or ""))]
            card.update({"runtime": str(meta.get("runtime") or ""), "cast": [c for c in (meta.get("cast") or []) if isinstance(c, str)][:12],
                         "director": [c for c in (meta.get("director") or []) if isinstance(c, str)][:3], "trailer": trailers[0] if trailers else "",
                         "seasons": len({v.get("season") for v in (meta.get("videos") or []) if isinstance(v, dict) and (v.get("season") or 0) > 0}) if kind == "series" else 0,
                         "episodes": _episodes(meta) if kind == "series" else [], "logo": meta.get("logo") if isinstance(meta.get("logo"), str) and str(meta.get("logo")).startswith("https://") else ""})
            return card
        card = await asyncio.to_thread(work)
        if card is None:
            raise HTTPException(404, "That title is not in the catalogue")
        return card

    # What was watched through an add-on (no library file, so no watch_history row): kept as a short list in the settings, newest first.
    ADDON_HISTORY_KEY, ADDON_HISTORY_MAX = "screen_addon_history", 24

    def _addon_history() -> list[dict]:
        raw = db.setting(ADDON_HISTORY_KEY)
        out = []
        for e in raw if isinstance(raw, list) else []:
            if isinstance(e, dict) and e.get("kind") in ("movie", "series") and re.fullmatch(r"tt\d{5,10}", str(e.get("ident") or "")):
                out.append(e)
        return out

    def _same_addon_title(e: dict, kind: str, ident: str, season, episode) -> bool:
        return e.get("kind") == kind and e.get("ident") == ident and e.get("season") == season and e.get("episode") == episode

    def _release_title(name: str) -> str:
        """A readable guess at a title from a stream's release file name ("Some.Film.2019.1080p.WEBRip.x264-GRP.mkv" -> "Some Film"), for a saved title that was never given its own name."""
        base = re.sub(r"\.(mkv|mp4|avi|mov|m4v|webm|ts|wmv|flv)$", "", str(name or "").strip(), flags=re.I)
        base = re.split(r"[.\s_\-\[(]+(?:(?:19|20)\d\d|\d{3,4}p|s\d{1,2}e\d{1,3}|\d{1,2}x\d{2}|web[-.]?(?:rip|dl)|bluray|brrip|hdtv|dvdrip|hdrip|x26[45]|h\.?26[45]|hevc|remux)\b", base, maxsplit=1, flags=re.I)[0]
        return re.sub(r"[._]+", " ", base).strip(" -") or ""

    @router.post("/api/screen/addon-progress")
    async def addon_progress(request: Request):
        """Remember where a title played from an add-on stopped, so Home can offer to continue it. A finished title is dropped from the list."""
        require_auth(request)
        _sfw_only()
        try:
            body = await request.json()
            kind, ident = str(body.get("kind")), str(body.get("ident"))
            position, duration = max(0.0, float(body.get("position") or 0)), max(0.0, float(body.get("duration") or 0))
            season = int(body["season"]) if body.get("season") not in (None, "") else None
            episode = int(body["episode"]) if body.get("episode") not in (None, "") else None
        except Exception:
            raise HTTPException(400, "kind, ident, position and duration are required")
        if kind not in ("movie", "series") or not re.fullmatch(r"tt\d{5,10}", ident) or not duration:
            raise HTTPException(400, "kind must be movie or series, ident an IMDb id, and duration above zero")
        name = str(body.get("name") or "")[:200]
        title = str(body.get("title") or "").strip()[:200]                      # the title's own name and picture (the stream's name is a release file name)
        poster = str(body.get("poster") or "").strip()[:500]
        poster = poster if poster.startswith("https://") else ""
        src = str(body.get("src") or "").rsplit("/", 1)[-1]

        def torrent_of_src():
            """The torrent that is playing (its hash, file and trackers), so that Continue can start the same one again without listing the streams; None for any other stream."""
            hit = stream_tokens.get(src)
            if not hit:
                return None
            try:
                h, idx, trackers = ss.parse_torrent_url(ss.configured(db), hit[1])
            except ValueError:
                return None
            return {"hash": h, "idx": idx, "trackers": trackers} if h else None

        def save():
            from .. import config
            now_stream = torrent_of_src()
            with db.lock:
                before = next((e for e in _addon_history() if _same_addon_title(e, kind, ident, season, episode)), None)
                rest = [e for e in _addon_history() if not _same_addon_title(e, kind, ident, season, episode)]
                finished = position >= duration * 0.95
                if not finished and position >= 5:
                    entry = {"kind": kind, "ident": ident, "season": season, "episode": episode, "name": name, "position": round(position, 1),
                             "duration": round(duration, 1), "at": config.now_iso()}
                    for key, value in (("title", title or (before or {}).get("title")), ("poster", poster or (before or {}).get("poster"))):   # a save without them (an older page) keeps the ones already known
                        if value:
                            entry[key] = value
                    keep = now_stream or (before or {}).get("stream")          # a save without the stream (an older page) keeps the one already known
                    if keep:
                        entry["stream"] = keep
                    rest.insert(0, entry)
                db.set_setting(ADDON_HISTORY_KEY, rest[:ADDON_HISTORY_MAX])
            return not finished
        return {"ok": True, "kept": await asyncio.to_thread(save)}

    @router.post("/api/screen/stream-resume")
    async def stream_resume(request: Request):
        """Continue a title that was played from an add-on: starts the same torrent again (it was remembered with the position) and answers the address to play, without listing the
        streams. 404 when nothing is remembered to resume, 409 when the streaming server is not running (the page then opens the title's own page instead)."""
        require_auth(request)
        _sfw_only()
        body = await request.json()
        body = body if isinstance(body, dict) else {}
        kind, ident = str(body.get("kind") or ""), str(body.get("ident") or "")
        try:
            season = int(body["season"]) if body.get("season") not in (None, "") else None
            episode = int(body["episode"]) if body.get("episode") not in (None, "") else None
        except (TypeError, ValueError):
            raise HTTPException(400, "Invalid season or episode")
        if kind not in ("movie", "series") or not re.fullmatch(r"tt\d{5,10}", ident):
            raise HTTPException(400, "Unknown title")

        def work():
            hit = next((e for e in _addon_history() if _same_addon_title(e, kind, ident, season, episode)), None)
            st = (hit or {}).get("stream")
            if not hit or not isinstance(st, dict) or not st.get("hash"):
                raise HTTPException(404, "Nothing is remembered to resume. Open the title's page and pick a stream.")
            server = ss.configured(db)
            if not _server_up(server, True):
                raise HTTPException(409, "Stremio's streaming server is not running.")
            try:
                url = ss.torrent_url(server, st["hash"], st.get("idx"), [t for t in st.get("trackers") or [] if isinstance(t, str)])
            except ValueError:
                raise HTTPException(404, "Nothing is remembered to resume.")
            return {"play": f"/api/screen/stream/{_stream_token(url)}", "name": str(hit.get("name") or ""), "title": str(hit.get("title") or ""), "poster": str(hit.get("poster") or ""), "position": float(hit.get("position") or 0)}
        return await asyncio.to_thread(work)

    @router.get("/api/screen/addon-progress")
    async def addon_progress_one(request: Request, kind: str, ident: str, season: int | None = None, episode: int | None = None):
        """Where this title stopped last time (0 when it did not, or it was nearly done)."""
        require_auth(request)
        _sfw_only()
        hit = next((e for e in await asyncio.to_thread(_addon_history) if _same_addon_title(e, kind, ident, season, episode)), None)
        return {"position": float(hit["position"]) if hit else 0.0}

    @router.get("/api/screen/skip-times/{cid}/{mid}")
    async def skip_times_for_video(cid: str, mid: int, request: Request):
        """Where the intro, recap and credits are in a library video that is matched to a title (empty when it is not, or nobody has submitted times)."""
        require_auth(request)
        _sfw_only()
        from ..engines import skip_times as st

        def work():
            with db.reading() as c:
                r = c.execute(
                    "SELECT t.kind,t.imdb_id,t.tmdb_id,s.season,s.episode FROM media m JOIN media_screen s ON s.media_id=m.id AND s.state='MATCHED' JOIN screen_titles t ON t.id=s.title_id "
                    "WHERE m.source_channel=? AND m.source_message_id=?", (str(cid), int(mid))).fetchone()
            if not r:
                return []
            ident = r["imdb_id"] or (f"tmdb:{r['tmdb_id']}" if r["tmdb_id"] else "")
            return st.lookup(ident, "series" if r["kind"] == "tv" else "movie", r["season"], r["episode"])
        return {"segments": await asyncio.to_thread(work)}

    @router.get("/api/screen/addon-skip-times")
    async def skip_times_for_addon(request: Request, kind: str, ident: str, season: int | None = None, episode: int | None = None):
        """The same for a stream from an add-on (a title's own page): the title is named by its IMDb or Kitsu number."""
        require_auth(request)
        _sfw_only()
        from ..engines import skip_times as st
        if kind not in ("movie", "series") or not st.IDENT.match(ident):
            raise HTTPException(400, "Invalid title")
        return {"segments": await asyncio.to_thread(st.lookup, ident, kind, season, episode)}

    def _wide_picture(kind: str, ident: str, down: list) -> str:
        """The wide backdrop of an add-on title that is not in the library, from the open catalogue (kept ten minutes by the catalogue's own cache); '' when it cannot be had."""
        if down:                                  # the catalogue did not answer a moment ago: the rest of this list does not wait for it again
            return ""
        try:
            got = _catalog_get(f"/meta/{kind}/{ident}.json")
            meta = (got or {}).get("meta") if isinstance(got, dict) else None
            bg = str((meta or {}).get("background") or "")
            return bg if bg.startswith("https://") else ""
        except Exception:
            down.append(True)
            return ""

    @router.get("/api/screen/home")
    async def screen_home(request: Request):
        """What the Home page shows from your own library: videos to carry on with, episodes airing this week, what was added last, and a few titles for the billboard."""
        require_auth(request)
        await asyncio.to_thread(wake_identify)

        def read():
            out: dict = {}
            with db.reading() as c:
                rows = c.execute(
                    "SELECT wh.last_played_at AS at,wh.position,wh.duration,m.source_channel AS cid,m.source_message_id AS mid,m.title AS media_title,s.season,s.episode,t.kind,t.title AS ttitle,t.poster,t.backdrop,t.year,e.name AS ename,e.still "
                    "FROM watch_history wh JOIN media m ON m.id=wh.media_id LEFT JOIN media_screen s ON s.media_id=m.id AND s.state='MATCHED' LEFT JOIN screen_titles t ON t.id=s.title_id "
                    "LEFT JOIN screen_episodes e ON e.title_id=s.title_id AND e.season=s.season AND e.episode=s.episode "
                    "WHERE wh.completed=0 AND wh.position>=20 AND wh.duration>0 AND wh.position<wh.duration*0.95 ORDER BY wh.last_played_at DESC LIMIT 12").fetchall()
                out["continue"] = [{
                    "cid": r["cid"], "mid": r["mid"], "title": r["ttitle"] or r["media_title"] or "Video",
                    "sub": (f"S{r['season']} · E{r['episode']}" + (f" · {r['ename']}" if r["ename"] else "")) if r["kind"] == "tv" and r["season"] is not None and r["episode"] is not None else (str(r["year"]) if r["year"] else ""),
                    # Continue watching shows wide pictures: the episode's still, else the title's backdrop, else the video's own snapshot (never the tall poster, which a wide card crops to a strip)
                    "image": si.image_url(r["still"] or "", "w500") or si.image_url(r["backdrop"] or "", "w780") or f"/api/thumb/{r['cid']}/{r['mid']}",
                    "pct": round(100 * r["position"] / r["duration"]), "left": max(1, round((r["duration"] - r["position"]) / 60)), "at": r["at"] or ""} for r in rows]
                catalogue_down: list = []
                for e in _addon_history():
                    t = c.execute("SELECT title,poster,backdrop,year FROM screen_titles WHERE imdb_id=? ORDER BY id LIMIT 1", (e["ident"],)).fetchone()
                    ep = c.execute("SELECT e.name,e.still FROM screen_episodes e JOIN screen_titles t ON t.id=e.title_id WHERE t.imdb_id=? AND e.season=? AND e.episode=?", (e["ident"], e.get("season"), e.get("episode"))).fetchone() if e.get("season") is not None else None
                    seasoned = e.get("season") is not None and e.get("episode") is not None
                    out["continue"].append({
                        "cid": "", "mid": 0, "addon": {"kind": e["kind"], "ident": e["ident"], "season": e.get("season"), "episode": e.get("episode")}, "resume": bool(e.get("stream")),
                        "title": (t["title"] if t else "") or e.get("title") or _release_title(e.get("name") or "") or "Video",
                        "sub": (f"S{e['season']} · E{e['episode']}" + (f" · {ep['name']}" if ep and ep["name"] else "")) if seasoned else (str(t["year"]) if t and t["year"] else ""),
                        "image": (si.image_url((ep["still"] if ep and ep["still"] else ""), "w500") or si.image_url((t["backdrop"] if t else "") or "", "w780")
                                  or _wide_picture(e["kind"], e["ident"], catalogue_down) or si.image_url((t["poster"] if t else "") or e.get("poster") or "", "w500")),
                        "pct": round(100 * float(e["position"]) / float(e["duration"])), "left": max(1, round((float(e["duration"]) - float(e["position"])) / 60)), "at": str(e.get("at") or "")})
                out["continue"] = sorted(out["continue"], key=lambda r: r["at"], reverse=True)[:12]
                rows = c.execute(
                    "SELECT t.id,t.title,t.poster,e.season,e.episode,e.name,e.air_date FROM screen_episodes e JOIN screen_titles t ON t.id=e.title_id AND t.kind='tv' "
                    "WHERE e.air_date>=date('now') AND e.air_date<=date('now','+7 day') AND e.title_id IN (SELECT s.title_id FROM media_screen s JOIN media m ON m.id=s.media_id WHERE s.state='MATCHED') "
                    "ORDER BY e.air_date,t.title LIMIT 24").fetchall()
                out["airing"] = [{"id": r["id"], "title": r["title"], "poster": si.image_url(r["poster"], "w342"), "season": r["season"], "episode": r["episode"], "name": r["name"], "date": r["air_date"]} for r in rows]
                rows = c.execute(
                    "SELECT t.id,t.kind,t.title,t.year,t.poster,t.backdrop,t.overview,t.genres,t.rating,t.imdb_id,t.tmdb_id,MAX(m.created_at) AS added FROM media_screen s JOIN media m ON m.id=s.media_id "
                    "JOIN screen_titles t ON t.id=s.title_id WHERE s.state='MATCHED' GROUP BY t.id ORDER BY added DESC LIMIT 18").fetchall()
            out["recent"] = [{"id": r["id"], "kind": r["kind"], "title": r["title"], "year": r["year"], "poster": si.image_url(r["poster"], "w342"),
                              # what the expanding card needs (the same fields as a catalogue card); "imdb" is the title's IMDb id, or its TMDB one when it has none
                              "imdb": r["imdb_id"] if re.fullmatch(r"tt\d{5,10}", r["imdb_id"] or "") else f"tmdb-{r['tmdb_id']}", "background": si.image_url(r["backdrop"], "w780"),
                              "overview": (r["overview"] or "")[:320], "genres": _genre_names(r["genres"])} for r in rows]
            out["billboard"] = [{"id": r["id"], "kind": r["kind"], "title": r["title"], "year": r["year"], "overview": (r["overview"] or "")[:320], "backdrop": si.image_url(r["backdrop"], "w1280"),
                                 "poster": si.image_url(r["poster"], "w500"), "genres": json.loads(r["genres"] or "[]")[:3], "rating": r["rating"]} for r in rows if r["backdrop"]][:5]
            return out
        return await asyncio.to_thread(read)

    @router.get("/api/screen/calendar.ics")
    async def screen_calendar(request: Request, days: int = 90):
        """Episodes of the shows in your library that air in the next `days` days, as an iCalendar file (all-day events) that any calendar app can import."""
        require_auth(request)
        days = max(1, min(int(days), 365))

        def read():
            with db.reading() as c:
                return c.execute(
                    "SELECT t.id,t.title,e.season,e.episode,e.name,e.air_date FROM screen_episodes e JOIN screen_titles t ON t.id=e.title_id AND t.kind='tv' "
                    "WHERE e.air_date>=date('now') AND e.air_date<=date('now',?) AND e.title_id IN (SELECT s.title_id FROM media_screen s JOIN media m ON m.id=s.media_id WHERE s.state='MATCHED') "
                    "ORDER BY e.air_date,t.title LIMIT 2000", (f"+{days} day",)).fetchall()
        rows = await asyncio.to_thread(read)
        body = ics_calendar([{"uid": f"ep-{r['id']}-{r['season']}-{r['episode']}@archive-x", "date": r["air_date"], "title": f"{r['title']} S{r['season']}E{r['episode']}", "note": r["name"] or ""} for r in rows])
        return Response(body, media_type="text/calendar; charset=utf-8", headers={"Content-Disposition": 'attachment; filename="archive-x-airing.ics"'})

    @router.get("/api/screen/of-media")
    async def titles_of_media(request: Request, ids: str = ""):
        """The movies and shows that a set of videos belong to (for a cast member's or a studio's page): one entry for each title, never one for each
        episode or copy, and the videos that have no title yet (`loose`). Only the mode's videos count (`media` is the mode's view here): an id
        of the other mode is never named, it comes back in `loose` like any unknown id."""
        require_auth(request)
        media_ids = list(dict.fromkeys(int(x) for x in ids.split(",") if x.strip().isdigit()))[:5000]
        if not media_ids:
            return {"titles": [], "loose": []}

        def read():
            out: dict[int, dict] = {}
            matched: set[int] = set()
            with db.reading() as c:
                for i in range(0, len(media_ids), 400):
                    part = media_ids[i:i + 400]
                    rows = c.execute(
                        f"SELECT s.media_id,t.id,t.kind,t.title,t.year,t.poster FROM media_screen s JOIN media m ON m.id=s.media_id JOIN screen_titles t ON t.id=s.title_id "
                        f"WHERE s.state='MATCHED' AND s.media_id IN ({','.join('?' for _ in part)})", part).fetchall()
                    for r in rows:
                        matched.add(int(r["media_id"]))
                        e = out.setdefault(int(r["id"]), {"id": int(r["id"]), "kind": r["kind"], "title": r["title"], "year": r["year"], "poster": si.image_url(r["poster"], "w342"), "videos": 0})
                        e["videos"] += 1
            titles = sorted(out.values(), key=lambda e: str(e["title"]).lower())
            return {"titles": titles, "loose": [m for m in media_ids if m not in matched]}
        return await asyncio.to_thread(read)

    @router.get("/api/screen/series")
    async def series_list(request: Request):
        """The TV shows that have episodes in the library (in the current mode), with a poster and how many episodes are here."""
        require_auth(request)
        await asyncio.to_thread(wake_identify)

        def read():
            with db.reading() as c:
                rows = c.execute(
                    "SELECT t.id,t.title,t.year,t.poster,t.overview,t.genres,COUNT(*) AS episodes,COUNT(DISTINCT s.season) AS seasons "
                    "FROM media_screen s JOIN media m ON m.id=s.media_id JOIN screen_titles t ON t.id=s.title_id "
                    "WHERE t.kind='tv' AND s.state='MATCHED' GROUP BY t.id ORDER BY LOWER(t.title)").fetchall()
                files = c.execute("SELECT s.title_id AS tid, m.filename, m.height FROM media_screen s JOIN media m ON m.id=s.media_id JOIN screen_titles t ON t.id=s.title_id WHERE t.kind='tv' AND s.state='MATCHED'").fetchall()
            quality: dict[int, list] = {}
            for f in files:
                quality.setdefault(f["tid"], []).append(si.quality_of(f["filename"] or "", f["height"] or 0))
            return [{"id": r["id"], "title": r["title"], "year": r["year"], "poster": si.image_url(r["poster"], "w342"), "overview": r["overview"],
                     "genres": json.loads(r["genres"] or "[]"), "episodes": r["episodes"], "seasons": r["seasons"], **si.facets_of(quality.get(r["id"], []))} for r in rows]
        return {"items": await asyncio.to_thread(read)}

    @router.get("/api/screen/series/{title_id}")
    async def series_detail(title_id: int, request: Request):
        """One show: its details and, season by season, the episodes that are in the library, in order."""
        require_auth(request)

        def read():
            with db.reading() as c:
                t = c.execute("SELECT * FROM screen_titles WHERE id=? AND kind='tv'", (int(title_id),)).fetchone()
                if not t:
                    return None
                eps = c.execute(
                    "SELECT s.season,s.episode,m.id AS media_id,m.source_channel,m.source_message_id,m.duration,m.title AS media_title,e.name,e.overview,e.air_date,e.still,e.runtime "
                    "FROM media_screen s JOIN media m ON m.id=s.media_id LEFT JOIN screen_episodes e ON e.title_id=s.title_id AND e.season=s.season AND e.episode=s.episode "
                    "WHERE s.title_id=? AND s.state='MATCHED' ORDER BY s.season,s.episode,m.id", (int(title_id),)).fetchall()
            if not eps and not t:
                return None
            known = {x["season"]: x for x in json.loads(t["seasons"] or "[]")}
            seasons: dict = {}
            for e in eps:
                key = e["season"] if e["season"] is not None else 0
                seasons.setdefault(key, []).append({
                    "episode": e["episode"], "name": e["name"] or e["media_title"], "overview": e["overview"] or "", "air_date": e["air_date"] or "", "still": si.image_url(e["still"] or "", "w300"),
                    "runtime": e["runtime"] or 0, "duration": e["duration"] or 0, "cid": e["source_channel"], "mid": e["source_message_id"]})
            for k, info in known.items():       # a season of the show with nothing of it here still appears, as all missing
                if k and k not in seasons and (info.get("episodes") or 0) > 0:
                    seasons[k] = []
            return {"id": t["id"], "imdb": t["imdb_id"] or "", "title": t["title"], "year": t["year"], "overview": t["overview"], "tagline": t["tagline"], "poster": si.image_url(t["poster"], "w500"),
                    "backdrop": si.image_url(t["backdrop"], "w780"), "genres": json.loads(t["genres"] or "[]"), "companies": json.loads(t["companies"] or "[]"),
                    "cast": [{"name": p["name"], "character": p.get("character", ""), "profile": si.image_url(p.get("profile", ""), "w185")} for p in json.loads(t["cast_json"] or "[]")][:12],
                    "rating": t["rating"], "status": t["status"],
                    "seasons": [{"season": k, "name": (known.get(k) or {}).get("name") or (f"Season {k}" if k else "Specials"), "total": (known.get(k) or {}).get("episodes") or 0, "episodes": v,
                                 "missing": si.missing_episodes((known.get(k) or {}).get("episodes") or 0, [e["episode"] for e in v if e["episode"] is not None]) if k else []} for k, v in sorted(seasons.items())]}
        out = await asyncio.to_thread(read)
        if out is None:
            raise HTTPException(404, "No such show")
        return out


    def _versions(rows) -> list[dict]:
        """The copies of one movie, best first. A cinema recording (CAM, telesync) is never one of them: it is not shown, listed or played."""
        copies = []
        for r in rows:
            q = si.quality_of(r["filename"] or "", r["height"] or 0)
            copies.append({"cid": r["source_channel"], "mid": r["source_message_id"], "media_id": r["media_id"], "filename": r["filename"] or "", "resolution": q["resolution"], "height": q["height"],
                           "source": q["source"], "cam": q["cam"], "codec": r["codec"] or "", "size": r["size"] or 0, "duration": r["duration"] or 0, "hdr": q["hdr"], "languages": q["languages"]})
        copies.sort(key=lambda v: si.version_sort_key(v))
        return [v for v in copies if not v["cam"]]

    @router.get("/api/screen/movies")
    async def movies_list(request: Request):
        """The movies in the library: one entry for each, with how many copies there are and the best one's picture size."""
        require_auth(request)
        await asyncio.to_thread(wake_identify)

        def read():
            with db.reading() as c:
                rows = c.execute(
                    "SELECT t.id AS title_id,t.title,t.year,t.poster,t.overview,t.genres,t.rating,t.release_date,m.id AS media_id,m.source_channel,m.source_message_id,m.filename,m.height,m.size,m.duration,m.codec "
                    "FROM media_screen s JOIN media m ON m.id=s.media_id JOIN screen_titles t ON t.id=s.title_id WHERE t.kind='movie' AND s.state='MATCHED' ORDER BY t.id, m.id").fetchall()
            groups: dict[int, list] = {}
            for r in rows:
                groups.setdefault(r["title_id"], []).append(r)
            out = []
            for tid, rs in groups.items():
                v = _versions(rs)
                if not v:
                    continue                                       # all there is is a cinema recording: the title is not listed
                first = rs[0]
                out.append({"id": tid, "title": first["title"], "year": first["year"], "poster": si.image_url(first["poster"], "w342"), "overview": first["overview"], "genres": json.loads(first["genres"] or "[]"),
                            "rating": first["rating"] or 0, "release_date": first["release_date"] or "", "added": max(r["media_id"] for r in rs), "versions": len(v), "best": v[0]["resolution"] if v else "",
                            "cam_only": False, **si.facets_of({"height": x["height"], "source": x["source"], "hdr": x["hdr"], "languages": x["languages"]} for x in v)})
            return sorted(out, key=lambda m: m["title"].lower())
        return {"items": await asyncio.to_thread(read)}

    @router.get("/api/screen/movies/{title_id}")
    async def movie_detail(title_id: int, request: Request):
        """One movie: its story, cast and every copy of it (best first), each one playable."""
        require_auth(request)

        def read():
            with db.reading() as c:
                t = c.execute("SELECT * FROM screen_titles WHERE id=? AND kind='movie'", (int(title_id),)).fetchone()
                if not t:
                    return None
                rows = c.execute(
                    "SELECT m.id AS media_id,m.source_channel,m.source_message_id,m.filename,m.height,m.size,m.duration,m.codec FROM media_screen s JOIN media m ON m.id=s.media_id "
                    "WHERE s.title_id=? AND s.state='MATCHED' ORDER BY m.id", (int(title_id),)).fetchall()
            v = _versions(rows)
            if not v:
                return None
            return {"id": t["id"], "imdb": t["imdb_id"] or "", "title": t["title"], "year": t["year"], "overview": t["overview"], "tagline": t["tagline"], "poster": si.image_url(t["poster"], "w500"), "backdrop": si.image_url(t["backdrop"], "w780"),
                    "genres": json.loads(t["genres"] or "[]"), "companies": json.loads(t["companies"] or "[]"), "rating": t["rating"], "runtime": t["runtime"],
                    "cast": [{"name": p["name"], "character": p.get("character", ""), "profile": si.image_url(p.get("profile", ""), "w185")} for p in json.loads(t["cast_json"] or "[]")][:12], "versions": v}
        out = await asyncio.to_thread(read)
        if out is None:
            raise HTTPException(404, "No such movie")
        return out
