# Architecture decisions

One short page per decision that shaped the code, so the reason is not only in someone's memory. Newest last. A decision is changed by writing a new page that says it replaces an older one.

Pages 0001 to 0011 were removed on 2026-11-20 (commit `3d3e4dd`, "Delete docs/adr directory"). Their text is in the history before that commit, and other pages still cite them by number, so the numbering goes on from 0012.

| # | Decision | Status |
|---|----------|--------|
| [0012](0012-telegram-client.md) | The Rust Telegram client is chosen by a spike and sits behind one trait, `TelegramApi`, with a fake Telegram for tests | trait and fake done; client after the spike |
| [0013](0013-pickers-in-the-desktop-shell.md) | Folder and file pickers open in the desktop shell (Tauri dialog), not in the backend | accepted, not done |
| [0014](0014-live-status-moves-with-its-state.md) | `/ws` moves with the state it reports; no event bus between the two backends | done for the jobs |
| [0015](0015-one-owner-per-table.md) | Each table has one owner, listed in `OWNERSHIP.md` and checked by a test | in force |
| [0016](0016-captions-with-whisper-rs.md) | Live captions from speech use `whisper-rs` | proposed |
