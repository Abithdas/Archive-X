# Archive X: Rust side of the backend migration

See `docs/plan.md`, section 6. These crates are members of the single Cargo workspace at the repository root (with the desktop crates); build and test from the root.

## ax-server (phase 2: the front door)

Serves the built web app (`apps/web/dist`) itself and forwards every other request to the Python backend, so route groups
can move to Rust one at a time.

```bash
cargo test -p ax-server          # config, static files, proxying, WebSocket, streaming, connection reuse, native routes
cargo build --release -p ax-server   # about 4 MB
ARCHIVE_X_PROXY_KEY=<random secret, 16+ chars> \
  target/release/ax-server --listen 0.0.0.0:8443 --upstream 127.0.0.1:18443 --dist apps/web/dist \
  --cert <data>/auth/cert/cert.pem --key <data>/auth/cert/key.pem
```

Start the Python backend on the private port with the **same secret**:

```bash
ARCHIVE_X_PROXY_KEY=<same secret> TELEGRAM_ARCHIVE_HOST=127.0.0.1 TELEGRAM_ARCHIVE_PORT=18443 python -m telegram_archive
```

How it behaves:

- **Static files** come from `--dist` with the same cache rules and security headers as the Python server, plus gzip and
  ETag/304, but only for what is certainly the front door's: a file that exists in the web folder, or one of the app's own pages
  (`/`, `/photos`, `/videos`, `/performers`, `/studios`, `/watch`, `/operations`, `/transfers`, `/settings`, `/ai`, `/people`,
  `/login`). Everything else goes to Python, which decides: it has routes this server has never heard of (for example
  `/stream-cached/...`, found by the parity harness). Paths under `api`, `stream`, `static`, `ws`, `desktop`, `health`,
  `hls`, `app-next`, `test-bridge`, `openapi.json`, `docs` and `redoc` always go to Python.
- **Limits.** A client has 30 s to send its request headers (this also ends idle keep-alive connections), 10 s for the TLS
  handshake; at most 2048 connections; on shutdown requests in flight get 10 s to finish. HTTP/2 is used only when TLS
  negotiated it.
- **Client address.** Python only sees connections from the front door, so the front door sends the real address in
  `X-Archive-X-Peer`, signed with `X-Archive-X-Proxy-Key` (the shared secret). Python's `TrustedProxyMiddleware`
  (`telegram_archive/core/http_middleware.py`) then restores `request.client`; any `X-Forwarded-For` or peer headers a client
  sends itself are removed. This keeps the "only from this PC" checks (first-run setup, folder picker, test bridge) working.
- **The backend must be on this machine**: `--upstream` is refused unless it is a loopback address, because the proxy accepts
  the backend's self-signed certificate. Use `--upstream-plain` when the backend speaks plain HTTP (desktop mode).
- Responses are streamed, never buffered; WebSocket and other Upgrade requests are tunnelled; idle backend connections are
  kept and reused.

## ax-telegram (Phase 0.2: the Telegram trait and the fake Telegram)

`ax_telegram::TelegramApi` is the one way Rust code reaches Telegram: the calls Archive X makes through Telethon today (the account, a
channel, messages by id, a history page, send, edit, forward, delete, and a precise `upload.getFile` range), answering a result or one of
Telegram's errors (`TelegramError`). A FloodWait goes back to the caller: only the governor decides how long to wait.

`ax_telegram::fake::FakeTelegram` implements it over a world in memory, and `tools/tests/fake_telegram.py` is the same fake for Python
tests (with Telethon's own types and errors, so Archive X's code runs on it unpatched). Both read the same JSON world:

```json
{"channels": [{"id": -1001000000001, "title": "Source", "messages": [
   {"id": 10, "text": "caption", "document": {"id": 7001, "name": "a.mp4", "mime": "video/mp4", "size": 3000000,
                                             "video": {"w": 1280, "h": 720, "duration": 30.0}}}]}],
 "reference_lifetime": 3,
 "faults": [{"method": "send_file", "call": 1, "error": "flood_wait", "seconds": 30}]}
```

A document's bytes are computed from its id and the offset (`fake::byte_at`), so a 4 GB file costs nothing. `get_file` takes precise
ranges only (`check_precise`), and a file reference expires after `reference_lifetime` reads. A fault is raised on the N-th call of its
method.

The first unit on top of it is `ax_telegram::range::fetch_aligned_range`, the shared byte-range read of `core/aligned_telegram_range.py`
(precise requests, FloodWait through the caller's `RangePacing`, one refresh of an expired file reference). `gen_range_vectors.py` records
Python's own function on the Python fake and `tests/range.rs` replays it on the Rust fake.
`ax_telegram::range_cache::RangeCache` is the read cache they share (`core/scan_range_cache.py`): bounded memory, claims of missing
parts, and the pins of a scan; `gen_range_cache_vectors.py` records Python's and `tests/range_cache.rs` replays it.
`ax_telegram::transport::RangeSource` is the reader of one file built on both (`core/telegram_range_transport.py`): blocks, retries,
the fingerprint lane; `gen_range_transport_vectors.py` records Python's and `tests/transport.rs` replays it.
`ax_telegram::channels` holds the marked peer ids, the channel index's freshness and a channel sync's checks; `gen_channel_helpers_vectors.py`
records Python's and `tests/channel_helpers.rs` replays it.
`ax_telegram::media_range::MediaRangeSource` is the media reader (`core/telegram_media_range_resource.py`): precise reads and whole-MiB
chunks; `gen_media_range_vectors.py` records Python's and `tests/media_range.rs` replays it.
`ax_telegram::move_cleanup` deletes the sources of verified moves (`telegram_registry.retry_pending_move_deletions`) on the rows of
`ax_db::telegram_registry`; `gen_telegram_registry_vectors.py` records both and `tests/move_cleanup.rs` replays the passes.
`ax_telegram::transfer` times and paces a transfer (`transfer_timing.py`, `transfer_progress.py`); `gen_transfer_vectors.py` records
Python's and `tests/transfer.rs` replays it.
`ax_telegram::safe_move` moves messages copy-first (`safe_message_move.py`), with the names of `ax_telegram::media_names`;
`gen_safe_move_vectors.py` records Python's and `tests/safe_move.rs` replays it.
`ax_telegram::limits` has the account tier and the upload size limits; `gen_upload_limits_vectors.py` records Python's and `tests/limits.rs` replays it.
`ax_telegram::split` reads, groups, maps and cuts split videos; `gen_split_files_vectors.py` records Python's and `tests/split.rs` replays it.
`ax_db::split_groups` stores, verifies and reads split uploads; `gen_split_groups_vectors.py` records Python's and `tests/split_groups.rs` replays it.
`ax_telegram::optimize` compresses a too-large video to the upload limit; `gen_size_optimizer_vectors.py` records Python's and `tests/optimize.rs` replays it.
`ax_db::upgrade::record_verified_delivery` and `mark_verified_transfer_source_hidden` write the delivery ledger once a post is verified; `check_delivery_ledger.py` compares them with Python through `ax-server tool db-deliveries`.
`ax_telegram::caption` renders a Telegram caption and `ax_telegram::send_settings` keeps Send to Telegram's settings and reads a video's caption fields; `gen_send_caption_vectors.py` records Python's and `tests/send_caption.rs` replays it.
`ax_telegram::local_videos` walks a local folder and keeps the index of its videos (`media` and `local_video_files` rows, a moved file keeping its row); `gen_local_videos_vectors.py` records Python's and `tests/local_videos.rs` replays it.
`ax_db::resource_state` sets a video's readiness states (and the Telegram registry's PREPARED mark once it is ready), and `ax_telegram::local_upload` carries a folder video's identity to its copy in a channel; `gen_local_upload_vectors.py` records Python's and `tests/local_upload.rs` replays it on Python's whole schema, triggers included.
`ax_telegram::local_scan` scans a local folder: its photos (a moved photo keeps its row), its videos through `local_videos`, and the folder's status; `gen_local_scan_vectors.py` records Python's and `tests/local_scan.rs` replays it.
`ax_telegram::photo_upload` is the local half of a photo upload: the photos of a folder in Python's order, what a folder holds, a photo's fingerprint and key, and how a name is compared with a document in the channel; `gen_photo_upload_vectors.py` records Python's and `tests/photo_upload.rs` replays it.
`ax_telegram::send_retry` holds the sender's retries (a short fault tried again after a growing pause, a FloodWait of up to 90 s waited out), the status said while Telegram finishes an upload, the ledger that lets a failed upload continue from its last good part, and the check that Telegram dropped an upload's parts; `gen_send_retry_vectors.py` records Python's on a fake clock and `tests/send_retry.rs` replays it on Tokio's paused one.
`ax_telegram::part_upload` sends a file in 512 KiB parts under one file id (`saveFilePart` up to 10 MiB, `saveBigFilePart` above), several parts at once within the governor's limit, each part tried again on its own, and continues a failed upload from its last good part through the ledger; `gen_part_upload_vectors.py` records Python's through the Python fake Telegram and `tests/part_upload.rs` replays it on the Rust one.

`ax_telegram::cover` gives a video its custom cover: the contact sheet uploaded (once for both its uses while Telegram accepts that), registered as a photo and attached, and Telegram must show it afterwards; it also finds the one message an upload made after a lost answer. `gen_cover_vectors.py` records Python's through the Python fake Telegram and `tests/cover.rs` replays it on the Rust one.

`ax_telegram::local_send` sends a local contact sheet, a local video with its cover set in the request that makes the message, and an existing video again with a cover; a lost answer is reconciled through the request's `random_id` and the saved watermark, and nothing counts as sent until Telegram shows the message and its cover. `ax_telegram::html` reads an HTML caption as Telethon does (the text and its entities in UTF-16 units). `gen_local_send_vectors.py` and `gen_html_vectors.py` record Python's; `tests/local_send.rs` and `tests/html.rs` replay them.

`ax_telegram::split_send` sends a video too large for one Telegram file as playable `name.partNN.ext` videos, one after the other, each read back by name and size; a part that fails takes the parts already posted with it. The split and each part's probe come from a `SplitTools`. `gen_split_send_vectors.py` records Python's; `tests/split_send.rs` replays it.

`ax_telegram::send_copy` gives an already-sent video its custom cover in place, and books a sent copy: the send log, the destination's Library row with the source's studios, tags and performers, its cached still, and what the Library ledger is asked to record (`ax_db::upgrade::record_verified_delivery` writes it); a copy sent before is recorded again unless the Library already shows it. `gen_send_copy_vectors.py` records Python's; `tests/send_copy.rs` replays it.

`ax_telegram::send_video` is Send to Telegram: an existing Telegram video sent to another channel by reference with Archive X's 36-frame contact sheet as its cover, the sheet sent after it as a document, both read back, and the copy booked; when either is not verified, the video sent is deleted again. Identification runs only when the caption needs a value the Library lacks. What the app does besides Telegram and the database comes from a `SendHost`. `gen_send_video_vectors.py` records Python's; `tests/send_video.rs` replays it.

`ax_telegram::delivery_pipeline` is the Telegram half of the delivery facade: a local video sent by the oversized-file policy (within the safe limit with its cover; above it skipped, split into verified volumes, or re-encoded by an `Optimizer` in a temporary folder), the contact sheet published, and the delivered pair or split read back and checked. `gen_delivery_vectors.py` records Python's; `tests/delivery_pipeline.rs` replays it.

`ax_telegram::delivery_assets` is the asset half: before a local video is sent, its still, contact sheet and 36 checked frames, and a manifest of its fingerprint, perceptual hash and staged playback index; once Telegram has it, the destination's file location kept and the index copied (or cloned from the source of a Telegram copy, or built again from the uploaded file) without downloading anything, with the fingerprint and probe on its row. The frames, index cache and fingerprints are an `AssetHost`. `gen_delivery_assets_vectors.py` records Python's; `tests/delivery_assets.rs` replays it.

Upload progress reaches the caller of each send in the delivery path: `progress` on `LocalVideo`, `SplitUpload` and `LocalDelivery`, and as an argument of `send_local_thumbnail_document` and `publish_snapshot`; a split upload reports the whole video's bytes. Parts are acknowledged in the scheduler's order, so the recordings compare `fake::progress_shape` (the bytes each report adds, every total, the last report), which both fakes define.

`ax_telegram::transfer_manager` is the transfer manager: which workflow a transfer job runs (`transfer_source`, `run`, over a `TransferJob` that runs the others), and `deliver_prepared_local_media`, which sends a prepared local video and its contact sheet with a checkpoint after each message, so a retry checks what Telegram already has and reuses it, then checks the pair and hands it to the ledger, playback assets, caption sync and document registry (a `TransferHost`). `gen_transfer_manager_vectors.py` records Python's as ordered events; `tests/transfer_manager.rs` replays them.

`ax_telegram::uploader` holds the local uploader's file helpers: which files of a folder are new videos, when one is still being copied, the name Telegram receives, the probe and rotation read from `ffprobe`'s JSON, the orientation viewers see, FFmpeg's arguments for a re-encode, whether an MP4 already streams, the queue's order, the id the inventory gives a local video, and the removal of a source whose delivery is verified. `gen_uploader_vectors.py` records Python's answers; `tests/uploader.rs` replays them. It also prepares a video for Telegram (`prepare_video`: sent as it is, its index moved to the front, or encoded, over a `PrepareHost` that runs FFmpeg) and checks that a staged video has what its send needs (`require_local_upload_assets_ready`, `already_prepared_local_media`, over a `ReadyHost`); `gen_uploader_prepare_vectors.py` and `tests/uploader_prepare.rs` cover those. `commit_verified_local_delivery` finishes a verified upload (the ledger, Library, registry and caption, over a `CommitHost`); `gen_uploader_commit_vectors.py` and `tests/uploader_commit.rs` cover it. `prepare_local_upload_catalogue` readies every video before the upload (reusing what an earlier run prepared, handing the rest to one preparation job, over a `CatalogueHost`); `gen_uploader_catalogue_vectors.py` and `tests/uploader_catalogue.rs` cover it. `prefetch_local_upload_manifest` reads every file's details into the job's manifest first (six at once, over a `PrefetchHost`); `gen_uploader_prefetch_vectors.py` and `tests/uploader_prefetch.rs` cover it. `plan_local_upload` is `run` up to its first send: the job read, the folder scanned and filtered, the catalogue made (over a `PlanHost`); `gen_uploader_plan_vectors.py` and `tests/uploader_plan.rs` cover it. `send_planned_uploads` is `run`'s sends after the plan (over a `SendHost`); `gen_uploader_send_vectors.py` and `tests/uploader_send.rs` (which shares `tests/upload_world/` with the plan's test) cover it. The sends recover a delivery a crash interrupted (split, pair, or a video without its contact sheet) before sending anything again; the same vectors cover it. `photo_upload::run_photo_upload` is the photo uploader's job: each photo sent as a document, read back (its bytes too before a delete), a delivery already made reused rather than sent twice, and the source deleted only once verified and cached; `gen_photo_send_vectors.py` and `tests/photo_send.rs` cover it. `local_prepare::PrepareBoard::process` prepares a local folder's videos: each probed once (FFprobe read as `summarize_probe` reads it) and its 36 snapshots, card picture and readiness marks made, over a `PrepareHost` that runs the programs and the Phase 5 parts; `gen_local_prepare_vectors.py` and `tests/local_prepare.rs` cover it. `local_prepare::seed` puts a prepared folder video's frames where the upload job finds them (made again when missing or too narrow), with its fingerprint; the same vectors cover it. `media_manager` holds the Media Manager's host side: its workflow modes, the runner's `Console` (lines, questions and the progress read from them, over a `ConsoleHost`), and its shared name, size and FFmpeg time helpers; `gen_media_manager_console_vectors.py` and `tests/media_manager_console.rs` cover it. `mp4_index` is the thumbnail engine's MP4 index reader: the `moov` found over a `RangeSource` with as few reads as possible, the first video track's sample tables, Annex-B samples and the samples a snapshot needs; `gen_mp4_index_vectors.py` and `tests/mp4_index.rs` cover it. `thumbnail_capture` is the thumbnail engine's FFmpeg side: FFprobe's answer read as Python reads it, the snapshot and still commands, what a failed run reports, and deletes that wait out FloodWaits; `gen_thumbnail_capture_vectors.py` and `tests/thumbnail_capture.rs` cover it. `range_bridge` is the thumbnail engine's range bridge: one Telegram video served to FFmpeg on 127.0.0.1 as a seekable file, each request answered as Python's `http.server` answers it; `gen_range_bridge_vectors.py` and `tests/range_bridge.rs` cover it. `snapshot_frames` is the thumbnail engine's FFmpeg snapshot run: the 36 frames of a Telegram video, each its own JPEG, and the middle one as the thumbnail; `gen_snapshot_frames_vectors.py` and `tests/snapshot_frames.rs` cover it. `smart_thumbnail` is its direct MP4 run: each frame's samples fetched from Telegram and decoded in memory, the index from the playback-index cache when saved; `gen_smart_thumbnail_vectors.py` and `tests/smart_thumbnail.rs` cover it. `thumbnail_entry` is the single still and the per-message entry point that picks between the runs; `gen_thumbnail_entry_vectors.py` and `tests/thumbnail_entry.rs` cover it. `snapshot_tools` holds the engine's frame check, its distinct-frame count and its FFmpeg runner; `gen_snapshot_tools_vectors.py` and `tests/snapshot_tools.rs` cover it, over the images in `tests/fixtures/snapshot_jpegs`. `duplicate_finder` is the Media Manager's duplicate finder: copy to the trash, check, delete the source, resumable; `gen_duplicate_finder_vectors.py` and `tests/duplicate_finder.rs` cover it. `vertical_archiver` holds the vertical archiver's shared parts: a video's dimensions, the caption-free resend, the thumbnail documents, the per-destination lock and the thumbnail watchdog; `gen_vertical_archiver_vectors.py` and `tests/vertical_archiver.rs` cover it. `duplicate_scan` holds the duplicate finder's full-channel scan: pictures told from videos, plain names, signatures, pairing and the duplicate groups; `gen_duplicate_scan_vectors.py` and `tests/duplicate_scan.rs` cover it. `organizer` holds the channel organizer's names, state and full-channel audit; `gen_organizer_vectors.py` and `tests/organizer.rs` cover it. `organizer_run` holds the organizer's repair, trash and entry steps; `gen_organizer_run_vectors.py` and `tests/organizer_run.rs` cover it. `smart_router` holds the smart router's scan, records, classification, dry run and state defaults; `gen_smart_router_vectors.py` and `tests/smart_router.rs` cover it. `router_verify` holds the smart router's checks and copies before a source is deleted; `gen_router_verify_vectors.py` and `tests/router_verify.rs` cover it. `router_delivery` holds the smart router's contact-sheet choice and caption overlay; `gen_router_delivery_vectors.py` and `tests/router_delivery.rs` cover it. `router_prepare` holds the smart router's steps around a send (the destination's still, the captions and the clean-up); `gen_router_prepare_vectors.py` and `tests/router_prepare.rs` cover it. `router_native` holds the smart router's move of a natively streamable video; `gen_router_native_vectors.py` and `tests/router_native.rs` cover it. `router_convert` holds the smart router's move of a video that needs converting; `gen_router_convert_vectors.py` and `tests/router_convert.rs` cover it. `router_main` holds the smart router's run; `gen_router_main_vectors.py` and `tests/router_main.rs` cover it. `transfer_rules` holds the vertical mover's and transfer job's state loaders and small rules; `gen_transfer_rules_vectors.py` and `tests/transfer_rules.rs` cover it. `transfer_dedupe` holds the transfer's destination duplicate index from saved data; `gen_transfer_dedupe_vectors.py` and `tests/transfer_dedupe.rs` cover it. `mover_scan` holds the vertical mover's source scan; `gen_mover_scan_vectors.py` and `tests/mover_scan.rs` cover it. `transfer_prefetch` holds the transfer job's catalogue prefilter and metadata prefetch; `gen_transfer_prefetch_vectors.py` and `tests/transfer_prefetch.rs` cover it. `transfer_scan` holds the transfer job's candidate scan; `gen_transfer_scan_vectors.py` and `tests/transfer_scan.rs` cover it. `transfer_destination` holds the transfer job's destination duplicate check through Telegram; `gen_transfer_destination_vectors.py` and `tests/transfer_destination.rs` cover it. `transfer_copy` holds the transfer job's copy of one message to its destination; `gen_transfer_copy_vectors.py` and `tests/transfer_copy.rs` cover it. `transfer_verified` holds what the transfer job saves once a copy checked out; `gen_transfer_verified_vectors.py` and `tests/transfer_verified.rs` cover it. `transfer_post` holds the first half of moving one item in a transfer; `gen_transfer_post_vectors.py` and `tests/transfer_post.rs` cover it. `transfer_finish` holds the second half (verify, record, delete the sources); `gen_transfer_finish_vectors.py` and `tests/transfer_finish.rs` cover it. `transfer_prepare` runs a transfer's preparation child job; `gen_transfer_prepare_vectors.py` and `tests/transfer_prepare.rs` cover it. `transfer_setup` holds a transfer job's setup; `gen_transfer_setup_vectors.py` and `tests/transfer_setup.rs` cover it. `transfer_preparation` holds its preparation; `gen_transfer_preparation_vectors.py` and `tests/transfer_preparation.rs` cover it. `transfer_candidates` holds a source channel's candidates; `gen_transfer_candidates_vectors.py` and `tests/transfer_candidates.rs` cover it. `transfer_run` holds the run over its source channels; `gen_transfer_run_vectors.py` and `tests/transfer_run.rs` cover it. `transfer_job` puts the job together and moves one item on its own; `gen_transfer_job_vectors.py` and `tests/transfer_job.rs` cover it. `channel_cleanup` holds the channel cleanup job; `gen_channel_cleanup_vectors.py` and `tests/channel_cleanup.rs` cover it. `vertical_mover` holds the vertical mobile mover's entry; `gen_vertical_mover_vectors.py` and `tests/vertical_mover.rs` cover it. `smart_auto` holds Smart Auto and the workflow dispatch; `gen_smart_auto_vectors.py` and `tests/smart_auto.rs` cover it. `manager_progress` holds the media manager's progress reporters; `gen_manager_progress_vectors.py` and `tests/manager_progress.rs` cover them. `local_convert` holds the local conversion to a streamable MP4 and the ffprobe fallback; `gen_local_convert_vectors.py` and `tests/local_convert.rs` cover them. `manager_console` holds the media manager's console and state files; `gen_manager_console_vectors.py` and `tests/manager_console.rs` cover them. `source_download` holds the media manager's download of a source video; `gen_source_download_vectors.py` and `tests/source_download.rs` cover it. `manager_login` holds the media manager's connection and login; `gen_manager_login_vectors.py` and `tests/manager_login.rs` cover them. `transfer_job::media_post_one` posts one item under its video's lock; `gen_transfer_job_vectors.py` covers it too. `runner_host` holds the Media Manager runner's view of the app; `gen_runner_host_vectors.py` and `tests/runner_host.rs` cover it. `runner_loop` holds the runner's thread body and job loop; `gen_runner_loop_vectors.py` and `tests/runner_loop.rs` cover them. In `ax-server`, `native_telegram_ops` answers the workflow registry and the caption sync state; `tools/tests/test_rust_telegram_ops.py` keeps `telegram_ops_expected.json` Python's. It answers the Content Automation settings too, with `tools/tests/test_rust_automation_config.py` keeping `automation_config_cases.json` Python's. `native_media_suggestions` answers a video's pending suggestions, with `tools/tests/test_rust_media_suggestions.py` keeping `media_suggestions_expected.json` Python's. In `ax-telegram`, `uploader_send.rs` replays step 7's first scenario (the `real` cases): an upload whose sends, checks and source removal are Archive X's own on the fake Telegram. Its FloodWait and lost-answer scenarios compare the sender's waits too.

```bash
python tools/parity/gen_fake_telegram_vectors.py     # record the Python fake's answers
python tools/parity/gen_range_vectors.py             # record Python's range read on the fake
cargo test -p ax-telegram                           # replay them on the Rust fake
python -m pytest tools/tests/test_fake_telegram.py  # Archive X's range reader on the Python fake
```

## Comparing against Python

`tools/parity/compare.py` sends the same GET requests to two servers and reports every difference:

```bash
python tools/parity/compare.py --a https://127.0.0.1:18443 --b https://127.0.0.1:8443 --user admin --password ... --discover --queries
```

- Without options: every GET route of the frozen API that has no path parameter.
- `--discover`: also the routes with path parameters (`/api/performers/{id}/...`, `/api/play/info/{channel}/{message}`,
  `/api/photos/{channel}/{message}/thumbnail`, ...), filled with real ids found on server A. Routes that are random, huge,
  or start Telegram work are skipped (`SKIP_PARAM_ROUTES`).
- `--queries`: also the list routes with the query variants the web app sends (`tools/parity/queries.txt`: every sort order,
  paging, search, filters, favourites, face scopes).
- It needs a **populated** database (the library answers nothing for an empty one), and a login with the same account on both.
- A summary of the status codes server A gave shows how much of the run is real answers and how much is errors.
- Python rate-limits `/login` (30 per minute), so do not run it many times in a row.

The frozen API description is `docs/api/openapi.json` (routes: `docs/api/routes.tsv`).

## Desktop app

`launcher-core` can start `ax-server` in front of the backend (`LaunchOptions.front_door`). The Tauri shell does it by default whenever
the binary and web app can be found (set `ARCHIVE_X_RUST_FRONT_DOOR=0` to turn it off); otherwise it starts exactly as before. A failure to
start the front door falls back to the plain backend.

The front door also runs the job manager, by default (`ARCHIVE_X_RUST_JOBS=0` in the launcher's environment turns it off) (`ax-server` `jobs.rs`, `LaunchOptions.rust_jobs`):
the backend is started with the switch and the front door with `--rust-jobs`, only when there is a front door. The backend waits up to 60 s
for the front door to claim the jobs and runs them itself if it does not, or if the front door gives them back.
While the front door runs the jobs it also answers the job controls (`jobs_routes.rs`: `POST /api/jobs`, the recovery and pipeline reads,
and a job's retry, pause, resume, recover, skip-current and cancel) from the manager, asking the backend only what is still its own.
It answers `/api/status`, `/api/bootstrap`, `/api/watchdogs` and `/api/diagnostics/summary` too (`jobs_status.rs`), from the manager's
watchdogs, pause and queue, with what only the backend knows read from it in one call (`/internal/engine/status-parts`).
It sends the watchdog's view to the backend every 2 s (`/internal/engine/watchdogs`), for what reads the watchdog there (a job's page, the
runtime snapshot). At the exit the backend first asks the manager to stop (a `stop` request, before it stops serving): the engines' runs
end over the backend's calls and the manager writes the clean-shutdown marker; then the backend exits and the launcher ends the front door.
It also answers the live updates, `/ws` (`jobs_ws.rs`): the same status, sent when it changed (the watchdog's heartbeat ages left out)
or every 10 s, the session looked at again every 0.25 s; a connection the backend would refuse goes on to it, to be refused and logged.
`tools/parity/run_rust_jobs.py` checks it end to end (a job run through the manager, then the exit in the launcher's order).

## ax-db, sessions and the cross-site guard (steps 3 and 4)

Building blocks for the routes Rust answers itself. They are used only by routes you switch on (next section).

- **`ax-db`** opens the same SQLite file **read-only** (`query_only`, WAL, 5 s busy timeout) in a small pool and runs every
  query on a blocking thread. Python stays the only writer. It never creates a database.
- **Sessions** (`ax-db/src/sessions.rs`, `ax-server/src/auth.rs`): the `session` cookie is hashed with SHA-256 and looked up in the
  `web_sessions` table Python writes. A live session is let in; anything else gets Python's exact answer,
  `401 {"detail":"Authentication required"}`; a database that cannot be read gives `503`, never a pass. Python ends a session by
  deleting its row, so a logout takes effect in Rust at once. Python slides a session's expiry forward on every use but writes it to the
  database only every 10 minutes, so Rust can refuse a session in its last minutes a little early, and requests that Rust
  answers alone do not slide it: when the first route moves, the front door must tell Python about activity (a cheap authenticated
  call at most every 10 minutes per session).
- **Cross-site guard** (`ax-server/src/guard.rs`): a port of Python's `BrowserMutationGuardMiddleware`, checked against
  `tests/origin_vectors.json` (7,938 cases produced by the real Python middleware).
- **Schema contract.** `ax-db/schema/schema.json` is a snapshot of the 102 tables Python creates (`tools/parity/dump_schema.py`);
  `REQUIRED_COLUMNS` lists what the Rust code reads and a test checks it against the snapshot. When Python changes a table the
  snapshot check (Python test and CI step) fails, and the diff shows what moved.

## Tools in tools/parity

| Script | Use |
|--------|-----|
| `compare.py` | GET routes against two servers (see above) |
| `compare_writes.py` | the POST scenarios in `writes.json` against two servers that each have their own copy of the same database: compares the answers **and the rows each request added or removed, per table** (time columns ignored) |
| `seed_fixture.py` | builds the small deterministic database both need: 72 videos, 32 photos, 3 face groups (two builds are identical) |
| `dump_schema.py` | writes or checks the schema snapshot |
| `gen_origin_vectors.py` | writes or checks the guard test vectors |

Comparing two servers on fresh copies of the fixture:

```bash
python tools/parity/seed_fixture.py --data-dir /tmp/A
python tools/parity/seed_fixture.py --data-dir /tmp/B
# start one server per folder (ARCHIVE_X_DATA_DIR, TELEGRAM_ARCHIVE_PORT, TELEGRAM_ARCHIVE_PLAYER_PORT), set up the
# same login on both with POST /api/auth/setup {"username","password","confirmation"}, and run seed_fixture.py again
# once the servers are up (they re-create the library views at start, which hides the videos until the seed runs again)
python tools/parity/compare_writes.py --a https://127.0.0.1:18450 --a-data /tmp/A --b https://127.0.0.1:18451 --b-data /tmp/B --user admin --password ...
```

## Routes answered by Rust (step 6)

Off by default: with no `--native-routes`, every request that is not a web-app file goes to Python exactly as before.

```bash
ARCHIVE_X_PROXY_KEY=<secret> target/release/ax-server ... \
  --db <data>/database/archive.db --native-routes photos_channels      # or ARCHIVE_X_DB / ARCHIVE_X_NATIVE_ROUTES
```

- **Switching a route back to Python** needs no rebuild: remove its name from `--native-routes` (or use `none`) and restart the front door.
  An unknown name stops the start with the list of valid names (`native::ROUTES`).
- **`X-Served-By`** on every answer says who produced it: `rust` (a native route or a web-app file) or `python` (forwarded). It is also
  how `compare.py` reports how many of its requests Rust answered: `answered by (server B, X-Served-By): {...}`.
- **Same answer as Python.** The first route, `GET /api/photos/channels`, runs the same two SQL queries, produces the same compact JSON in the
  same column order, and is finished the way Python's response middleware finishes it: ETag (Adler-32 of the body), `304` on a matching
  `If-None-Match`, gzip from 1,024 bytes, `Cache-Control: private, no-cache` (`ax-server/src/optimize.rs`). Verified byte for byte against the
  running backend, including photos whose channel is not saved.
- **Login:** the same session rules as above (`401` with Python's text; `503` if the database cannot be read).
- **Session keep-alive:** a session used only on native routes would stop sliding (Python extends it on every request it answers). So, at most
  every 5 minutes per session, the front door makes one cheap call (`GET /api/app/ping`) to Python with the session cookie and the signed client address.
- **Still works when Python is down:** native routes and the web app keep answering; everything else gets a clear `502`.
- To add a route: write the handler in `native.rs`, add its name to `ROUTES` and `route_for`, add the tables and columns it reads to
  `ax_db::REQUIRED_COLUMNS`, add a test next to `tests/native_route.rs`, then run `compare.py` (and `compare_writes.py` for a write route) with the route on.

### Routes that can decline a request

A native route may hand a particular request back to Python (`handle` returns `None`), which then answers it exactly as if the route were off.
`performers_list` (`GET /api/performers`) is the example: Rust answers the plain catalogue (no search text, a `limit` that is plain digits or
letters, a non-empty table) and leaves to Python anything where Python's behaviour is subtle or where it writes: a search (`q=`, FTS and LIKE
fallbacks), `limit` written as `-3`, `1_000`, ` 7`, `+7` or `1.5` (Python's `int()` accepts several of these), a repeated parameter, an empty
catalogue (Python fills it in from old data) and an empty answer (Python re-checks on its main connection). Python's rule that an answer over
2 MiB is sent untouched (no ETag, no gzip, no Cache-Control) is copied, so the full 4.4 MB performer list is byte-identical too.

### Finding what to port: `compare.py --timing` and `seed_load.py`

`tools/parity/seed_load.py` adds a big library on top of the fixture (4,000 performers, 1,200 studios, 40,000 photos, 600 face groups). With
`compare.py --timing` it prints the slowest routes. On the small fixture everything takes under 10 ms and nothing stands out; on the big one:

| Route | Python |
|-------|--------|
| `/api/performers/duplicate-audit` | **33,000 ms** |
| `/api/photos/faces/groups` (default, with suggestions) | 1,200 ms |
| `/api/channels/{id}/videos`, `/api/studios/{id}/videos`, `/api/tags/{id}/videos` | 140 to 195 ms |
| `/api/performers`, `/api/library` (no channels) | 150 to 170 ms |
| `/api/library?channels=...` | 70 to 80 ms |

### Read settings matter more than the language (found by benchmarking)

The first Rust version of the face-groups route was **8 times slower than Python under 4 parallel clients** (4.1 against 30 requests per second) because
the Rust read connections used SQLite's defaults while Python's read connections (core/database.py) use a 32 MB page cache, a 256 MB memory map and
in-memory temporary tables. A heavy query over a big library re-reads pages again and again with the small defaults. `ax-db` now sets the same three
pragmas. After that the route is on par or slightly ahead (1.0 to 1.3 times), because the same SQLite queries dominate either way; the performer
list keeps its large advantage under concurrency (15 to 32 times with 4 to 8 clients) because Python serialises those requests on its database lock.
Lesson for every route that follows: measure single and concurrent requests on the big library before calling a port finished.

### The video lists (channel, studio, tag) and a slow query worth fixing in Python too

`GET /api/channels/{id}/videos`, `/api/studios/{id}/videos` and `/api/tags/{id}/videos` are answerable by Rust (`channel_videos`, `studio_videos`,
`tag_videos`). Ids must be plain integers (`-001001` is fine, `+5`, ` 5`, `1_0` go to Python, as does `performer_id=` on the studio list); the
performer list stays in Python (it writes the Unknown Performer profile and builds a provider URL with Python logic). Each list has its own small
differences in what it adds to every video (`media_id`, `local_performers` as a list or as raw text, the name preferring the title or the file name,
`channel_title`, `library_ready`), and these are copied exactly and tested.

**The finding.** The original queries join performers, local performers, studios and tags to every video in one statement, so the rows multiply:
on the big library, 18 videos produced **136,965 rows before grouping** (113 performers x 26 studios x 3 tags per video) and the channel list
took 190 ms. The Rust routes fetch each of the four lists with its own sub-query: the same query part takes **2.4 ms**. The lists are identical
(and in the same order) for all 72 videos on both test databases; SQLite does not promise an order for `GROUP_CONCAT(DISTINCT ...)`, so this
rests on observed behaviour and on the parity harness, not on a guarantee. **The same rewrite would fix the Python routes** (and `/api/library`)
with no Rust at all: `native.rs::name_lists` has the SQL.

Measured on the big library, one client: channel list 191 ms to 6 ms (32 times), 8 clients 7 to 385 requests per second (54 times). Caution
about the tag and studio lists: they read the `archive_x_library_media` view, which the server re-creates itself, and the cost of that view changed
between my measurements (Python took 175 ms, then 2 ms, with no change by me), so there is no reliable single number for them; in the slow state
Rust was 1.8 to 2.9 times faster, in the fast state about 2 times. The byte-for-byte parity held in both states.
