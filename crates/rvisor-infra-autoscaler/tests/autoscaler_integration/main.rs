#![forbid(unsafe_code)]

//! End-to-end and adversarial integration tests for M5 Package C5 (`rvisor-infra-autoscaler`).
//!
//! Covers:
//! - M5 Demo 4: asymmetric fleet scaling (`arm64+KVM`, `x86_64+no-KVM`, `x86_64+GPU`,
//!   on-demand vs spot) against mocked `AwsDriver` plus `StaticDriver` no-op verification.
//! - M5 Demo 6 (with notice & without notice): smallest-residue-first drain, locality ranking,
//!   zero-spare-capacity fallback, deadline-reserve cutoff, cloud-confirmed termination, and lease expiry.
//! - On-demand preemption of spot sharing the same drain engine.
//! - Rebalance recommendation cordoning + tightening passes without draining.
//! - Spot-aware rollout controller ignoring spot churn storms, halting/rolling back on real
//!   build failures, skipping notice-blocked workers, and M6 cohort/completion/dedup invariants.
//! - Real TCP loopback (`127.0.0.1:0`) IMDSv2 + EC2 + EventBridge HTTP/1.1 transport & parsers.
//! - Adversarial regression suites for review findings B1-B5, M1-M8, and m1-m8.

mod harness;

mod adversarial_plugins_and_reclaim;
mod drain_reclaim;
mod http_loopback_and_parsers;
mod preemption_and_rebalance;
mod scaling_and_rollout;
