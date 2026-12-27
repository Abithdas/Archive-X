//! The durable job system, ported from `telegram_archive/jobs/` (Phase 3 of `docs/rust-migration-plan.md`).
//!
//! Built on the database layer (`ax-db::{jobs, leases, job_reads}`), the resource policy and the governor policy of `ax-core`.

pub mod controls;
pub mod diag_routes;
pub mod execution;
pub mod governor_runtime;
pub mod job_mode;
pub mod job_routes;
pub mod job_rows;
pub mod lifecycle;
pub mod manager;
pub mod manager_policy;
pub mod orchestrator;
pub mod python_engine;
pub mod queueing;
pub mod recovery;
pub mod resource_runtime;
pub mod status_routes;
pub mod supervision;
pub mod watchdog;
pub mod watchdog_supervisor;
