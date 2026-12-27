# Archive X: plan to move the Python backend to Rust

Revised 2026-12-08 (first written 2026-11-20). The log of units already ported is in [`rust-migration-log.md`](rust-migration-log.md). The inventory in section 2 was measured on the code at `79b089b` (release 30.12.35).

**Goal:** remove `telegram_archive/` and ship the app as four parts: the Tauri shell, one Rust backend binary (`ax-server`), the web app, and the libmpv player. The installer contains no Python runtime. Nothing the user has today may stop working: their library, favourites, resume points, settings, credentials, backups, transfers and the SFW/NSFW separation.

**How:** keep the strangler approach already in use. The Rust front door sits in front of Python and answers more routes over time. Every route group and every engine moves only after it gives the same answers as Python on recorded cases. Python is removed in one final release, as decided earlier: there is no half-migrated public release.

---

## 1. Ground rules (the "everything keeps working" contract)

1. **One switch per unit.** Each route group and each engine has a name in `ax-server`'s native-route list (today `--native-routes`, `crates/ax-server/src/native.rs::ROUTES`). Turning the name off sends the request back to Python. Every Rust route keeps this until Phase 7.
2. **No move without comparison.** A unit is switched on by default only when:
   - the parity harness (`tools/parity/run_parity.py`) gives identical answers in both SFW and NSFW mode;
   - the write replay (`writes.json`) changes the same rows;
   - `test_sfw_leaks` passes;
   - `cargo fmt`, `clippy -D warnings` and `cargo test` pass.
3. **Python tests stay green until the end.** All 1,319 tests keep running in CI until Phase 7. A Python test is deleted only together with the Python code it covers, and only after a Rust test covers the same behaviour.
4. **Same data folder, same file formats:**
   - the SQLite schema is unchanged, and the Rust side adds no tables Python cannot read;
   - the encrypted credentials vault and the `AXBK1` backups are already compatible both ways (see the log);
   - the settings JSON is unchanged.
5. **One owner per table at a time.** While both backends run, each table has exactly one writer: Python or Rust. Ownership moves table by table (section 6.3). This rule prevents both lost updates and lock fights.
6. **SFW is never mingled with NSFW.** Every Rust read goes through `ax_db`'s filtered views. Every new GET route is added to the leak test in the same commit.
7. **Lessons from production incidents are built in from the start** (all from 30.12.31–30.12.35):
   - **one write connection** (an actor task) and a bounded pool of read connections that close with their thread (the read-connection leak);
   - **no `CAST` on indexed columns** in queries, with a test that runs `EXPLAIN QUERY PLAN` on hot queries (the 43 s oshash join);
   - **all blocking work in `spawn_blocking` with a heartbeat** and a cancellation token (the remux silence, the stopped transfers);
   - **shutdown within 5 s** and a clean-exit marker (the slow and unclean exit);
   - **start-up does nothing heavy** before the window opens (the deferred legacy repairs).

---

## 2. Inventory: everything the Python backend touches

### 2.1 Size

| Package | Files | Lines | Notes |
|---|---:|---:|---|
| `engines/` | 53 | 27,389 | Upload, send, thumbnails, previews, faces, metadata channel pipeline, collection |
| `core/` | 84 | 21,801 | Database (3,487), governor, watchdogs, resource manager, Telegram ranges, diagnostics |
| `web/` | 28 | 20,313 | 448 routes (209 GET, 233 POST, 7 DELETE, 1 WebSocket) |
| `metadata/` | 26 | 10,665 | Providers (3,362), matching, parser, Stremio runtime |
| `media_manager/` | 9 | 10,267 | Vertical mover (3,202), router, thumbnail engine, organiser |
| `playback/` | 15 | 8,425 | `stream_server.py` (5,593), captions, tracks, VLC launcher |
| `operations/` | 5 | 7,265 | Automation (4,314), torrent engine, RSS, qBittorrent |
| `ai/` | 11 | 3,079 | Assistant, local model runtime, safety, knowledge |
| `jobs/` | 8 | 3,091 | Manager (1,744), orchestrator, context, recovery |
| `telegram/` | 6 | 1,995 | Telethon service, governed client, encrypted session |
| top level | 4 | ~1,700 | `app.py` (wiring and lifespan), `main.py`, `config.py` |
| **Total** | **251** | **115,977** | |

Rust today is 26,791 lines in 11 crates.

### 2.2 How the processes connect

```
Tauri shell (apps/desktop/src-tauri)
  └─ launcher-core ─ spawns ─┬─ archive-x-backend (PyInstaller, packaging/backend)   ← removed in Phase 7
                             │     prints "ARCHIVE_X_READY {json}", stops on POST /desktop/shutdown
                             └─ ax-server (front door) ── proxies unknown routes ──► Python
                                   │  asks Python: /internal/provider-keys, /internal/content-mode
                                   │  shares ARCHIVE_X_PROXY_KEY and ARCHIVE_X_LAUNCH_SECRET
                                   ├─ serves apps/web/dist
                                   └─ /stream, /stream-cached, /stream-compat ◄── libmpv player (axplayer)
Web app (apps/web) ── 294 of the 448 routes by text search, plus /ws (live events)
```

Every link in this chart has to keep working at each phase:

| Link | Where | What changes in the migration |
|---|---|---|
| Ready line and port | `launcher-core/src/lib.rs` `parse_ready_line` | `ax-server` prints the same line when it runs alone (Phase 7) |
| Graceful stop | `POST /desktop/shutdown`, 12 s grace, Windows job object | Same route in Rust; jobs checkpoint and the clean-exit marker is written |
| Desktop session handshake | `core/desktop_mode.py`, `core/auth.py`, `session_cookie.py`, `ax-server/src/auth.rs` | Rust already checks the cookie; it must also issue it |
| Internal questions | `/internal/provider-keys` (12 uses), `/internal/content-mode` (3) | Disappear when settings and content mode move (Phase 2) |
| WebSocket `/ws` | `main.py`, `http_middleware.py`, `route_usage.py`, `desktop_mode.py`, `routes_settings.py` | An event bus in Rust (`tokio::sync::broadcast`) that both Rust engines and the proxied Python can publish to (section 6.4) |
| Player streams | `/stream/{channel}/{message}`: local and cached in Rust, Telegram-backed in Python | Telegram-backed streams move with `ax-playback` (Phase 5) |
| Packaging | `packaging/backend/*.spec`, `build.ps1`, `fetch-ffmpeg.sh`, `desktop.yml` | PyInstaller step removed; ffmpeg bundling kept |
| CI | `ci.yml`: `backend-tests`, `backend-desktop-mode`, `python-lint`, `parity`, `front-door`, `front-door-windows`, `launcher` | Python jobs run until Phase 7; parity stays until the last route moves |

### 2.3 External programs the backend starts

| Program | Used by | Rust plan |
|---|---|---|
| `ffmpeg` / `ffprobe` (43 call sites) | uploader, thumbnails, previews, media tools, size optimiser, split files, internal media, compat playback, media manager | Keep running them as child processes. Write one `ax-media::ffmpeg` module for supervision, progress, heartbeat and kill-on-cancel. Do not link `ffmpeg-next`: linking adds build pain and gains little. |
| PyAV (`core/pyav_support.py`) | Probing and frame grabs in process | Replace with `ffprobe -print_format json` and `ffmpeg -frames:v 1` |
| qBittorrent | `operations/qbittorrent_supervisor.py` | Same supervision over its Web API with `reqwest` |
| Local AI runtime (llama-style server) | `ai/local_ai_runtime.py` | Already a child process; port only the supervisor and the HTTP client |
| Node (Stremio streaming server) | `metadata/stremio_runtime.py`, `streaming_server.py` | Keep as a child process; port the supervisor |
| VLC | `playback/vlc_launcher.py` | Port the launcher (it builds a command line and a signed URL), or drop it if libmpv covers every case |
| `nvidia-smi`, `winget` | hardware detection, prerequisites | `sysinfo` crate plus the same probes |

### 2.4 Outside services

- **Telegram MTProto**: Telethon 1.45 plus `cryptg` and `python-socks`. Used by 12 modules (14,466 lines). Covers login with a QR code, upload (up to 4 GB on Premium), ranged download by DC, file references, FloodWait, proxies, edits (covers), moves and deletes.
- **Metadata providers**: TMDB (API and images), OMDb, TVmaze, Cinemeta, OpenSubtitles (two endpoints), Kitsu, Wikidata, Wikipedia, StashDB, ThePornDB, TheIntroDB, AniSkip, Stremio add-ons.
- **Model and update downloads**: Hugging Face, GitHub releases, raw.githubusercontent.
- **Network test**: speed.cloudflare.com.
- **Streaming-service links**: about 20 sites (Netflix, Prime Video, Disney+ and others), as plain URL templates.

### 2.5 Python libraries and their Rust replacements

| Python | Modules (lines) | Rust | Risk |
|---|---|---|---|
| FastAPI, Starlette, uvicorn, websockets | 28 (21.5k) | hyper (already in use) plus a small router; `tokio-tungstenite` for `/ws`. Optionally `axum` on the same hyper. | Low |
| Telethon | 12 (14.5k) | **Decision D2 (section 4)**: `grammers` or TDLib | **High** |
| sqlite3 | 9 (8.1k) | `rusqlite` (already in `ax-db`) | Medium (migrations) |
| aiohttp, requests | 6 (9.1k) | `reqwest` with `rustls` | Low |
| Pillow | 27 (21.4k) | `image`, `fast_image_resize`, `zune-jpeg`, `webp` | Medium (EXIF rotation, very large images, quality settings) |
| OpenCV, numpy | 12 (6.9k) | `ndarray` and `imageproc`; `ax-faces` already exists | Medium |
| onnxruntime, tokenizers | 3 (0.7k) | `ort` and `tokenizers` (the Rust original of the Python package) | Low to medium |
| faster-whisper | 2 (0.8k) | `whisper-rs` (whisper.cpp), or keep it as an optional sidecar download | Medium |
| cryptography, argon2-cffi | 2 (0.8k) | `aes-gcm`, `argon2`; already done in `ax-backup` and `ax-core::vault` | Done |
| qrcode | 1 | `qrcode` crate | Low |
| psutil | 2 | `sysinfo` | Low |
| tkinter (folder and file pickers) | `routes_experience`, `routes_telegram` | Tauri dialog plugin, called from the web app. The backend stops opening windows. | Low |
| ctypes, msvcrt (Windows) | 11 | `windows` crate; `ax-config` already has `LockFileEx` | Medium (needs a Windows run) |
| playwright | `routes_ai`, `routes_test_bridge` | Test and assistant tooling only. Move it to a dev tool, not the product. | Low |

### 2.6 Database

A fresh database made by Python has 118 tables (including the full-text shadow tables), 199 indexes, 75 triggers and 4 views. `ax-db/schema/schema.sql` is generated from that database and checked in CI. `database.py` and the modules around it contain 42 `_migrate_*` / `ensure_*_schema` functions. They are still unported: they need real old databases to test against (section 6.3).

### 2.7 What runs in the background at start (`app.py` lifespan)

The Rust start-up must recreate each item and stop it within the 5 s shutdown budget:

- database maintenance (idle VACUUM and statistics)
- legacy data repairs (in the background)
- local preview backfill
- legacy index clean-up
- Telegram connect
- diagnostic snapshot watch
- playback resource watch
- asset prefetch watch
- missing entity pictures loop
- unknown entity sweep
- player feed
- engine warm/reconnect
- collection worker
- the job manager worker loops and the watchdogs

### 2.8 Hubs: the modules most of the code depends on

These are ported first, or put behind a trait, because almost everything imports them:

| Module | Imported by | Lines |
|---|---:|---:|
| `core/swallowed` (error logging helper) | 100 | 52 |
| `config` | 86 | 723 (ported: `ax-config`) |
| `core/resource_registry` | 24 | 898 |
| `core/content_mode` | 24 | 195 |
| `engines/thumbnail_cache` | 24 | 1,625 |
| `engines/preview_prefetch` | 17 | 2,108 |
| `engines/media_utils` | 17 | 462 |
| `metadata/providers` | 15 | 3,362 |
| `core/diagnostics` | 14 | 724 |
| `metadata/fingerprint` | 14 | 106 (ported: `ax-core::scene_parser`) |
| `playback/media_tools` | 13 | 901 |
| `jobs/context` | 13 | 472 |
| `engines/entity_identity` | 12 | 919 |
| `playback/stream_server` | 10 | 5,593 |
| `core/telegram_registry` | 10 | 687 |
| `core/split_files` | 10 | 795 |
| `engines/telegram_sender` | 9 | 2,238 |
| `core/database` | 8 directly (most code reaches it through `db` objects) | 3,487 |

### 2.9 Routes by file

"Seen in apps/" means the path appears in the web app or desktop sources (a text search, so a route built in a way the search misses shows as unused). **Do not delete an "unused" route on this evidence alone**: check it against `route_usage` statistics from a real install first (`core/route_usage.py` already records which routes are called).

| File | Routes | Seen in apps/ |
|---|---:|---:|
| `routes_screen.py` | 45 | 42 |
| `routes_library.py` | 40 | 29 |
| `routes_ai.py` | 38 | 20 |
| `routes_telegram.py` | 36 | 26 |
| `routes_entities.py` | 30 | 16 |
| `routes_playback.py` | 30 | 16 |
| `routes_system.py` | 28 | 16 |
| `routes_jobs.py` | 25 | 13 |
| `routes_media.py` | 24 | 17 |
| `routes_tags_logs.py` | 24 | 16 |
| `routes_experience.py` | 23 | 19 |
| `routes_settings.py` | 22 | 19 |
| `routes_entity_pages.py` | 17 | 6 |
| `routes_automation.py` | 12 | 0 (check its prefix) |
| `routes_local.py` | 11 | 11 |
| `routes_playback_compat.py` | 10 | 5 |
| `routes_tracks.py` | 8 | 8 |
| `routes_collection.py` | 7 | 7 |
| `routes_test_bridge.py` | 7 | 0 (test only) |
| `routes_content.py` | 5 | 5 |
| `routes_metadata_assets.py` | 5 | 2 |
| `routes_frontend.py` | 1 | 1 |
| **Total** | **448** | **294** |

The Rust front door answers 34 named native routes (`native.rs::ROUTES`), plus the face-learning and name-list routes (`learning.rs`, `names.rs`). On the parity harness that covers 150 GET requests in SFW mode and 156 in NSFW mode.

---

## 3. Where Rust stands

| Crate | Lines | What it holds | Wired into the running app? |
|---|---:|---|---|
| `ax-server` | 10,576 | Front door: static files, proxy, auth and origin guard, native routes, local and cached streams, photo files, search, favourites, play progress | **Yes** |
| `ax-db` | 2,682 | Read connections with SFW/NSFW views, fresh schema, job/lease/job-read writes | Reads yes; job writes no |
| `ax-core` | 4,175 | retry, safe paths, filters, net errors, size optimiser maths, vault, tag taxonomy, scene parser, job policy, resource and governor policy | Partly (taxonomy, text helpers) |
| `ax-names`, `ax-faces` | 1,519 | Name directory, face crops and grouping | Yes |
| `ax-jobs` | 1,577 | Orchestrator, manager policy | No |
| `ax-config` | 1,975 | Data folder, start-up layout, instance lock, desktop-mode decisions | No |
| `ax-backup` | 826 | Backup create/inspect/restore, AXBK1 | No |
| `ax-ai` | 1,845 | Safety, findings, knowledge index, persistence | No |
| `launcher-core` | 870 | Starts the backend and the front door, Windows job object | Yes |
| `archive-x-desktop` | 746 | Tauri shell | Yes |

Four crates (`ax-jobs`, `ax-config`, `ax-backup`, `ax-ai`) are written and compared with Python, but nothing calls them yet. Phase 1 wires them in. This is the cheapest progress available: the code exists and was checked against Python's real behaviour.

---

## 4. Decisions

Decisions already taken (from the first version, still valid):

- **D1** keep the workspace and add a crate per domain;
- **D3** hyper/axum;
- **D4** rusqlite, with the schema unchanged;
- **D5** one process with `Arc` services, no globals;
- **D7** the local AI stays a child process;
- **D8** per-group switches, with Python removed last;
- **D9** same data formats;
- **a one-time Telegram re-login is acceptable;**
- **no intermediate release.**

Decisions still open or changed:

| # | Decision | Recommendation | Why |
|---|---|---|---|
| [D2](adr/0012-telegram-client.md) | Telegram client | **Spike both `grammers` and TDLib (via `tdlib-rs`) for one week; pick on evidence.** | This is the largest risk in the plan. Archive X needs a lot from the client: 4 GB Premium uploads in parallel parts, ranged downloads from the right DC with file-reference refresh, CDN files, FloodWait with the governor, edits with a new cover, proxies and QR login. `grammers` is pure Rust and fits the governor, but less is proven at this scale. TDLib is very mature but is C++, keeps its own database and does its own scheduling, which works against `TransferGovernor` being the only gate. The spike checklist is in section 5, Phase 0. |
| D6 | Video and image work | ffmpeg and ffprobe as child processes (section 2.3); `image` + `fast_image_resize` for derivatives | Same as today (Python already shells out 43 times). No linking risk. |
| [D10](adr/0013-pickers-in-the-desktop-shell.md) | Folder and file pickers | Tauri dialog, called from the web app | The backend should not open windows (tkinter today). |
| [D11](adr/0014-live-status-moves-with-its-state.md) | Live status during the migration | `/ws` stays with Python until the jobs and transfers move (Phase 3); then `ax-server` serves it from the Rust engines' state. No event bus between the two. | Checked in Phase 1: `/ws` is not an event stream. It sends a snapshot of job and transfer status, built from Python's in-memory state on a timer. A bus fed by Python would only copy that state across. It moves with the engines that own the state. Done for the jobs (see the log): while the front door runs the job manager it answers `/ws` itself, from the status it answers `/api/status` with; the transfer state in it still comes from the backend in the same call. |
| [D12](adr/0015-one-owner-per-table.md) | Write ownership while both run | Per-table owner list in `ax-db` (`OWNERSHIP.md` plus a test) | Prevents two writers on one table (rule 5). |
| [D13](adr/0016-captions-with-whisper-rs.md) | Speech-to-text captions | `whisper-rs`, with the model downloaded on first use like today | Keeps captions without Python. If the spike shows quality or speed problems, ship captions as an optional download. |

---

## 5. Phases

Estimates assume one person working with Claude sessions, as so far. Each phase ends on the dev branch with the gates of rule 2. **Nothing reaches `main` except through your "push to main".** Public releases keep shipping the Python backend (with the front door) until Phase 7.

### Phase 0: preparation (1 week)

1. **Telegram spike (D2).** Build a small binary with each client and check this list against a test account:
   - QR login and session saved through `ax-core::vault`;
   - upload of a 3.9 GB file with parallel parts, plus the speed;
   - ranged download of 512 KiB blocks at random offsets, including a file reference that expired;
   - FloodWait seen and reported to the caller (not retried inside the client);
   - edit a message's media with a new cover;
   - forward/move and delete;
   - read channel history in pages of 100;
   - SOCKS proxy.
2. ~~**Fake Telegram (`TelegramApi` trait).**~~ A recorded-fixture version of the client, used by Rust tests and by a Python adapter, so transfers, uploads and streams can be replayed without a live account. Done (see the log): the new `ax-telegram` crate has the trait (the Telegram calls Archive X makes through Telethon, and Telegram's errors; a FloodWait goes back to the caller) and `ax_telegram::fake::FakeTelegram`. The Python half is `tools/tests/fake_telegram.py`, which answers through Telethon's own types and errors, so Archive X's code runs on it unpatched. Both read the same world (channels, messages, documents whose bytes are computed, faults on a chosen call, file references that expire). `gen_fake_telegram_vectors.py` records the Python half and `tests/fake.rs` replays it on the Rust half. Recorded scenarios of real transfers and uploads (Phase 4 step 7) are written on top of it.
3. **Route usage from a real install.** Add a "copy route statistics" item to the log bundle (the data is already in `route_usage`). The next log bundle then shows which of the 154 routes the text search did not find are really unused.
4. **Old databases.** Collect an anonymised `archive.db` from each schema era you still have, needed for the migrations in Phase 2. Without them the migrations would be guesses.
5. ~~**Write the ADRs** for D2, D10–D13 in `docs/adr/`.~~ Done: [0012](adr/0012-telegram-client.md) (D2), [0013](adr/0013-pickers-in-the-desktop-shell.md) (D10), [0014](adr/0014-live-status-moves-with-its-state.md) (D11), [0015](adr/0015-one-owner-per-table.md) (D12), [0016](adr/0016-captions-with-whisper-rs.md) (D13).

### Phase 1: wire in what is already written (1–2 weeks)

1. **`ax-config` in `ax-server`.** Rust chooses the data folder and creates the layout. Python still does it as well; the two are compared at start, and a difference goes to the log.
2. **Backups.** `BACKUP_CREATE` runs `ax_backup::create_backup` through an internal route. Progress is reported back to the Python job through its context. Restore and inspect are ported as routes.
3. **AI notebook routes** (`ai_findings`, knowledge search, investigations) served by `ax-ai`. The assistant loop stays in Python.
4. ~~**Event bus (D11).**~~ Dropped from Phase 1 (see D11): `/ws` is a status snapshot from Python's state, so it moves with the jobs in Phase 3.
5. **Ownership list (D12)** with the tables Rust already writes (`crates/ax-db/OWNERSHIP.md`, checked by `crates/ax-db/tests/ownership.rs`).

### Phase 2: database layer and settings (3–4 weeks)

1. ~~**`ax-db` write side:**~~ Done (four batches, below). What else routes write sits in one transaction with a table an engine owns (`studio_image_cache` with the studio pictures, `photo_face_suggestion_feedback` with the face groups, `channel_image_cache` with `channels`, checked with PIL), so it moves with that engine:
   - a single writer actor;
   - typed methods for each table group (settings, media, channels, photos, entities, tags, watch history, sessions);
   - each method is recorded from Python's `Database` and replayed, like the job methods (the method in the log).
   - Batch 1 done (see the log): watch history and favourites (`ax_db::play`). `watch_history` and `entity_favorites` are Rust's; Python's routes hand their writes to `ax-server tool play` while the front door runs. The single writer is `ax_db::Writer` (one connection, one `BEGIN IMMEDIATE` transaction per write, in order), already used by the front door.
   - Batch 2 done (see the log): timeline markers. `scene_markers` is Rust's, the provider marker import included; the marker-sync rows of `provider_sync_state` are written with them, and the rest of that table (provider calls) stays Python's until Phase 6.
   - Batch 3 done (see the log): the heart of a video (`media.favorite`). The rest of `media`, and every table an engine writes, moves with its engine (Phases 3 to 6): only four tables are written by routes alone.
   - Batch 4 done (see the log): `telegram_range_transport` as `ax_telegram::transport::RangeSource`, the reader of metadata matching, page enrichment and the probes: blocks, the shared cache's claims, the eight tries again of a connection error, the fingerprint lane. Recording it found two bugs in Python's reader, fixed there first: it waited 90 s for its own claim and never asked Telegram, and it never renewed an expired file reference.
   - Batch 5 done (see the log): `telegram_identity`, `channel_index_state` and `channel_sync` as `ax_telegram::channels`: Telethon's marked peer ids, the index's freshness setting, and a sync's checks (who may change a channel's info; the JPEG made of the user's artwork).
   - Batch 6 done (see the log): `telegram_media_range_resource` as `ax_telegram::media_range::MediaRangeSource`, the reader of thumbnails, previews and the media manager: precise reads over the shared cache's claims (answered from the pieces fetched when the cache lets them go) and whole-MiB chunks (32 MiB kept, three tries).
   - Batch 7 done (see the log): `telegram_registry` as `ax_db::telegram_registry` (the document registry's writes and reads, the scan records and the high-water mark, the thumbnail links, a moved location) and `ax_telegram::move_cleanup` (deleting the sources of verified moves after checking their identity).
   - Batch 8 done (see the log), the first of step 3 (delivery): `transfer_timing` and `transfer_progress` as `ax_telegram::transfer` (a video's step clock, the job's timer, the rolling speed and time left).
   - Batch 9 done (see the log): `safe_message_move` as `ax_telegram::safe_move` (copy and verify, delete a verified source, move a split group whole, find a video's contact sheet), with the name rules it needs in `ax_telegram::media_names`.
   - Batch 10 done (see the log): the account tier and `upload_limits` as `ax_telegram::limits` (step 1's capabilities and step 4's `upload_limits`, taken early because the sender and the uploader both need them).
   - Batch 11 done (see the log): `split_files` as `ax_telegram::split` (volume names, groups found in a channel, byte ranges over volumes, the FFmpeg cut into playable parts). Batch 12 done (see the log): its registry writes (`store_split_group`, `finalize_split_group`, `load_split_group`) as `ax_db::split_groups`, with the volume names moved to `ax_core::split_names` so both crates check the same ones.
   - Batch 13 done (see the log): `size_optimizer`'s encode loop (`optimize_for_limit`, `_run_encode`'s progress) as `ax_telegram::optimize`, on the maths already in `ax_core::size_optimizer`.
   - Batch 14 done (see the log): the delivery ledger's live writes, `record_verified_delivery` and `mark_verified_transfer_source_hidden`, as `ax_db::upgrade::{record_verified_delivery, mark_verified_transfer_source_hidden}` on the code the repairs of older data already used, compared with Python by `check_delivery_ledger.py` through `ax-server tool db-deliveries`.
   - Batch 15 done (see the log): the sender's caption and settings (`render_caption` and its template rules, `settings`, `save_settings`, `already_sent`, `_video_fields`) as `ax_telegram::caption` and `ax_telegram::send_settings`.
   - Batch 16 done (see the log): local folders as sources (`local_scanner`'s channel ids and `walk_files`, `local_videos.index_videos` and `drop_snapshots`) as `ax_telegram::local_videos`.
   - Batch 17 done (see the log): a video's readiness record (`resource_registry.sync_media_state`, `sync_message_state`) as `ax_db::resource_state`, and the identity of a folder video carried to its Telegram copy (`local_upload_bridge.required_width`, `carry_identity`) as `ax_telegram::local_upload`; `seed` waits for the local playback snapshots.
   - Batch 18 done (see the log): the scan of a local folder (`local_scanner.scan_source`, `_image_info`, `progress`) as `ax_telegram::local_scan`.
   - Batch 19 done (see the log): the local half of a photo upload (`photo_uploader`: which files are photos, what a folder holds, a photo's fingerprint and key, how its name is compared with a document in the channel) as `ax_telegram::photo_upload`. The upload job (`run`) waits for the sender.
   - Batch 20 done (see the log): the sender's retries and upload stages (`_retry`, `_await_upload_stage`, the upload ledger, `_is_missing_or_expired_upload`, `flood_wait_seconds`) as `ax_telegram::send_retry`.
   - Batch 21 done (see the log): the parallel, resumable upload (`_archive_x_upload_file`, `_read_upload_part`, `_md5_file`, the gate) as `ax_telegram::part_upload`, over the new `saveFilePart` and `saveBigFilePart` calls of `TelegramApi` (and of both fakes). The extra MTProto connections of `_UploadConnectionPool` belong to the real client.
   - Batch 22 done (see the log): the video cover and finding an upload's message (`upload_was_refused`, `CoverReuse`, `preupload_cover_file`, `_register_cover_photo`, `_upload_cover_photo`, `_message_has_custom_cover`, `_matches_local_upload_message`, `_resolve_local_upload_message`, `_latest_message_id`, `_attach_local_video_cover`, `ensure_local_video_cover`) as `ax_telegram::cover`, over the new `upload_bytes`, `upload_photo` and `edit_cover` calls of `TelegramApi` (and of both fakes). `_sent_message_id_from_response` and `_message_by_sent_id` read Telethon's `Updates`, which the real client answers as a message.
   - Batch 23 done (see the log): the public send operations but the split upload (`send_local_thumbnail_document`, `send_local_video_with_cover`, `verify_video_cover_message`, `send_existing_video_with_cover`) as `ax_telegram::local_send`, with Telethon's HTML caption parser as `ax_telegram::html`, over the new `send_media` call of `TelegramApi` (and of both fakes). `send_split_local_video` is next, over `ax_telegram::split`.
   - Batch 24 done (see the log): `send_split_local_video` as `ax_telegram::split_send`, over a `SplitTools` (the split and each part's probe, which the app runs with FFmpeg and FFprobe). Cover repair (`repair_existing_cover`) and `send_video` are next.
   - Batch 25 done (see the log): `repair_existing_cover` and the copy bookkeeping (`_register_copy`, `_record_verified_send_copy`, `reconcile_existing_send_copy`) as `ax_telegram::send_copy`, the ledger's write itself being `ax_db::upgrade::record_verified_delivery`. `send_video` is next.
   - Batch 26 done (see the log): `send_video` as `ax_telegram::send_video`, over a `SendHost` (identification, the contact sheet and still, the ledger's write, the sheet's clean-up, the log), with the new `TelegramApi::send_document`. The delivery pipeline (`engines/delivery_pipeline.py`) is next.
   - Batch 27 done (see the log): the Telegram half of the delivery pipeline as `ax_telegram::delivery_pipeline`: `send_local_video` by the oversized-file policy (FFmpeg's Optimize over an `Optimizer`), `publish_snapshot` with `media_utils.upload_thumbnail_document`, `verify_delivery` with `media_utils.verify_destination_pair`, `verify_split_delivery` and `split_verification_is_definite_failure`. Preparing the assets (`prepare_local_delivery_assets`) and handing the playback caches over (`register_verified_playback_assets`) are next.
   - Batch 28 done (see the log): the asset half as `ax_telegram::delivery_assets`: `prepare_local_delivery_assets` and `register_verified_playback_assets`, over an `AssetHost` (the frames, the playback index cache, the fingerprints, the log and the job's activity), with the prepared-delivery manifest and the destination row's fingerprint, probe and catalogue state.
   - Batch 29 done (see the log): upload progress reaches the caller through the delivery path (`LocalVideo`, `SplitUpload`, `LocalDelivery`, `send_local_thumbnail_document`, `publish_snapshot`), recorded as an order-free `progress_shape`.
   - Batch 30 done (see the log): the transfer manager as `ax_telegram::transfer_manager`: `transfer_source`, `run`'s routing (over a `TransferJob`) and `deliver_prepared_local_media` (over a `TransferHost`): durable checkpoints, resume against Telegram, the watched sends, progress, and the hand-off to the ledger, playback assets, caption and registry.
   - Batch 31 done (see the log): the local uploader's file helpers as `ax_telegram::uploader`: discovery, names, the probe and rotation read from `ffprobe`, orientation, the re-encode's command, the MP4 index check, the queue's order, the inventory id, the Library name repair, Content Automation's files and the verified source's removal.
   - Batch 32 done (see the log): the local uploader's preparation (`prepare_video`: sent as it is, its index moved to the front, or encoded, with the reports) and its readiness checks (`require_local_upload_assets_ready`, `already_prepared_local_media`, `filter_local_upload_candidates`).
   - Batch 33 done (see the log): the commit of a verified local upload (`commit_verified_local_delivery`, over a `CommitHost`): the source and staging checks, the probe completed from Telegram, then the thumbnail cache, split group, ledger, Library name, carried identity, playback assets, registry and caption sync.
   - Batch 34 done (see the log): the catalogue before a local upload (`prepare_local_upload_catalogue`, over a `CatalogueHost`): the videos noted, the prepared ones reused, the rest handed to one preparation job (resumed after a restart), then each checked and marked ready or skipped with its reason.
   - Batch 35 done (see the log): the prefetch of file details before a local upload (`prefetch_local_upload_manifest`, over a `PrefetchHost`): size, modified time, probe, content hash and rotation per file, six at once, saved every few seconds.
   - Batch 36 done (see the log): the uploader's `run` up to its first send (`plan_local_upload`, over a `PlanHost`): settings, destination, saved progress, scan, prefetch, filters, catalogue and the last readiness check.
   - Batch 37 done (see the log): `run`'s sends (`send_planned_uploads`, over a `SendHost`): the gate of each file, the duplicate check, the size optimization, the send with its checkpoints, the contact sheet, the verification, the record and the source's removal, the progress and the closing report.
   - Batch 38 done (see the log): the recovery of a saved delivery (split, pair, or a video without its contact sheet) within `send_planned_uploads`; the uploader's `run` is now in Rust as `plan_local_upload` and `send_planned_uploads`.
   - Batch 39 done (see the log): the photo uploader's job (`run_photo_upload`): sending, verifying the destination (bytes too, before a delete), reusing a delivery already made, the Photos library row.
   - Batch 40 done (see the log): a local folder's videos prepared (`local_prepare`): FFprobe read as `summarize_probe` reads it, the 36 snapshots made (two seeks, two fallbacks), the card picture and the readiness marks.
   - Batch 41 done (see the log): `seed`, a folder video's frames put where the upload job finds them (made again when missing or too narrow), its fingerprint and snapshot record.
   - Batch 42 done (see the log): the media manager's host side and shared helpers (`ax_telegram::media_manager`): the workflow modes, the console bridge (lines, live line, questions, progress read from the lines, the error lines logged), names, sizes and FFmpeg times. Its `exec()`-joined fragments stay as they are: they run in the main module's namespace, so a recording stands in for any of their functions there.
   - Batch 43 done (see the log): the thumbnail engine's MP4 index reader (`ax_telegram::mp4_index`): the `moov` found by walking the top-level boxes (then bounded 4 and 8 MiB windows), the first video track's sample tables, H.264/H.265 parameter sets and Annex-B samples, and the samples a snapshot at a time needs.
   - Batch 44 done (see the log): the thumbnail engine's FFmpeg side (`ax_telegram::thumbnail_capture`): FFprobe's answer about a video served over the range bridge, the commands of the exact and fast snapshot captures and of the one representative still, what a failed or timed-out run reports, and `delete_messages` waiting out FloodWaits.
   - Batch 45 done (see the log): the thumbnail engine's range bridge (`ax_telegram::range_bridge`): one Telegram video served to FFmpeg on 127.0.0.1 as a seekable file, each request answered byte for byte as Python's `http.server` answers it.
   - Batch 46 done (see the log): the thumbnail engine's FFmpeg snapshot run (`ax_telegram::snapshot_frames`): the 36 frames of a Telegram video, each its own JPEG (fast from the key frame before each time for an MP4-family video, exactly at the time for any other container, one pass over the stream for MPEG-TS), a failed capture tried once more and never replaced, and the middle frame as the thumbnail.
   - Batch 47 done (see the log): the thumbnail engine's direct MP4 snapshot run (`ax_telegram::smart_thumbnail`): the index from the permanent playback-index cache when an earlier scan saved it whole, else from the video; each of the 36 frames' key frame and samples fetched and decoded in memory by FFmpeg (a frame several times wanted decoded once, a failed one tried once more), the set kept only whole, and a set that collapsed to a quarter or fewer distinct frames taken again from whole GOPs when that gives more.
   - Batch 48 done (see the log): the thumbnail engine's single still and per-message entry point (`ax_telegram::thumbnail_entry`): one still from FFmpeg over the range bridge (at the time asked, or 35% of the probed length), and `create_thumbnail_for_message`'s choice: the direct MP4 run first for MP4, MOV and M4V, the still first for any other container, the still as the last resort, and a Telegram flood stopping the video.
   - Batch 49 done (see the log): the thumbnail engine's image checks and FFmpeg runner (`ax_telegram::snapshot_tools`): a frame's check, the count of frames that look different (by a 24×14 shrink, so a re-saved copy counts once), and the snapshot FFmpeg run with its time limit and the per-video watchdog. With this batch every function of `mm_thumbnail_engine` has a Rust port.
   - Batch 50 done (see the log): the Media Manager's duplicate finder (`ax_telegram::duplicate_finder`): each duplicate the scan found copied to the trash channel (a pair as a video and the thumbnail right after it), the copy checked, the source deleted and its deletion confirmed, every step saved so a stopped run resumes, and the interactive run over one source channel at a time.
   - Batch 51 done (see the log): the vertical archiver's shared parts (`ax_telegram::vertical_archiver`): a video's dimensions from Telegram's own attributes (a 90° or 270° rotation swapping them), the delivery state key, the video sent again without a caption, the contact sheet and the cover's bytes posted as JPG documents (an uploaded sheet reused until Telegram refuses it), every send waiting out a FloodWait, one delivery a destination at a time, and the thumbnail watchdog that never stops the work.
   - Batch 52 done (see the log): the duplicate finder's full-channel scan (`ax_telegram::duplicate_scan`): videos and pictures sorted out, each video paired with its thumbnail by plain name (the nearest by message id) or else the very next message, duplicates found by plain name, size, width, height and length, each group keeping its newest copy, and the older pairs, lone videos and lone pictures listed for moving.
   - Batch 53 done (see the log): the channel organizer's names, state and full-channel audit (`ax_telegram::organizer`): videos told by Telegram's flag, type, name or attributes, image documents and photos, the organizer's plain names, the thumbnail-name conventions, the state file's defaults, and the audit that matches each video with its thumbnail (by name, the nearest by message id, else the very next message) and lists the videos without one and the orphan pictures.
   - Batch 54 done (see the log): the channel organizer's repair, trash and entry steps (`ax_telegram::organizer_run`): a video without a thumbnail sent again to the repair channel with a thumbnail made from its own bytes posted right after it, the pair checked there before the source is deleted; an orphan picture copied to the trash as a document, checked, then deleted; each step saved so a run resumes; and the entry point's channels, summary, confirmation and totals. `mm_channel_organizer` is fully ported.
   - Batch 55 done (see the log): the smart router's scan, records and dry run (`ax_telegram::smart_router`): pictures told apart, a video's orientation and streamability, the record kept of each video, the one-pass scan that finds each video's thumbnail within the next ten messages (by its thumbnail names, else the very next message), the four-way classification, the dry run and the state's defaults.
   - Batch 56 done (see the log): the smart router's checks and copies before a source is deleted (`ax_telegram::router_verify`): the media signature, the pair checks, the destination read, the delete confirmation and the thumbnail copied as a document.
   - Batch 57 done (see the log): the smart router's contact-sheet choice and caption overlay (`ax_telegram::router_delivery`): the 36-frame sheet from a local file or from Telegram's saved snapshots, its one retry, and a provider's match laid over the caption's values.
   - Batch 58 done (see the log): the smart router's steps around a send (`ax_telegram::router_prepare`): the destination's representative still and timeline frames, the catalogue caption, the delivery caption after the OSHASH and the providers, and the clean-up after a verified send.
   - Batch 59 done (see the log): the smart router's move of a natively streamable video (`ax_telegram::router_native`): copied with the contact sheet as its cover, the sheet posted after it, the pair checked, then the source deleted, the state saved at each step.
   - Batch 60 done (see the log): the smart router's move of a video that needs converting (`ax_telegram::router_convert`): downloaded, converted, sent to the vertical or main destination by its own final size with a contact sheet from the converted bytes, checked, and only then deleted from the source; a failed conversion leaves the source untouched.
   - Batch 61 done (see the log): the smart router's run (`ax_telegram::router_main`): one source and four different destinations, a single scan, the dry run, a confirmation, then each video not yet complete moved by its classification; a video that needs snapshots is skipped and any other failure recorded while the batch goes on. The smart router is now ported end to end.
   - Batch 62 done (see the log): the vertical mover's and transfer job's state files and small rules (`ax_telegram::transfer_rules`): the three state loaders, the media mode key, copy-or-move, the duplicate keys, the preparation checks, the confirmation rule and the delivery groups.
   - Batch 63 done (see the log): the transfer's destination duplicate index from saved data (`ax_telegram::transfer_dedupe`): the saved hashes of a channel, a registry row's keys, the index of a channel whose inventory completed, and the lookup of a video's matches, with the reads run against databases built from Archive X's own schema.
   - Batch 64 done (see the log): the vertical mover's source scan (`ax_telegram::mover_scan`): the video, document-video and candidate checks, which errors count as a dropped connection, and the scan in windows of 200 that resumes above the last message after a drop or a FloodWait.
   - Batch 65 done (see the log): the transfer job's work before any upload (`ax_telegram::transfer_prefetch`): the catalogue prefilter that keeps videos the filters would drop out of the Telegram read, the prefetch's state saver, and the metadata prefetch.
   - Batch 66 done (see the log): the transfer job's candidate scan (`ax_telegram::transfer_scan`), through a completed Archive X inventory or window by window through the channel.
   - Batch 67 done (see the log): the transfer job's destination duplicate check through Telegram (`ax_telegram::transfer_destination`).
   - Batch 68 done (see the log): the transfer job's copy of one message to its destination (`ax_telegram::transfer_copy`).
   - Batch 69 done (see the log): what the transfer job saves once a copy checked out (`ax_telegram::transfer_verified`): the delivery ledger's record of the pair, the playback assets, the caption sync and the destination's document registry.
   - Batch 70 done (see the log): the first half of moving one item in a transfer (`ax_telegram::transfer_post`), from the source refresh to the copied video and its contact sheet.
   - Batch 71 done (see the log): the second half of moving posted items in a transfer (`ax_telegram::transfer_finish`): one read verifies every pair, each verified copy gets its records under its own lock, and the sources are deleted together (one at a time when that fails).
   - Batch 72 done (see the log): a transfer's preparation child job (`ax_telegram::transfer_prepare`). Python's `json.dumps` formatting moved from `ax-jobs` to `ax_config::pyfmt`, so both crates share it.
   - Batch 73 done (see the log): a transfer job's setup (`ax_telegram::transfer_setup`), up to its first preparation child.
   - Batch 74 done (see the log): a transfer job's preparation (`ax_telegram::transfer_preparation`).
   - Batch 75 done (see the log): one source channel's candidates in a transfer job (`ax_telegram::transfer_candidates`).
   - Batch 76 done (see the log): a transfer job's run over its source channels (`ax_telegram::transfer_run`).
   - Batch 77 done (see the log): a transfer job put together, and one item moved on its own (`ax_telegram::transfer_job`).
   - Batch 78 done (see the log): the channel cleanup job (`ax_telegram::channel_cleanup`).
   - Batch 79 done (see the log): the vertical mobile mover's entry (`ax_telegram::vertical_mover`; its scan was already `mover_scan`).
   - Batch 80 done (see the log): Smart Auto and the workflow dispatch (`ax_telegram::smart_auto`).
   - Batch 81 done (see the log): the media manager's progress reporters (`ax_telegram::manager_progress`).
   - Batch 82 done (see the log): the local conversion to a streamable MP4 and the ffprobe fallback (`ax_telegram::local_convert`).
   - Batch 83 done (see the log): the media manager's console and state files (`ax_telegram::manager_console`).
   - Batch 84 done (see the log): the source download (`ax_telegram::source_download`).
   - Batch 85 done (see the log): the media manager's connection and login (`ax_telegram::manager_login`).
   - Batch 86 done (see the log): `media_post_one` (`ax_telegram::transfer_job`); with it every function of `telegram_media_manager.py` has its Rust side, except `configure` and `_mm_load_parts`, which are Python's module machinery (the hosts carry those hooks in Rust).
   - Batch 87 done (see the log): the runner's view of the app (`ax_telegram::runner_host`: the dependency summary, the hooks from the preflight, the source diagnostics).
   - Batch 88 done (see the log): the runner's thread body and job loop (`ax_telegram::runner_loop`). With it step 5 (the media manager) has its Rust side, apart from the runner's `_login`, which copies the app's session into the real client (step 1).
   - Batch 89 done (see the log): step 6 starts with `GET /api/operations/workflows` and `GET /api/media/caption-sync` in the front door (`native_telegram_ops`), and Python's caption sync read no longer shows another mode's video.
   - Batch 90 done (see the log): `GET /api/operations/automation/config` is answered by the front door, from the stored setting and the sealed secrets file, and handed to Python wherever Python's read would write or fail.
   - Batch 91 done (see the log): `GET /api/media/suggestions` is answered by the front door, through the mode views, with Python's conflict check and display fields. Python answers a studio or title it would write with `str()` and a payload it fails on. The same commit fixes two CI checks: the html vectors are now Python 3.12's (the version the app ships), and the Rust html parser unescapes link values as 3.12 does.
   - Batch 92 done (see the log): step 7's first scenario, an upload that deletes its verified source. The local uploader's run goes through Archive X's own send, contact-sheet publish, delivery check and source removal on the fake Telegram, in Python and in Rust, and both end with the same messages in the channel and the same files in the folder: sources deleted once checked, kept by the setting, a cover Telegram drops repaired, and a cover that stays lost keeping its source.
   - Batch 93 done (see the log): step 7's FloodWait scenario. A FloodWait on the second video's send, in the middle of a two-video upload, is waited out by the sender and the batch finishes. A send whose answer is lost is found again without a second message. Both run Archive X's own code on the fake Telegram in Python and Rust, and the sender's waits and the transfer timer's flood count are compared too. The routes left in step 6 read the live Telegram client or Python's memory and wait for step 1; the transfer with the orientation prefilter (step 7's second scenario) is next, and needs the fakes to read a channel oldest first.
   - Batch 4 done (see the log): one long-lived Rust process (`ax-server tool serve`) takes Python's hand-overs, so a write costs a line on a pipe, not a process start.
2. ~~**Migrations:** the 42 `_migrate_*` / `ensure_*` steps, one test per step:~~ Done (see the log, two batches):
   - run each old database through Python and through Rust, then compare the schema and every row;
   - for a step no old database covers, "age" a fresh database by removing what that step adds.
   - Batch 1 done (see the log): `ax_db::upgrade`, every opening step of Python's `Database()` in its order, its statements read out of the Python functions (`schema/upgrade.json`), and `tools/parity/check_db_upgrade.py`, 37 aged cases compared with Python on Linux and Windows. Batch 2 done: the moves of rows and preview folders keyed on a raw positive channel id (`repair_legacy_channel_peer_ids`, `rekey_legacy_channel_rows`), with the folder moves undone when the upgrade fails, and the log lines the opening writes; 41 cases, the player cache compared too. Nothing is refused any more.
   - Engine-owned `ensure_*` steps that run when their engine first starts, not when the database opens (the performer gallery, automation, collection, face clustering, caption sync and the like), move with their engines.
3. ~~**Legacy repairs** with a "done" marker~~ Done (see the log). Checked first and changed: the 30 s of `transfer_source_rows` is gone (0.3 s on a settled 40,000-video library); its step is a safety net for moves an older build or an interruption left half done, so it keeps running, and a test makes sure a settled library is not written to; the other two repairs already have markers. Then ported: `ax_db::upgrade::legacy_repairs` is `Database.run_legacy_repairs` (the delivery-history reconcile, the peer-id repair with the reconcile again, the transfer-source repair and the registry pass), as `ax-server tool db-legacy-repairs`, compared with Python by `tools/parity/check_legacy_repairs.py` (14 cases, Linux and Windows). Like the opening steps it is a library the app does not run yet: it takes over when Rust opens the database.
4. ~~**Settings and secrets:**~~ Done, except what moved to Phase 7 (below):
   - `/api/settings/*` and `/api/upload-policy`; the four GET pages that only read settings are done (read-only, handed to Python whenever its read would write; see the log). Part 1 done (see the log): the `settings` table is Rust's, `set_setting` and Python's other runtime writes hand their rows over, so the write routes can move. Part 2 done (see the log): `POST /api/settings/experience` is saved by Rust. The other write routes stay Python's for now, each for a reason the log gives (an engine, the sealed secrets, Python's own log or host), and `/api/settings/telegram` and `/api/upload-policy` read live Telegram state (Phase 4);
   - ~~`/internal/content-mode` is no longer needed~~ (done with Auth step 5).
   - Moved to Phase 7: the provider keys read from the vault by Rust, and the end of `/internal/provider-keys`. That route says where the running backend's data, database and vault are and which page the desktop window opens on. These are facts of the Python process: the launcher gives the backend `ARCHIVE_X_DATA_DIR`, the tools folder, the landing page and extra variables that the front door does not get, and the backend's own app folder decides the default data folder. Worked out separately by the front door, they could name another folder than the one the backend writes. The route is retired when Rust launches the app and owns its configuration (`ax-config`, already compared with Python at every start). Step 4 is otherwise done.
5. ~~**Auth:**~~ Done (five steps, below). Rust issues the desktop session cookie as well as checking it; `content_guard` and content mode are fully in Rust. In steps, because `web_sessions` gets one writer (rule 5) and Python must still run on its own (its tests, and without the front door):
   1. ~~Python's `SessionStore` treats the table as the authority on every lookup, so a session another process ends ends in Python too (its memory copy used to keep it alive).~~ Done (see the log).
   2. ~~Rust issues the desktop start-up session (`/desktop/session`, the launch-secret handoff).~~ Done (see the log).
   3. ~~Rust answers `/login`, `/logout` and `/api/auth/open`, with its own failed-attempt limiter and the same cookie attributes.~~ Done (see the log).
   4. ~~Session refresh (the front door's touch) and the password-change cases (`/api/auth/setup`, `POST /api/settings/weblogin` end every session); then `web_sessions` moves to Rust in the ownership list, and Python's session writes run only without the front door.~~ Done (see the log). The two password routes stay Python's (they write the sealed credentials, a `settings` change); the sessions they end are ended by Rust.
   5. ~~The SFW / NSFW mode is read from `settings` by Rust, and the "Not found" guard for the other mode's items runs in the front door for every path, so `/internal/content-mode` is no longer needed.~~ Done (see the log). Python keeps its own guard for the backend used without the front door.
6. ~~**Remaining read routes** with no engine behind them:~~ Done: the rest of `routes_library`, `routes_entities`, `routes_entity_pages`, `routes_tags_logs`, `routes_experience`, and the read parts of `routes_system`. Batch 1 done (video lookup, mapping locks and history, the library summary; see the log). Batch 2 done (the missing-gender count and the library health report; see the log). Batch 3 done (the People page's performer search and the faces of one photo; see the log). Batch 4 done (face crop pictures and the photo scan status; see the log). Batch 5 done (the provider scene totals of performers and studios; see the log). Batch 6 done (metadata provenance, with an SFW fix in Python, and the experience settings; see the log). Batch 7 done (the related videos of a video; see the log). Batch 8 done (the similar performers of a performer; see the log). Batch 9 done (the cross-channel duplicate review; see the log). Batch 10 done (the performer duplicate review, with an SFW fix in Python; see the log). Batch 11 done (the entity lookup of the detail pages; see the log). Batch 12 done (the review of earlier filename auto-matches; see the log). Batch 13 done (the suggested videos of performer and studio pages; see the log). Batch 14 done (the photo page's search and filters; see the log). Batch 15 done (the scene match review; see the log). Batch 16 done (the searches of the Videos, Performers, Studios and Tags lists; see the log). Batch 17 done (the channel marks, a channel's edit data, the local-folder worker setting and the snapshot suggestions, with the parity harness now reading every route from the running app; see the log). Batch 18 done (the movies and shows of a set of videos, with an SFW fix in Python, and the airing calendar; see the log). Batch 19 done (the Movies & Shows review list, with Python's file-name reading ported to `ax-core`; see the log). Batch 20 done (the thumbnail indexer's status; see the log). Batch 21 done (the pictures of performers and studios), which ends the step: every GET route of these files was looked at, and what still goes to Python is listed in the log's "Read routes still answered by Python, and why", each with what unblocks it.
7. ~~**Hot-query plan test:** every query Rust runs on `media`, `telegram_document_*` and `jobs` gets an `EXPLAIN QUERY PLAN` check that it uses an index (lesson 7b).~~ Done (`crates/ax-db/tests/hot_query_plans.rs`). It found two jobs reads with no index, and Python's schema gained both indexes (see the log).

### Phase 3: jobs and supervision (3–4 weeks)

1. **`ax-jobs` manager loops:**
   - worker lanes, pause/resume/cancel, the INTERRUPTED-on-restart rule and supervised children;
   - an `Engine` trait: `run(ctx) -> Result`, with `ctx.report`, `ctx.heartbeat`, `ctx.cancelled()` and `ctx.blocking(f)`, which heartbeats while `f` runs;
   - a `PythonEngine` adapter that calls back into Python through an internal route, so engines that have not moved still run under the Rust manager.
   - Batch 1 done (see the log): the INTERRUPTED-on-restart rule, `ax_jobs::recovery::startup` (Python's start-up scan and the start of `JobManager.start`), recorded from Python and replayed. Like the opening steps it is a library the app does not run yet: it runs when the Rust manager starts the jobs.
   - Batch 2 done (see the log): the operator's controls, `ax_jobs::controls` (pause, resume, recover, stop, the watchdog's force-stop, skip), with the manager's in-memory control state and what the running manager still has to do returned as effects.
   - Batch 3 done (see the log): the lifecycle monitor, `ax_jobs::lifecycle` (one pass of `_watch_job_lifecycle`: stops closed or escalated, execution leases renewed and recovered, Telegram Transfer jobs settled from their runner), and the supervision of child jobs, `ax_jobs::supervision`.
   - Batch 4 done (see the log): how a job runs, `ax_jobs::execution`: the worker's admission, the checks before a run, its execution and lanes, a pause before the engine, the start, what came of the engine (completed, with errors, skipped, stopped, retried, failed, an isolated worker's result) and the cleanup, as steps between the waits the Rust manager does.
   - Batch 5 done (see the log): how work reaches the queue, `ax_jobs::queueing`: `submit` (identical background work joined into the job already there), the queue's order and its limit, the work held until the queue starts, a job queued again once its wait is over, and whether a kind of work is already busy.
   - Wiring batch W1 done (see the log): the `PythonEngine` adapter, both ends. On the Python side, `jobs/engine_host.py` with the routes `/internal/engine/run`, `advance`, `events` and `control` (only the front door may call them, and only with `ARCHIVE_X_RUST_JOBS=1`, when the backend keeps its `JobManager` for what engines lean on but never starts its worker, lifecycle watch or start-up recovery). On the Rust side, `ax_jobs::python_engine::drive` over an `EngineLink`. A run is a conversation in `_run_locked_impl`'s order: the host takes the job's slots in Python's resource manager and governor (they stay Python's while playback and Telegram do), the manager writes the start and says go, the host runs the engine and tells what came of it, the manager settles the job and says settled, the host drains the pipeline and lets the slots go. The operator's controls are the manager's and are pushed to the host; a skip an engine consumes comes back. A host that goes away leaves the run lost, for the next start's recovery. Then W2: the manager's loops in ax-server, over `execution`, `queueing`, `controls`, `lifecycle` and the watchdog supervisor, with an `EngineLink` over the front door's backend connection, the hosts of steps 4 and 5, and the switch that starts the backend with `ARCHIVE_X_RUST_JOBS=1`.
   - Wiring batch W2a done (see the log): the running manager, `ax_jobs::manager::JobManager`. Its start (start-up recovery in one transaction, then the queue), its worker (the next job, admission, a run per job admitted, a full lane tried again every half-second), a run (begin, the gate and the wait while paused, the start, the controls pushed, the engine through `drive`, the end), the lifecycle monitor every half-second, the operator's controls (each pushed to the host), the effects done as Python's manager does them, and the stop (lanes drained, an operator's Stop kept, every run ended on the host and waited for, the clean-shutdown marker last). The log and the Media Manager runner stay the backend's (`Sink`). The host's control gained `abort` (a run's task cancelled) and `terminate` (an isolated worker ended). Then W2b and W2c: ax-server's `EngineLink` over the backend connection, a `Sink` over the backend, the hosts of steps 4 and 5, and the switch that starts the backend with `ARCHIVE_X_RUST_JOBS=1`, Python's manager staying the fallback.
   - Wiring batch W2b done (see the log): the job watchdog and the backup schedule run in the Rust manager. The watchdog has an evaluation loop over the supervisor (`run_once`), a loop heartbeat, an independent monitor on its own thread that enforces the grace and restarts a stuck evaluation loop, and a stall guard. The engines still beat their clocks on the backend, so the backend's `WatchFeed` carries each beat, failure and registration to the supervisor (`/internal/engine/watch`, read once a second) with the pipelines, isolated workers, supervised children and Telegram. A run's clock is the manager's. The backup schedule queues one backup a day at the set local minute. Next: W2c, ax-server's `EngineLink` over the backend connection, a `Sink` over the backend, the hosts of steps 4 and 5, and the switch that starts the backend with `ARCHIVE_X_RUST_JOBS=1`, Python's manager staying the fallback.
   - Wiring batch W2c done (see the log): the front door runs the manager. Switched on with `ARCHIVE_X_RUST_JOBS=1` in the desktop launcher's environment (off by default), which starts the backend with the switch and the front door with `--rust-jobs`, and only when there is a front door. The front door claims the jobs (`/internal/engine/claim`: the database, the launch id, the temporary folders), opens the database and starts the manager; a backend that is never claimed within 60 s, or whose jobs are given back because the manager could not start (`/internal/engine/release`), starts its own `JobManager` as before. Over the front door's connection to the backend: the manager's `EngineLink` (a start never sent twice), its `Sink` (the event log, in order and without the manager waiting for it, and the Media Manager runner, its state read every half-second and its pause, resume and stop asked for), and the requests: what the backend's engines and routes ask of the manager (a job submitted, pause all, a job's pause, resume, recovery, skip or stop) are read with a long poll and done in order, and each one a caller waits for is answered. A caller on a worker thread waits for the answer; one on the event loop sends it and goes on, except the routes that answer with the state reached (stop, recover). Next: W2d, the hosts of steps 4 and 5 (the job routes, `/api/status`, `/api/bootstrap`, `/api/watchdogs`, `/api/diagnostics/*` answered by the front door from the manager it runs), then the switch on by default.
   - Wiring batch W2d, part 1 done (see the log): the job controls are answered by the front door while it runs the jobs. `POST /api/jobs`, `GET /api/jobs/recovery` and `/api/jobs/pipelines`, and a job's retry, pause, resume, recover, skip-current and cancel are `ax_jobs::job_routes` over a host in ax-server (`jobs_routes.rs`): the rows, the journal and the maintenance settings on the front door's own connection, the controls the manager's, and what only the backend knows asked of it (the pipelines, whether a folder may be uploaded from, the Media Manager runner). Before the backend gives the jobs, and when it keeps them, the routes stay its. The journal's numbering moved into its insert, in Rust and Python, since two connections now write it. Next, part 2: the job routes still answered by the backend (the resource controls, the scan starters, the Media Manager and Telegram Transfer routes), then `/api/status`, `/api/bootstrap`, `/api/watchdogs` and `/api/diagnostics/*`, then the switch on by default.
   - Wiring batch W2d, part 2 done (see the log): `GET /api/status`, `/api/bootstrap`, `/api/watchdogs` and `/api/diagnostics/summary` are answered by the front door while it runs the jobs, since they read the manager, which the backend then does not run (the backend's watchdog has the runs registered but its evaluation loop does not run, so their states are not evaluated and its monitor's clocks stand still; its queue and lanes stand still too). They are `ax_jobs::status_routes` and `ax_jobs::diag_routes` over a host in ax-server (`jobs_status.rs`): the jobs, their dependencies, the channels' ratings and the mode read by `ax_jobs::job_rows`, the watchdogs, the pause, the queue and the drain the manager's, and what only the backend knows read from it in one call (`/internal/engine/status-parts`). When the mode the two read differs, the answer is the SFW one. The other job routes (the resource controls, the scan starters, the Media Manager, Telegram Transfer and lane routes, the Metadata & Assets preflight) and the other diagnostics routes (ignored errors, playback, its incidents, the metrics, the logs, the browser's reports) stay the backend's: they read its runtime objects and the database, never the manager's memory, and what they ask of the manager already reaches the front door's over the request poll. Next: the switch on by default.
   - The switch is on by default (see the log): the desktop launcher starts the backend with `ARCHIVE_X_RUST_JOBS=1` and the front door with `--rust-jobs` unless `ARCHIVE_X_RUST_JOBS=0` is in its environment (the backend and `ax-server` run on their own stay off unless asked). Before that, three gaps closed. What reads the backend's watchdog (a job's page, the runtime snapshot) gets the front door's view, sent every 2 s and shown while it is under 10 s old. The backend's watch for leaked slots counts the runs the front door started. And the exit: every way out (Exit app, the launcher's shutdown, the parent watch) first asks the manager to stop, with a `stop` request, while the backend still serves, so the engines' runs end over its calls and the manager writes the clean-shutdown marker, waited for up to 8 s; before, the manager stopped only on the front door's own Ctrl-C, which the launcher never sends, so no exit left the marker. The end-to-end check that found it (`tools/parity/run_rust_jobs.py`, in CI) also found that the backend refused the manager's `SUCCESS` lines (a job completed). The job tables move to "Written by the running app" in `crates/ax-db/OWNERSHIP.md`, shared with the backend's engines and with Python's manager as the fallback until the engines move. Phase 3 wiring is done.
   - The live updates (`/ws`, D11) done (see the log): while the front door runs the job manager it answers `/ws` itself (`jobs_ws.rs`), since Python built them from its own manager, which does not run then (its pause, queue and runs never moved; the watchdogs were the front door's view). The loop is Python's: every 0.25 s the session is looked at again (gone: closed with 4401), the status is made, shared with `/api/status` for 0.25 s per mode, and sent when it changed in more than the watchdog's heartbeat ages, or after 10 s as a heartbeat. A status that cannot be made closes it as an error (1011); the manager's stop closes it as a restart (1012), and the page connects again. A connection Python would refuse (no session, another site's origin, the desktop guard, a malformed handshake) still goes to the backend, which refuses it and logs why.
2. **Watchdogs** (`core/watchdogs.py`, 1,296 lines), with the same per-job-type policy table (heartbeat warn/timeout, progress timeout). Compared with Python on recorded event sequences.
   - Batch 1 done (see the log): the clocks, `ax_jobs::watchdog` (the policy of each job type, the registry's heartbeat, progress, failure, recovery and health states) and what the watchdog reads off a job (a legitimate wait, a live blocking call, the parent, a live execution, a job waiting for the operator).
   - Batch 2 done (see the log): the supervisor, `ax_jobs::watchdog_supervisor`: one pass of the evaluation loop (alerts, the transfer runner's safe stop, an isolated worker that ended, the grace before an unhealthy job is stopped), one pass of the independent monitor (the same grace from its own clock, the restart of a stuck evaluation loop), parents kept alive by their live children, and the snapshot. This ends step 2; the event loop's stall guard is the Rust runtime's own.
3. **Governor and resource manager runtime.** Their decisions are already ported (`governor_policy`, `resource_policy`); add the waiting, the timers and the semaphores.
   - Batch 1 done (see the log): the two decision ports caught up with Python's stalled-playback rule. A playback stream that has delivered nothing for 45 s no longer holds background work, the checkpoint or the service slot back (`ResourcePolicy::playback_stalled`), and the governor's `stall_probe` lets its file, range and fingerprint slots through for the same stream. The runtime that sets the probe when playback starts comes with the waiting.
   - Batch 2 done (see the log): the resource manager's waiting, `ax_jobs::resource_runtime`: background slots, the checkpoint, the service slot and the wait for interactive playback to clear, each looking again on every change and, while a stream may stall, every 5 s; the 8 s expiry of the UI's playback heartbeat; the leaked-slot release; and every call into the governor (pause, playback policy, playback start and end, the stall probe). The governor's own waiting is next.
   - Batch 3 done (see the log): the governor's waiting, `ax_jobs::governor_runtime`: every `telegram_*_slot` (RPC, playback RPC, upload, file, range, playback range, fingerprint, transfer) as a future that resolves to a guard, with Python's three kinds of wait kept (conditions woken by a change, polling sleeps, sleeps for a known time), the spacing between requests and the transfer and fingerprint permits now in the policy, and the resource manager talking to it through `GovernorLink`. This ends step 3.
4. **Routes:** `routes_jobs`, the job parts of `routes_system`, `/api/status`, `/api/bootstrap`, `/api/watchdogs`, `/api/diagnostics/*`.
   - These routes read the running manager's memory, so like the rest of Phase 3 they are ported as handlers over a trait the Rust manager implements, and served when it runs the jobs.
   - Batch 1 done (see the log): the job controls, `ax_jobs::job_routes`: `POST /api/jobs`, retry, pause, resume, recover, skip-current, cancel, and the recovery and pipeline reads. Batch 2 done: the resource controls, `GET` and `POST /api/operations/resources`. Batch 3 done: the scan starters, `/api/suggestions/scan` and `/api/metadata/sync`. Batch 4 done: the Media Manager routes. Batch 5 done: the Telegram Transfer Manager's start, console, input, stop and photo folder scan. Batch 6 done: the transfer lanes (with `core/job_mode.py`, and an SFW fix in Python) and the Metadata & Assets preflight. Every route of `routes_jobs.py` is now ported. Batch 7 done: `GET /api/status`, `ax_jobs::status_routes` (with an SFW fix in Python: an open video's name in the Active Jobs list). Batch 8 done: `GET /api/bootstrap`, in the same module. Batch 9 (Python, ahead of the port): the diagnostics routes kept apart by mode. In SFW the summary, the watchdogs, the playback diagnostics, the play status and the ignored errors no longer show the other mode's tasks or text that can name an adult file; `/api/status` follows for the children's operations, in Python and Rust. The `/api/diagnostics/*` handlers are thin calls into `diagnostics.py` and `observability.py`, so they move with step 5.
5. **Diagnostics and log bundle** (`log_bundle.py`, `diagnostics.py`, `observability.py`, `issue_digest.py`). The bundle format stays the same, so log analysis keeps working.
   - Batch 1 done (see the log): the in-memory diagnostic ledger, `core/observability.py`, as `ax_diag::observability` in the new `ax-diag` crate. Batch 2a (Python, ahead of the port): the issue digest and the assistant's log, job and diagnostics tools kept apart by mode; in SFW they name problems and count them but show no log, job or event text. Batch 2b: the assistant's notebook and conversations kept apart by mode, in Python and Rust. Batch 2c: the issue digest, `core/issue_digest.py`, as `ax_diag::issue_digest` (the host reads the log events, the failed jobs and the ignored errors and passes them in; a time written in a rarer ISO form is left to Python). Batch 3a: the report-making parts of `diagnostics.py` as `ax_diag::diagnostics` (the `<REDACTED>` rules, the event-stream tail across the rotated files, the correlation index, the browser telemetry merge). Batch 3b: the event writer, `record_event` and its rotation, as `event_item`, `event_line` and `EventStream`. Batch 4: the log bundle, `core/log_bundle.py`, as `ax_diag::log_bundle`; the bundle format stays the same (the same file names and order, the same README and manifest, the same redaction, the same size limits). Batch 5a: the diagnostics routes of `routes_system.py` and `/api/watchdogs` as `ax_jobs::diag_routes`, over a `DiagnosticsHost` that the host builds from these pieces (the summary with its 3 s cache per mode, the playback report and incident, the metrics and their download, the logs, the browser report); each mode sees only its own tasks, and SFW none of the text. Batch 5b: the summary's Telegram Transfer and Content Automation areas as `ax_diag::areas` (`telegram_transfer`, `content_automation`, over an `AreaHost` for the job rows, the counts and the event tail; an error keeps what was gathered and names the exception as Python does). The Metadata & Assets area stays with the host until the pipeline's `progress_snapshot` is ported. Batch 5c: the diagnostic report, `collect_diagnostics` and `render_diagnostics_html` of `ai/ai_evidence.py`, as `ax_diag::report` (the items, the launch scope, the redaction, the trimming to the budget, the page), with the two report downloads of `routes_tags_logs.py` (refused in SFW; a report that times out or fails is a short record of why). Batch 5d: what goes into the support bundle, `system_text` and `collect_extras` of `core/log_bundle.py` (over an `ExtrasHost`; a part that fails is a line in `collection-errors.txt`), and the `logs.zip` download as `log_bundle::logs_zip` (refused in SFW; saving to the Downloads folder only from this PC). Batch 5e: the pipeline's `progress_snapshot` as `ax_diag::metadata_progress` and the last area, `metadata_assets_diagnostics`, as `ax_diag::areas::metadata_assets`. Batch 5f: the runtime facts, `_process_topology` (the PowerShell rows of the processes and the player port's owners, the source files' hashes, the loaded Telegram modules) with its 15 s cache, `collect_environment` and `write_runtime_snapshot`, as `ax_diag::runtime` (the host reads the system; the first ask always makes a topology, where Python's cache answers an empty one in the first 15 s after the machine starts). The porting of step 5 is complete: every function of `diagnostics.py`, `observability.py`, `issue_digest.py`, `log_bundle.py` and the report is in Rust. What is left is the host wiring (a `DiagnosticsHost`, `AreaHost`, `ReportHost`, `ExtrasHost` and `BundleRoutes` over the server's database, event stream and files). Like step 4's routes, these read the running job manager's memory, so they are served when the Rust manager runs the jobs, at its cut-over, not before.

### Phase 4: Telegram and the transfer family (5–7 weeks, the critical path)

1. **`ax-telegram`:**
   - the client chosen in D2, behind the `TelegramApi` trait;
   - the encrypted session file (the user signs in once after the upgrade);
   - `governed_client` and `client_policy` on the governor, so it stays the only FloodWait gate;
   - capabilities (Premium limits).
2. **Registry and ranges:**
   - `telegram_registry`, `telegram_identity` (and its migration);
   - `aligned_telegram_range`, `telegram_range_transport`, `telegram_media_range_resource`;
   - Batch 1 done (see the log): `aligned_telegram_range` as `ax_telegram::range`, over `TelegramApi`: the precise requests, FloodWait (one waited, two when scoped to the message; slept or noted by the governor through `RangePacing`), one refresh of an expired file reference, the clipping at the end of the file. Recorded from Python's own function on the fake Telegram and replayed on the Rust one. The shared read cache, the governor's download lanes and slots, the DC move and the CDN fallback are not in it (their own units, or the real client's).
   - `scan_range_cache`, `channel_sync`, `channel_index_state`.
   - Batch 2 done (see the log): `scan_range_cache` as `ax_telegram::range_cache::RangeCache`, one value the app owns instead of module globals: the bounded memory cache (least recently used files first, a file's own limit, 15 minutes), claims of missing parts with a waiter, the pins of a scan in a temporary folder. Recorded from Python with small limits and a clock the case moves, and replayed operation by operation.
   - Batch 3 done (see the log): the read's use of that cache (`cache_policy`): `Caller` answers a whole hit, `Coalesce` claims and fetches only the missing parts, waits for another reader's overlapping part and stores every answer. Recorded from Python on the fake Telegram with a cache already holding some ranges.
3. **Delivery:**
   - `delivery_ledger` (1,359 lines);
   - `delivery_pipeline`, `safe_message_move`;
   - `telegram_sender` (2,238 lines), including the cover repair and the fix for "Telegram did not persist the repaired custom cover";
   - `transfer_manager`, `transfer_progress`, `transfer_timing`.
4. **Uploads:**
   - `uploader` (2,474 lines);
   - `local_upload_bridge`, `local_scanner`, `local_videos`;
   - `photo_uploader`, `upload_limits`, `split_files`;
   - `size_optimizer` (the async encode loop on top of the maths already ported).
5. **Media manager:**
   - `mm_vertical_mover` (3,202 lines; Telegram→Telegram transfers);
   - `mm_vertical_archiver`, `mm_smart_router`, `mm_channel_organizer`, `mm_duplicate_finder`, `mm_thumbnail_engine`;
   - `runner`, `telegram_media_manager`.
   - First flatten the `exec()`-joined fragments in Python, so their behaviour can be recorded.
6. **Routes:** `routes_telegram`, `routes_local`, `routes_media`, and the media-manager routes.
7. **Recorded scenarios through the fake Telegram:**
   - ~~upload with deletion of the verified source;~~ done (batch 92: the `real` cases of `gen_uploader_send_vectors.py`);
   - transfer with the orientation prefilter;
   - ~~FloodWait in the middle of a batch;~~ done (batch 93, with a send whose answer is lost);
   - a cancel in the middle of a remux;
   - restart with jobs INTERRUPTED and then resumed;
   - a 2 GB+ file split.

### Phase 5: playback, thumbnails and previews (4–6 weeks)

1. **`ax-playback`:**
   - `stream_server.py` (5,593 lines): 512 KiB segments, a sparse disk cache, read-ahead behind the playhead, and a priority scheduler that cancels stale reads on seek;
   - `qos`, `performance`, `algorithms`, `tracks`, `captions` (D13);
   - `media_tools`, `playback_index_cache`, `internal_media`.
   - Byte replay is not enough here. Add timed scenario tests: a sequential read, a seek, two seeks at once, a cache hit and a miss, and a stream while an upload runs.
2. **Thumbnails, previews and snapshots:**
   - `thumbnail_cache` (1,625 lines), `preview_prefetch` (2,108), `preview_resolver`;
   - `snapshot_cache`, `image_derivatives`, `imaging`, `photo_cache`, `photo_reconcile`, `photo_channel_scanner`;
   - `asset_prefetch`, `missing_images`.
   - Compare the images with Python's by size and by a perceptual-hash distance, not byte for byte (the encoders differ).
3. **Routes:**
   - `routes_playback`, `routes_playback_compat`, `routes_tracks`, `routes_content`;
   - `/stream/{telegram channel}/{message}`;
   - VLC launcher, or remove it (D-decision at that time).

### Phase 6: metadata, faces, automation, AI, collection (5–7 weeks)

1. **`ax-metadata`:**
   - `providers` (3,362 lines) with the cache rules (30 days for hits, 7 for misses, refused keys never cached);
   - `matching`, `filename_matching`, `screen_ids`, `suggestions`, `pipeline`, `reviews`, `auto_match_review`, `release_names`, `performer_similarity`, `perceptual`;
   - the Stremio add-on client and its runtime supervisor;
   - `metadata_channel_pipeline` (2,618 lines), `metadata_sync`, `metadata_assets`;
   - `entity_identity`, `entity_data`, `page_enricher`, `screen_identify`.
   - Record real provider answers once and replay them in tests. Tests never call the providers.
2. **Faces and image analysis** (on `ax-faces` and `ort`):
   - `arcface`, `photo_face_clustering`, `snapshot_identity`, `performer_snapshot_faces`, `performer_smart_crop`;
   - `content_detector`, `photo_look_tags`, `photo_content_tags`;
   - performer and studio galleries and image sync, duplicate audits.
3. **`ax-automation`:** `automation.py` (4,314 lines), `torrent_engine` (2,246), `rss`, `qbittorrent_supervisor`; the collection engine, its rules and its worker.
4. **AI:** the assistant loop, tools, evidence, the local runtime supervisor, model setup and downloads (persistence, safety and knowledge are already done).
5. **Routes:** `routes_screen` (45, the largest), `routes_metadata_assets`, `routes_ai`, `routes_automation`, `routes_collection`, and the rest of `routes_entities`.

### Phase 7: cut-over and removal (2 weeks)

1. Parity harness: every route answered by Rust, and the proxy fallback count is 0 over a full run in both modes.
2. `ax-server` runs alone:
   - it prints the ready line itself;
   - `launcher-core` starts only it;
   - the `--upstream` proxy and `/internal/*` are removed.
   - the paths, provider keys and desktop landing that `/internal/provider-keys` gives today come from `ax-config` and the sealed vault (moved here from Phase 2 step 4).
3. **Upgrade test on Windows** from the last Python release, using a copy of a real data folder:
   - library, favourites, resume points, settings, backups and local folders are all present;
   - the old Telegram session is deleted only after the new sign-in works;
   - SFW mode shows nothing from NSFW.
4. Remove `telegram_archive/`, `packaging/backend`, `pyproject.toml`, `requirements.txt`, the PyInstaller steps in `desktop.yml`, and the Python CI jobs. Keep the parity fixtures as Rust test data.
5. Measure and compare with the last Python release: installer size, cold start, memory after an hour of browsing, memory during a 4 GB upload, and exit time.
6. Release as a major version, only on your "push to main and release".

**Total: about 24–33 weeks.** Phases 4 and 5 are the critical path. Read routes inside a phase can be done in parallel by separate sessions.

---

## 6. Mechanics while both backends run

### 6.1 Per-unit routine

1. Pick the unit and add a row "in progress" to the log.
2. Record Python:
   - routes: add cases to the parity corpus (`queries.txt`, `writes.json`);
   - functions: a `tools/parity/gen_*_vectors.py` script, so CI notices when Python changes.
3. Write the Rust and register its native-route name.
4. Check:
   - parity in SFW and NSFW mode;
   - the leak test;
   - deliberate breakages of the Rust code must be caught by the tests (the method used so far, see the log);
   - `cargo test`.
5. Switch it on by default on the dev branch, and update the log.

### 6.2 Engines during the overlap

An engine moves as a whole: its job type is registered with a Rust `Engine` instead of the `PythonEngine` adapter. The job row, journal, checkpoint and progress events are the same, so the web app's job pages do not change. Rollback is the switch: turn the engine's name off and Python runs that job type again.

### 6.3 Table ownership

The order follows the phases:

1. settings and secrets;
2. entities, tags and the library views;
3. jobs, journals, leases and checkpoints;
4. the Telegram registry, delivery ledger and media rows;
5. playback caches and thumbnails;
6. metadata, faces, automation and collection.

While Python still owns a table, Rust only reads it. While Rust owns a table, Python writes to it only through an internal Rust route.

### 6.4 Live events

`/ws` sends a status snapshot (jobs, transfers, playback) built from the engines' in-memory state, not a stream of events. It stays in Python until the jobs and transfers move (Phase 3). Then `ax-server` builds the same snapshot from the Rust engines through a `tokio::sync::watch` channel. The message shapes are kept, and the web app's tests cover them.

---

## 7. Risks

| Risk | Effect | What reduces it |
|---|---|---|
| The Telegram client cannot match Telethon (large uploads, file references, CDN) | Phase 4 slips, or a feature is lost | Spike both clients first (Phase 0). The fake Telegram keeps the rest of the work moving. |
| Playback timing differs (stutter, slow seeks) | Visible on the first play | Timed scenario tests; switch per route; compare on your machine before default-on |
| Migrations from old databases | An upgrading user loses data | Real old databases (Phase 0.4); a backup is taken automatically before the first Rust start |
| Two writers on one table during the overlap | Lost updates, lock waits | Ownership list with a test (D12) |
| Windows-only code that was never run (DPAPI, `LockFileEx`, job objects) | Start-up failure on Windows only | The `front-door-windows` CI job runs those tests; the upgrade test in Phase 7 runs on Windows |
| Image output differs slightly | Thumbnails look different, or caches are regenerated | Compare by perceptual hash; keep the existing cache files valid |
| Size of `routes_screen`, `automation`, `stream_server` | Long units that are hard to review | Split each into its own small routes and engines first, in Python, under the existing tests |
| Behaviour Python has by accident (latent bugs found while recording) | A faithful port copies the bug | Keep the bug during the port and fix it afterwards as a separate change (the method used so far) |

---

## 8. Done criteria

- No request reaches Python, and the installer contains no Python.
- Parity: 100% in both modes. The leak test covers every GET route and passes.
- Rust tests cover what the 1,319 Python tests covered (each Python test file is mapped to its Rust tests in the log).
- The upgrade from the last Python release keeps everything on a real Windows data folder; Telegram needs one sign-in.
- Start-up is no slower than 30.12.35, exit takes under 5 s, and memory stays flat over a long session.

---

## 9. Next steps

1. Phase 0.1, the Telegram spike. This needs a test account; I cannot sign in from a cloud session.
2. Phase 0.3, route statistics in the log bundle. Small, and settles the 154 routes the text search could not find.
3. Phase 1 is done on the dev branch: backups, the `ax-config` comparison, the AI notebook reads, and the ownership list (see the log).
