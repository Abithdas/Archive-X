//! Diagnostics ported from `telegram_archive/core` (Phase 3 step 5 of `docs/rust-migration-plan.md`).
//!
//! Each module is a port of one Python module, pinned by cases recorded from the Python code under `tools/parity/`.

pub mod areas;
pub mod diagnostics;
pub mod issue_digest;
pub mod log_bundle;
pub mod metadata_progress;
pub mod observability;
pub mod py;
pub mod report;
pub mod runtime;
