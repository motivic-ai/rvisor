#![forbid(unsafe_code)]

//! Deterministic Simulation Testing (DST) for the pure sans-I/O `RaftCore`.
//!
//! Drives the EXACT production `RaftCore` across **10,000 distinct seeds**
//! spanning 3-to-5-node clusters, asymmetric network partitions, packet drops,
//! reordering, duplication, delayed/coalesced async WAL persistence, crashes
//! (including crashes before WAL durability completes), restarts, PreVote on/off,
//! linearizable `ReadIndex`, snapshot compaction + `InstallSnapshot`, and
//! mid-reconfig dynamic membership changes (`AddLearner`/`PromoteLearner`/`RemoveVoter`).
//!
//! Asserts ALL 5 Raft safety invariants on every step of every seed:
//! 1. Election Safety
//! 2. Leader Append-Only
//! 3. Log Matching
//! 4. Leader Completeness
//! 5. State Machine Safety
//!
//! Also verifies `ReadIndex` linearizability and post-heal liveness convergence!

mod disk_and_leases;
mod dst_sweeps;
mod harness;
mod regressions;
mod transfer_and_reads;
