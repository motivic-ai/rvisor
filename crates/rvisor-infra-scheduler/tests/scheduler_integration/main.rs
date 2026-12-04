#![forbid(unsafe_code)]

//! Integration and regression tests for Package N3 (`rvisor-infra-scheduler`):
//! - Standalone `--log` remote log server mode and CLI flags
//! - Host capability filter guardrails (#18: 4 KiB pages, arm64 >= 48-bit VA, x86-64 >= 47-bit VA)
//! - Zero head-of-line blocking across concurrent admitted spawns
//! - Safe re-placement via `CancelRequest` (`Cancelled` vs `Running` vs monotonic lease expiry)
//! - `Refused` after `Admitted`/`Ready` ignored (no double placement)
//! - Cross-worker spoofed `ExitReport` rejected without terminating victim job
//! - Pre-handshake silent TCP / slowloris peers and prompt `SchedulerServer::shutdown()`
//! - Concurrent `cancel_placement` calls without `ReplySlot` clobbering
//! - Immediate `CreateMode::Resume` after exit without clobbering or capacity leaks
//! - `SpawnBatch` chunking (`<= MAX_SPAWN_BATCH_ITEMS`) and `StaleLeaderTerm` refresh without WAL spin
//! - Protocol negotiation rejection, same-identity re-join superseding, terminate after rejoin, and stale `ExitReport` ack

mod cancellation_and_resume;
mod cli_and_tunnel;
mod exit_results;
mod harness;
mod job_kinds_and_vivid;
mod leases;
mod placement;
mod protocol_and_security;
mod restart_recovery;
mod sandbox_manifests;
