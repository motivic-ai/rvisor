#![forbid(unsafe_code)]

//! Comprehensive integration tests for `rvisor-infra-volume`.

mod compaction_import_wal;
mod harness;
mod leases_and_namespace;
mod locks_and_snapshots;
mod sessions_and_recalls;
mod wire_server_and_cli;
