# Who writes which table

Rule 5 of `docs/rust-migration-plan.md`: while Python and Rust both run, each table has one owner. The owner writes it. The other side only reads it, or writes through the owner. This file is the list. `tests/ownership.rs` reads it and fails when:

- Rust code writes a table (an `INSERT`, `REPLACE`, `UPDATE ... SET` or `DELETE FROM` in a `crates/*/src` file) and the file is not listed for that table here;
- a file is listed for a table it no longer writes;
- the running app (`ax-server`) calls a write function of a library listed under "Library writers not in the app" below.

Every table not named here belongs to Python. Rust code only reads it.

## Written by the running app

These are the tables `ax-server` writes to today.

The rows marked *shared* break the one-writer rule on purpose, and only for a short time. Python writes the same table, and the Rust route took over one user action without changing anything else. Each of these is one small statement on one row, inside SQLite's own lock. Python's triggers (`data_versions`) fire for these writes too, so Python's caches still see them. Each shared row passes to Rust whole in the phase named.

| Table | Database | Owner | Rust writers | What Rust writes | Until |
|---|---|---|---|---|---|
| `names` | `names.db` | Rust | `crates/ax-names/src/lib.rs` | the performer-name index, rebuilt from the providers | - |
| `sync` | `names.db` | Rust | `crates/ax-names/src/lib.rs` | the name index's sync progress | - |
| `media` | `archive.db` | Python; the `favorite` column Rust's | `crates/ax-db/src/play.rs` | every change of a video's heart (`play::Change`, `favorite` and `updated_at`): the front door's `POST /api/library/{id}/favorite` and `/api/library/bulk-favorite`, and Python's same routes, which hand theirs to `ax-server tool play` while the front door runs. Python writes every other column (its engines: Phases 3 to 6); its row copies (a merge, a delivered video) carry the heart along unchanged, and `tools/tests/test_play_written_by_rust.py` keeps any other Python `SET favorite` out | Phase 3 to 6 (the engines that write the rest) |
| `watch_history` | `archive.db` | Rust | `crates/ax-db/src/play.rs` | every write of a play position (`play::Change`): the front door's `POST /api/play/progress`, and Python's same route, which hands its write to `ax-server tool play` while the front door runs (Python writes itself only without the front door, or if the tool cannot run). The channel-id repair moves a video's row to its new id (below) | - |
| `entity_favorites` | `archive.db` | Rust | `crates/ax-db/src/play.rs` | every heart and un-heart of a performer or studio (`play::Change`), from the front door or, through `ax-server tool play`, from Python's route. The performer merge passes the merged performer's heart to the survivor (below) | - |
| `scene_markers` | `archive.db` | Rust | `crates/ax-db/src/play.rs` | every write (`play::Change`): a marker the user adds or removes, from the front door or, through `ax-server tool play`, from Python's routes, and the markers a provider has for a video, which Python's marker sync (`sync_media_markers`) hands over the same way. The channel-id repair moves a video's markers to its new id (below) | - |
| `provider_sync_state` | `archive.db` | Python, shared | `crates/ax-db/src/play.rs` | the marker-sync rows (`scene_markers:<video id>`: imported, nothing found, or removed on purpose so the automatic repair does not bring a provider marker back), always in the same transaction as the markers. Python writes the rest: one row per provider call, which would cost a process start per request if handed over | Phase 6 (providers) |
| `web_sessions` | `archive.db` | Rust | `crates/ax-db/src/sessions.rs` | every write (`sessions::Change`): the front door's sign-in, sign-out and expiry sliding, and Python's `SessionStore`, which hands its writes to `ax-server tool sessions` while the front door runs (Python writes itself only without the front door, or if the tool cannot run) | - |
| `settings` | `archive.db` | Rust | `crates/ax-db/src/settings_rows.rs`, `crates/ax-db/src/settings.rs`, `crates/ax-ai/src/settings.rs` | every row written while the application runs (`settings_rows::Change`: a stored text put, keys removed): `Database.set_setting` and Python's other runtime writes of the table (a secret's row removed, the repairs' done markers, the cleanups of retired keys) hand them to `ax-server tool settings` while the front door runs, through one long-lived `ax-server tool serve` process; Python writes itself only without the front door, or if the tool cannot answer. The two settings ports (the whole `set_setting` with the sealed secrets file, and the assistant's settings) are not called by the app. Three Python steps still write the table, listed below | - |

Two operations of Python's still move rows of `watch_history`, `entity_favorites` and `scene_markers`, inside their own transaction over many Python tables, so they cannot hand one table's statements to another process: the channel-id repair (`rekey_legacy_channel_rows` in core/telegram_identity_migration.py, at start and when a channel's id is corrected; its Rust port is in `upgrade/channels.rs`) and the performer merge (`merge_performers` in engines/entity_identity.py). They only re-point rows that already exist; no user action writes through them. They pass to Rust with the opening (Phase 2 step 2's tool becoming the start) and with the entity engine. `tests/test_play_writes.py` keeps every other Python write of the two tables out.

Three kinds of Python step still write `settings` on purpose. The opening of the database (`Database()`, including its migration of secrets and the assistant's retired keys) runs before the launcher starts the front door, so no Rust writer is running yet; its Rust port is `upgrade/`. The schema steps an engine runs when it first starts (`ensure_resource_tables`, which makes the Library-readiness table and notes it done in the same transaction) move with their engines. The channel-id repair renames a channel's keys inside its own transaction (above). `tools/tests/test_settings_written_by_rust.py` keeps every other Python write of the table out.

## Library writers not in the app

These crates are ports of Python code. They were replayed against Python on a test database, and nothing in the app calls their write functions yet. The tables stay Python's until the phase that moves them. Only then may `ax-server` call these functions, and this list changes in the same commit.

One exception is being switched on. With `ARCHIVE_X_RUST_JOBS=1` (off by default, Phase 3 wiring), the front door runs the job manager. The manager (`ax_jobs::manager`) and the job routes it answers (`ax_jobs::job_rows`) then write the job tables below through these libraries, in place of Python's `JobManager` and `routes_jobs.py`, which do not run. They do so only after the backend has handed over the jobs, and never beside Python's manager. The backend's engines still write their own job's progress, as they do without the switch. Both sides write through SQLite's lock, and the journal takes each entry's number inside its insert, so two connections never take the same one. `ax-server` itself still calls only `ax_jobs`, not these write functions. The tables move to Rust in this list when the switch is on by default.

| Table | Database | Owner | Rust writers | Moves in |
|---|---|---|---|---|
| `jobs` | `archive.db` | Python | `crates/ax-db/src/jobs.rs`, `crates/ax-db/src/job_reads.rs`, `crates/ax-db/src/leases.rs` | Phase 3 (jobs) |
| `job_executions` | `archive.db` | Python | `crates/ax-db/src/leases.rs` | Phase 3 |
| `job_journal` | `archive.db` | Python | `crates/ax-db/src/jobs.rs` | Phase 3 |
| `job_dependencies` | `archive.db` | Python | `crates/ax-db/src/jobs.rs` | Phase 3 |
| `job_checkpoints` | `archive.db` | Python | `crates/ax-db/src/job_reads.rs` | Phase 3 |
| `execution_lane_slots` | `archive.db` | Python | `crates/ax-db/src/leases.rs` | Phase 3 |
| `resource_leases` | `archive.db` | Python | `crates/ax-db/src/leases.rs` | Phase 3 |
| `idempotency_records` | `archive.db` | Python | `crates/ax-jobs/src/execution.rs` | Phase 3 |
| `ai_investigations` | `archive.db` | Python | `crates/ax-ai/src/persistence.rs` | Phase 5 (assistant) |
| `ai_chat_messages` | `archive.db` | Python | `crates/ax-ai/src/persistence.rs` | Phase 5 |
| `ai_observations` | `archive.db` | Python | `crates/ax-ai/src/persistence.rs` | Phase 5 |
| `ai_evidence_history` | `archive.db` | Python | `crates/ax-ai/src/persistence.rs` | Phase 5 |
| `ai_findings` | `archive.db` | Python | `crates/ax-ai/src/findings.rs` | Phase 5 |
| `ai_knowledge` | `archive.db` | Python | `crates/ax-ai/src/knowledge.rs` | Phase 5 |

## Opening an old database

`crates/ax-db/src/upgrade/` is Python's opening of a database (`Database()`: the tables, columns, indexes, triggers and views later versions added, and the repairs of what older versions wrote), so it writes the tables those steps write, Python's tables among them. It is not a second writer next to Python: it runs only on a database file no other process has open, through `ax-server tool db-upgrade`, which only `tools/parity/check_db_upgrade.py` calls today. It becomes the way the database is opened when Rust starts before Python does; until then nothing in the app runs it. It also moves preview frame folders under the player cache (the channel-id repair), and puts them back if the upgrade fails. The repairs of older data the application runs once it is up (`Database.run_legacy_repairs`: the delivery history older versions wrote) are there too, run the same way through `ax-server tool db-legacy-repairs`, which only `tools/parity/check_legacy_repairs.py` calls; besides the database they copy preview frame folders and write a delivered video's snapshot under the thumbnails folder, and put both back if the repairs fail. `tests/ownership.rs` checks that `tool.rs` is the only caller of both.

The read-only functions of these libraries may be used by the app now. The test keeps the list of the ones it may call (`READ_ONLY`): for example `ax_ai::persistence::list_chat_messages` with an investigation id given, and `ax_db::jobs::iso_from_unix`, which only formats a time.
