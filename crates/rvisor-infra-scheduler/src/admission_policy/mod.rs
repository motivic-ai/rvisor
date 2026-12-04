//! Worker `Hello` admission verification and AMI catalog placement hook.
//!
//! Wires [`rvisor_infra_svid`] SPIFFE identity verification and
//! [`rvisor_infra_ami`] offline frozen [`rvisor_infra_ami::MachineRegistry`] verification into
//! `rvisor-infra-scheduler` alongside [`crate::hook_chain::HookChain`]:
//!
//! 1. [`WorkerJoinAdmissionPolicy`] verifies a joining worker's SPIFFE SVID
//!    (`WorkloadRole::Worker`, expected trust domain and region), `N`/`N-1`
//!    monotonic [`rvisor_infra_ami::BinaryVersion`] rollout window, and fast sysfs/CPUID/PCI
//!    [`rvisor_infra_ami::HostHardwareFacts`] against the frozen
//!    [`rvisor_infra_ami::MachineRegistry`] in sub-microsecond time (zero boot-time benchmarking).
//! 2. [`AmiCatalogFilterHook`] plugs into [`crate::hook_chain::HookChain`] as a
//!    native [`crate::hook_chain::Hook`] over [`crate::hook_chain::BurstPlacementContext`],
//!    filtering candidate workers against verified catalog metadata (including symbolic
//!    `cpu_class` resolution via [`rvisor_infra_ami::MachineRegistry::resolve_cpu_class`], arch,
//!    GPU model/count, CPU capability bitmask, and non-bursting `sensitive`
//!    pool isolation) and scoring surviving workers with deterministic integer
//!    math combining normalized `cpu_perf_score` and cost-efficiency.

mod catalog;
mod hook;
mod join;

pub use catalog::{
    JobPlacementRequirements, RequirementsResolveError, ResolvedPlacementRequirements,
    WorkerCatalogSnapshot,
};
pub use hook::{
    AmiCatalogFilterHook, CatalogScoredWorker, HookPriority, compute_catalog_worker_score,
};
pub use join::{
    JoinAdmissionError, VerifiedWorkerProfile, WorkerJoinAdmissionPolicy, ami_str_to_host_arch,
    host_arch_to_ami_str,
};
