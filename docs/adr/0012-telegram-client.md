# 0012. The Rust Telegram client: chosen by a spike, behind one trait

**Status:** accepted for the trait and the fake; the client itself is chosen after the spike (migration plan D2, Phase 0.1).

**Context.** Phase 4 moves every Telegram call out of Python, and it is the largest risk of the migration. Archive X needs a lot from the client:
- 4 GB Premium uploads in parallel parts;
- precise ranged downloads (whole KiB, at most 1 MiB, never across a MiB boundary), from the document's DC, with the file reference refreshed when it expires;
- CDN files;
- FloodWait reported to the governor, which is the only place that decides how long to wait (`telegram/governed_client.py`, `core/governor.py`);
- edits with a new cover, forward, move and delete, history in pages of 100, a SOCKS proxy and QR login.

There are two candidates:
- `grammers` is pure Rust and leaves scheduling to the caller, so it fits the governor; less of it is proven at this scale.
- TDLib (through `tdlib-rs`) is very mature, but it is C++, keeps its own database and schedules its own requests, which works against the governor being the only gate.

**Decision.**
- Every Telegram call from Rust goes through one trait, `ax_telegram::TelegramApi`. It has only the calls Archive X makes through Telethon today (the account, a channel, messages by id, a history page, send, edit, forward, delete, a precise `upload.getFile` range). Each call answers a result or one of Telegram's errors (`TelegramError`). A FloodWait is returned to the caller, never waited out inside the client.
- A fake Telegram implements the trait (`ax_telegram::fake`), with a Python twin (`tools/tests/fake_telegram.py`) that answers through Telethon's own types and errors. Both read the same world and are kept identical by recorded cases (`tools/parity/gen_fake_telegram_vectors.py`, `crates/ax-telegram/tests/fake.rs`). Phase 4 is written and tested against the fake.
- The client is chosen by a one-week spike that builds a small binary with each candidate and runs the checklist of the plan's Phase 0.1 against a test account: QR login with the session in `ax-core::vault`, a 3.9 GB upload with parallel parts and its speed, 512 KiB ranges at random offsets with an expired file reference, FloodWait seen by the caller, an edit with a new cover, forward and delete, history in pages of 100, a SOCKS proxy. The one chosen is wrapped in the trait; the other is not kept.
- `grammers` is preferred if it passes the checklist, because it leaves the scheduling to the governor.

**Consequences.**
- Phase 4 can start before the spike: the code depends on the trait, not on a client.
- The trait grows only when Archive X needs a new call, and each new call gets a fake answer and a recorded case first.
- The spike needs the owner's test account; the owner types the sign-in at the prompt, and it is never sent to a session.
- Users sign in to Telegram once after the upgrade (accepted in the plan); the old session is deleted only after the new sign-in works.
