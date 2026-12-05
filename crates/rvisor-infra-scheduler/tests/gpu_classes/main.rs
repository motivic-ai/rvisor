#![forbid(unsafe_code)]

//! Integration tests for Step 11 GPU class wiring in `rvisor-infra-scheduler`:
//! - Accepting `PROTOCOL_VERSION` (v4) `JoinRequest` frames while negotiating session
//!   `PROTOCOL_VERSION` (`<= 3`).
//! - Interning and storing `HostProbe::gpu_classes` in `WorkerTable` from both direct worker
//!   joins and `MembershipWorkerBridge`.
//! - Filtering placement candidates by GPU model, VRAM, MIG profile, checkpointability, and count
//!   while keeping legacy `gpu_count`-only and non-GPU jobs working identically.

mod catalog_and_table;
mod exact_class_hooks;
mod harness;
mod join_and_placement;
mod snapshot_exact_class;
