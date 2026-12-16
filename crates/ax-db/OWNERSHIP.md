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
| `media` | `archive.db` | Python, shared | `crates/ax-server/src/native_media.rs` | `favorite` and `updated_at` only (heart a video, heart a selection) | Phase 2 (media write side) |
| `watch_history` | `archive.db` | Python, shared | `crates/ax-server/src/native_play.rs` | the play-progress row of one video | Phase 2 |
| `entity_favorites` | `archive.db` | Python, shared | `crates/ax-server/src/native_play.rs` | heart or un-heart a performer, studio or tag | Phase 2 |
| `scene_markers` | `archive.db` | Python, shared | `crates/ax-server/src/native_play.rs` | add or remove a marker on one video | Phase 2 |
| `provider_sync_state` | `archive.db` | Python, shared | `crates/ax-server/src/native_play.rs` | the "removed on purpose" note, kept when a provider marker is deleted, so the automatic repair does not bring it back | Phase 2 |
| `web_sessions` | `archive.db` | Rust | `crates/ax-db/src/sessions.rs` | every write (`sessions::Change`): the front door's sign-in, sign-out and expiry sliding, and Python's `SessionStore`, which hands its writes to `ax-server tool sessions` while the front door runs (Python writes itself only without the front door, or if the tool cannot run) | - |

## Library writers not in the app

These crates are ports of Python code. They were replayed against Python on a test database, and nothing in the app calls their write functions yet. The tables stay Python's until the phase that moves them. Only then may `ax-server` call these functions, and this list changes in the same commit.

| Table | Database | Owner | Rust writers | Moves in |
|---|---|---|---|---|
| `jobs` | `archive.db` | Python | `crates/ax-db/src/jobs.rs`, `crates/ax-db/src/job_reads.rs`, `crates/ax-db/src/leases.rs` | Phase 3 (jobs) |
| `job_executions` | `archive.db` | Python | `crates/ax-db/src/leases.rs` | Phase 3 |
| `job_journal` | `archive.db` | Python | `crates/ax-db/src/jobs.rs` | Phase 3 |
| `job_dependencies` | `archive.db` | Python | `crates/ax-db/src/jobs.rs` | Phase 3 |
| `job_checkpoints` | `archive.db` | Python | `crates/ax-db/src/job_reads.rs` | Phase 3 |
| `execution_lane_slots` | `archive.db` | Python | `crates/ax-db/src/leases.rs` | Phase 3 |
| `resource_leases` | `archive.db` | Python | `crates/ax-db/src/leases.rs` | Phase 3 |
| `ai_investigations` | `archive.db` | Python | `crates/ax-ai/src/persistence.rs` | Phase 5 (assistant) |
| `ai_chat_messages` | `archive.db` | Python | `crates/ax-ai/src/persistence.rs` | Phase 5 |
| `ai_observations` | `archive.db` | Python | `crates/ax-ai/src/persistence.rs` | Phase 5 |
| `ai_evidence_history` | `archive.db` | Python | `crates/ax-ai/src/persistence.rs` | Phase 5 |
| `ai_findings` | `archive.db` | Python | `crates/ax-ai/src/findings.rs` | Phase 5 |
| `ai_knowledge` | `archive.db` | Python | `crates/ax-ai/src/knowledge.rs` | Phase 5 |
| `settings` | `archive.db` | Python | `crates/ax-ai/src/settings.rs`, `crates/ax-db/src/settings.rs` | Phase 2 (settings routes) |

## Opening an old database

`crates/ax-db/src/upgrade/` is Python's opening of a database (`Database()`: the tables, columns, indexes, triggers and views later versions added, and the repairs of what older versions wrote), so it writes the tables those steps write, Python's tables among them. It is not a second writer next to Python: it runs only on a database file no other process has open, through `ax-server tool db-upgrade`, which only `tools/parity/check_db_upgrade.py` calls today. It becomes the way the database is opened when Rust starts before Python does; until then nothing in the app runs it. It also moves preview frame folders under the player cache (the channel-id repair), and puts them back if the upgrade fails. The repairs of older data the application runs once it is up (`Database.run_legacy_repairs`: the delivery history older versions wrote) are there too, run the same way through `ax-server tool db-legacy-repairs`, which only `tools/parity/check_legacy_repairs.py` calls; besides the database they copy preview frame folders and write a delivered video's snapshot under the thumbnails folder, and put both back if the repairs fail. `tests/ownership.rs` checks that `tool.rs` is the only caller of both.

The read-only functions of these libraries may be used by the app now. The test keeps the list of the ones it may call (`READ_ONLY`): for example `ax_ai::persistence::list_chat_messages` with an investigation id given, and `ax_db::jobs::iso_from_unix`, which only formats a time.
