# 0016. Live captions from speech use `whisper-rs`

**Status:** proposed; decided when captions move (migration plan D13, Phase 5).

**Context.** Live English captions (`playback/captions.py`) use the optional `faster-whisper` engine (CTranslate2), whose model is downloaded on first use. The installer must contain no Python after Phase 7, so captions need a Rust engine or have to go.

**Decision.**
- Captions use `whisper-rs` (whisper.cpp), with the model downloaded on first use, as today, and the same states shown to the user (not set up, preparing, ready, failed with the reason in the logs).
- The first step of the move is a short comparison on a few clips: speed on a typical PC without a GPU, and how readable the captions are next to `faster-whisper`.
- If that shows a real loss, captions ship as an optional download rather than holding up the migration.

**Consequences.** No Python for captions. whisper.cpp is C++ built into the app, so the Windows build must compile it; the comparison checks the build time and the installer size too.
