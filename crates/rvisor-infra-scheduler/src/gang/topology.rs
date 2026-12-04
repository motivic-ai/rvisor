//! Single-job GPU NUMA/PCIe/NVLink topology filtering and scoring (`#2901`).

use rvisor_protocol::{GpuAffinitySpec, GpuTopologySummary};

/// Returns `true` if a worker advertising `topology` satisfies `affinity` for a job
/// requesting `gpu_count` GPUs.
#[inline]
pub const fn topology_matches_job(
    topology: &GpuTopologySummary,
    affinity: &GpuAffinitySpec,
    gpu_count: u16,
) -> bool {
    affinity.matches_worker(topology, gpu_count)
}

/// Deterministic preference score for placing a job requesting `requested_gpus` GPUs onto
/// a worker advertising `topology` (higher compares better).
///
/// Ranking hierarchy:
/// 1. Tighter GPU-to-GPU interconnect (`NvLinkFabric > NvSwitch > NvLink > Pcie > None`).
/// 2. Best-fit NVLink island size (prefers the smallest island `>= requested_gpus` to avoid
///    fragmenting larger islands when interconnect tiers are tied).
/// 3. Higher per-GPU active NVLink count (`min_nvlink_links_per_gpu`).
/// 4. Fewer host NUMA domains (`numa_node_count`).
#[inline]
pub const fn topology_score(topology: &GpuTopologySummary, requested_gpus: u16) -> u64 {
    let tier = (topology.interconnect_tier as u64) << 40;

    let best_fit_island = if requested_gpus > 0 && topology.max_nvlink_island_size >= requested_gpus
    {
        let excess = topology.max_nvlink_island_size - requested_gpus;
        ((u16::MAX - excess) as u64) << 20
    } else {
        0
    };

    let links = (topology.min_nvlink_links_per_gpu as u64) << 4;
    let numa_penalty = if topology.numa_node_count > 15 {
        15
    } else {
        topology.numa_node_count as u64
    };
    let numa_bonus = 15 - numa_penalty;

    tier | best_fit_island | links | numa_bonus
}
