//! Atomic all-or-nothing gang placement solver with GPU topology & locality awareness (`#2901`).

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;

use rvisor_protocol::{
    GpuKind, GpuTopologySummary, GroupLocality, JobGroupSpec, JobId, JobRuntime, JobTier,
    ShapeClassId, WorkerId,
};

use crate::table::{REGION_FLAG_DRAINING, REGION_FLAG_RECLAIMABLE, WorkerTable};

use super::topology::{topology_matches_job, topology_score};

/// Resource and scheduling requirements for one member rank of a `JobGroup`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GangMemberReq {
    pub job_id: JobId,
    pub rank: u16,
    pub cpu_millis: u32,
    pub memory_mib: u32,
    pub gpu_count: u16,
    pub gpu_kind: GpuKind,
    pub tier: JobTier,
    pub runtime: JobRuntime,
    pub shape_class: ShapeClassId,
}

/// Complete gang placement request for a `JobGroup`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GangPlanRequest {
    pub spec: JobGroupSpec,
    pub members: Vec<GangMemberReq>,
}

/// Planned worker assignment for one member rank of a `JobGroup`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct GangMemberAssignment {
    pub job_id: JobId,
    pub rank: u16,
    pub worker_id: WorkerId,
    pub az_id: u32,
}

/// Reason a gang placement plan could not be satisfied atomically.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GangRejectReason {
    /// `JobGroupSpec::validate` failed.
    InvalidSpec(String),
    /// `members.len()` did not match `spec.world_size`.
    MemberCountMismatch { expected: u16, actual: usize },
    /// No healthy, non-draining workers with active leases are available.
    NoEligibleWorkers,
    /// Aggregate fleet capacity cannot fit all `N` members atomically.
    InsufficientCapacity,
    /// No single worker can co-locate all `N` members (`GroupLocality::SameHost`).
    InsufficientSameHostCapacity,
    /// No single AZ (or NVLink fabric clique within an AZ) can fit all `N` members.
    InsufficientAzOrFabricClique,
    /// Not enough distinct workers to satisfy host anti-affinity.
    InsufficientDistinctWorkers { required: usize, available: usize },
}

/// Outcome of [`GangSolver::plan`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GangPlanOutcome {
    /// All `N` members were assigned atomically (sorted by ascending `rank`).
    Placed(Vec<GangMemberAssignment>),
    /// Gang could not be placed atomically; zero partial reservations were made.
    Pending(GangRejectReason),
}

/// Virtual residual-capacity snapshot of one healthy worker, preventing any partial
/// mutation of [`WorkerTable`] while evaluating candidate gang placements.
#[derive(Clone, Debug)]
struct VirtualWorker {
    idx: usize,
    worker_id: WorkerId,
    az_id: u32,
    shape_class: ShapeClassId,
    reclaimable: bool,
    vivid: bool,
    free_cpu_millis: u32,
    free_memory_mib: u32,
    topology: GpuTopologySummary,
    virtual_gpu_allocs: Vec<(GpuKind, u16)>,
}

impl VirtualWorker {
    fn can_host_member(
        &self,
        table: &WorkerTable,
        member: &GangMemberReq,
        request: &GangPlanRequest,
    ) -> bool {
        if !member.tier.is_reclaimable() && self.reclaimable {
            return false;
        }
        if member.runtime == JobRuntime::Vivid && !self.vivid {
            return false;
        }
        if member.shape_class != 0 && self.shape_class != member.shape_class {
            return false;
        }
        if self.free_cpu_millis < member.cpu_millis || self.free_memory_mib < member.memory_mib {
            return false;
        }
        if member.gpu_count > 0
            && table.free_gpus(self.idx, member.gpu_kind, &self.virtual_gpu_allocs)
                < member.gpu_count
        {
            return false;
        }
        topology_matches_job(&self.topology, &request.spec.gpu_affinity, member.gpu_count)
    }

    fn allocate_virtual(&mut self, member: &GangMemberReq) {
        self.free_cpu_millis -= member.cpu_millis;
        self.free_memory_mib -= member.memory_mib;
        if member.gpu_count > 0 {
            self.virtual_gpu_allocs
                .push((member.gpu_kind, member.gpu_count));
        }
    }
}

/// Stateless atomic gang placement solver operating against a read-only [`WorkerTable`]
/// snapshot via virtual residual capacity overlays.
pub struct GangSolver;

impl GangSolver {
    /// Plan an atomic all-or-nothing placement for all `N` members in `request` at `now`.
    pub fn plan(table: &WorkerTable, request: &GangPlanRequest, now: Instant) -> GangPlanOutcome {
        if let Err(err) = request.spec.validate() {
            return GangPlanOutcome::Pending(GangRejectReason::InvalidSpec(err.to_string()));
        }
        if request.members.len() != usize::from(request.spec.world_size) {
            return GangPlanOutcome::Pending(GangRejectReason::MemberCountMismatch {
                expected: request.spec.world_size,
                actual: request.members.len(),
            });
        }

        let healthy = snapshot_healthy_workers(table, now);
        if healthy.is_empty() {
            return GangPlanOutcome::Pending(GangRejectReason::NoEligibleWorkers);
        }

        // Order member indices largest-first for tighter bin-packing, then restore rank order.
        let mut order: Vec<usize> = (0..request.members.len()).collect();
        order.sort_unstable_by_key(|&i| {
            let m = &request.members[i];
            (
                Reverse(m.gpu_count),
                Reverse(m.memory_mib),
                Reverse(m.cpu_millis),
                m.rank,
            )
        });

        let mut outcome = match request.spec.locality {
            GroupLocality::SameHost => plan_same_host(table, request, &healthy, &order),
            GroupLocality::SameAz => plan_same_az(table, request, &healthy, &order),
            GroupLocality::Spread => plan_spread(table, request, &healthy, &order),
            GroupLocality::None => plan_unconstrained(table, request, &healthy, &order),
        };

        if let GangPlanOutcome::Placed(ref mut assignments) = outcome {
            assignments.sort_unstable_by_key(|a| a.rank);
        }
        outcome
    }

    /// Convenience wrapper calling [`Self::plan`] with `Instant::now()`.
    pub fn plan_now(table: &WorkerTable, request: &GangPlanRequest) -> GangPlanOutcome {
        Self::plan(table, request, Instant::now())
    }
}

fn snapshot_healthy_workers(table: &WorkerTable, now: Instant) -> Vec<VirtualWorker> {
    let mut out = Vec::with_capacity(table.len());
    for idx in 0..table.len() {
        let rf = table.region_flags[idx];
        let draining = (rf & REGION_FLAG_DRAINING) != 0;
        let meta = table.host_meta[idx];
        if !meta.passes_host_liveness_and_guardrails(draining, now) {
            continue;
        }
        out.push(VirtualWorker {
            idx,
            worker_id: table.worker_id[idx],
            az_id: table.az_id[idx],
            shape_class: table.shape_class[idx],
            reclaimable: (rf & REGION_FLAG_RECLAIMABLE) != 0,
            vivid: meta.vivid,
            free_cpu_millis: table.free_cpu_millis[idx],
            free_memory_mib: table.free_memory_mib[idx],
            topology: table.worker_gpu_topology_at(idx),
            virtual_gpu_allocs: Vec::new(),
        });
    }
    out
}

#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd)]
struct SameHostScore {
    topo: u64,
    rem_gpus: Reverse<u16>,
    rem_mem: Reverse<u32>,
    rem_cpu: Reverse<u32>,
    worker_id: Reverse<WorkerId>,
}

#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd)]
struct CliqueScore {
    min_tier: u8,
    sum_topo: u64,
    rem_mem: u64,
    az_id: Reverse<u32>,
}

#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd)]
struct PoolWorkerScore {
    topo: u64,
    spot_pref: u8,
    free_mem: u32,
    free_cpu: u32,
    worker_id: Reverse<WorkerId>,
}

#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd)]
struct SpreadWorkerScore {
    az_used: Reverse<usize>,
    worker_used: Reverse<usize>,
    topo: u64,
    spot_pref: u8,
    free_mem: u32,
    free_cpu: u32,
    worker_id: Reverse<WorkerId>,
}

/// `GroupLocality::SameHost`: all `N` members co-located on one physical worker.
fn plan_same_host(
    table: &WorkerTable,
    request: &GangPlanRequest,
    healthy: &[VirtualWorker],
    order: &[usize],
) -> GangPlanOutcome {
    let total_gpus = request
        .members
        .iter()
        .fold(0u16, |acc, m| acc.saturating_add(m.gpu_count));

    let mut best: Option<(SameHostScore, WorkerId, u32)> = None;

    for candidate in healthy {
        // Aggregate GPU topology check across all N co-located members on this single worker.
        if !topology_matches_job(&candidate.topology, &request.spec.gpu_affinity, total_gpus) {
            continue;
        }

        let mut sim = candidate.clone();
        let mut all_fit = true;
        for &m_idx in order {
            let member = &request.members[m_idx];
            if !sim.can_host_member(table, member, request) {
                all_fit = false;
                break;
            }
            sim.allocate_virtual(member);
        }
        if !all_fit {
            continue;
        }

        let rem_gpus = table.free_gpus(sim.idx, GpuKind::ANY, &sim.virtual_gpu_allocs);
        let score = SameHostScore {
            topo: topology_score(&sim.topology, total_gpus),
            rem_gpus: Reverse(rem_gpus),
            rem_mem: Reverse(sim.free_memory_mib),
            rem_cpu: Reverse(sim.free_cpu_millis),
            worker_id: Reverse(sim.worker_id),
        };
        if best
            .as_ref()
            .is_none_or(|(best_score, _, _)| score > *best_score)
        {
            best = Some((score, sim.worker_id, sim.az_id));
        }
    }

    match best {
        Some((_, worker_id, az_id)) => {
            let assignments = request
                .members
                .iter()
                .map(|m| GangMemberAssignment {
                    job_id: m.job_id,
                    rank: m.rank,
                    worker_id,
                    az_id,
                })
                .collect();
            GangPlanOutcome::Placed(assignments)
        }
        None => GangPlanOutcome::Pending(GangRejectReason::InsufficientSameHostCapacity),
    }
}

/// Partition workers into `(az_id, fabric_domain_hash)` cliques for `SameAz` placement.
fn plan_same_az(
    table: &WorkerTable,
    request: &GangPlanRequest,
    healthy: &[VirtualWorker],
    order: &[usize],
) -> GangPlanOutcome {
    let require_fabric = request.spec.gpu_affinity.require_same_nvlink_fabric;
    let mut cliques: BTreeMap<(u32, u64), Vec<VirtualWorker>> = BTreeMap::new();

    for w in healthy {
        if require_fabric && !w.topology.has_fabric_domain() {
            continue;
        }
        let fabric_key = if require_fabric {
            w.topology.fabric_domain_hash
        } else {
            0
        };
        cliques
            .entry((w.az_id, fabric_key))
            .or_default()
            .push(w.clone());
    }

    let mut best: Option<(CliqueScore, Vec<GangMemberAssignment>)> = None;

    for ((az_id, _fabric), workers) in cliques {
        if request.spec.anti_affinity_host && workers.len() < request.members.len() {
            continue;
        }
        if let Some((assignments, min_tier, sum_topo, rem_mem)) = assign_within_pool(
            table,
            request,
            workers,
            order,
            request.spec.anti_affinity_host,
            true,
        ) {
            let score = CliqueScore {
                min_tier,
                sum_topo,
                rem_mem,
                az_id: Reverse(az_id),
            };
            if best
                .as_ref()
                .is_none_or(|(best_score, _)| score > *best_score)
            {
                best = Some((score, assignments));
            }
        }
    }

    match best {
        Some((_, assignments)) => GangPlanOutcome::Placed(assignments),
        None => GangPlanOutcome::Pending(GangRejectReason::InsufficientAzOrFabricClique),
    }
}

/// `GroupLocality::Spread`: maximize distinct AZs first, then distinct workers.
fn plan_spread(
    table: &WorkerTable,
    request: &GangPlanRequest,
    healthy: &[VirtualWorker],
    order: &[usize],
) -> GangPlanOutcome {
    if request.spec.gpu_affinity.require_same_az {
        let mut adjusted = request.clone();
        adjusted.spec.locality = GroupLocality::SameAz;
        adjusted.spec.anti_affinity_host = true;
        return plan_same_az(table, &adjusted, healthy, order);
    }

    let pools = partition_by_optional_fabric(
        healthy,
        request.spec.gpu_affinity.require_same_nvlink_fabric,
    );
    let mut best: Option<((usize, usize, u64), Vec<GangMemberAssignment>)> = None;

    for pool in pools {
        if request.spec.anti_affinity_host && pool.len() < request.members.len() {
            continue;
        }
        if let Some((assignments, distinct_azs, distinct_workers, sum_topo)) =
            assign_spread_in_pool(table, request, pool, order)
        {
            let score = (distinct_azs, distinct_workers, sum_topo);
            if best
                .as_ref()
                .is_none_or(|(best_score, _)| score > *best_score)
            {
                best = Some((score, assignments));
            }
        }
    }

    match best {
        Some((_, assignments)) => GangPlanOutcome::Placed(assignments),
        None => {
            if request.spec.anti_affinity_host && healthy.len() < request.members.len() {
                GangPlanOutcome::Pending(GangRejectReason::InsufficientDistinctWorkers {
                    required: request.members.len(),
                    available: healthy.len(),
                })
            } else {
                GangPlanOutcome::Pending(GangRejectReason::InsufficientCapacity)
            }
        }
    }
}

/// `GroupLocality::None`: atomic all-or-nothing placement across any eligible workers.
fn plan_unconstrained(
    table: &WorkerTable,
    request: &GangPlanRequest,
    healthy: &[VirtualWorker],
    order: &[usize],
) -> GangPlanOutcome {
    if request.spec.gpu_affinity.require_same_az {
        return plan_same_az(table, request, healthy, order);
    }

    let pools = partition_by_optional_fabric(
        healthy,
        request.spec.gpu_affinity.require_same_nvlink_fabric,
    );
    let mut best: Option<((u8, u64, u64), Vec<GangMemberAssignment>)> = None;

    for pool in pools {
        if request.spec.anti_affinity_host && pool.len() < request.members.len() {
            continue;
        }
        if let Some((assignments, min_tier, sum_topo, rem_mem)) = assign_within_pool(
            table,
            request,
            pool,
            order,
            request.spec.anti_affinity_host,
            false,
        ) {
            let score = (min_tier, sum_topo, rem_mem);
            if best
                .as_ref()
                .is_none_or(|(best_score, _)| score > *best_score)
            {
                best = Some((score, assignments));
            }
        }
    }

    match best {
        Some((_, assignments)) => GangPlanOutcome::Placed(assignments),
        None => {
            if request.spec.anti_affinity_host && healthy.len() < request.members.len() {
                GangPlanOutcome::Pending(GangRejectReason::InsufficientDistinctWorkers {
                    required: request.members.len(),
                    available: healthy.len(),
                })
            } else {
                GangPlanOutcome::Pending(GangRejectReason::InsufficientCapacity)
            }
        }
    }
}

fn partition_by_optional_fabric(
    healthy: &[VirtualWorker],
    require_fabric: bool,
) -> Vec<Vec<VirtualWorker>> {
    if !require_fabric {
        return vec![healthy.to_vec()];
    }
    let mut by_fabric: BTreeMap<u64, Vec<VirtualWorker>> = BTreeMap::new();
    for w in healthy {
        if w.topology.has_fabric_domain() {
            by_fabric
                .entry(w.topology.fabric_domain_hash)
                .or_default()
                .push(w.clone());
        }
    }
    by_fabric.into_values().collect()
}

/// Assign all members atomically inside `pool`, verifying pairwise `compatible_pair`
/// against previously selected workers in the gang.
fn assign_within_pool(
    table: &WorkerTable,
    request: &GangPlanRequest,
    mut pool: Vec<VirtualWorker>,
    order: &[usize],
    anti_affinity_host: bool,
    same_az_pool: bool,
) -> Option<(Vec<GangMemberAssignment>, u8, u64, u64)> {
    let mut used_workers: HashSet<WorkerId> = HashSet::new();
    let mut chosen_topos: Vec<(GpuTopologySummary, u32)> = Vec::with_capacity(order.len());
    let mut assignments = Vec::with_capacity(order.len());
    let mut min_tier = u8::MAX;
    let mut sum_topo = 0u64;

    for &m_idx in order {
        let member = &request.members[m_idx];
        let mut best_pos: Option<usize> = None;
        let mut best_score: Option<PoolWorkerScore> = None;

        for (pos, w) in pool.iter().enumerate() {
            if anti_affinity_host && used_workers.contains(&w.worker_id) {
                continue;
            }
            if !w.can_host_member(table, member, request) {
                continue;
            }
            let pair_ok = chosen_topos.iter().all(|(prev_topo, prev_az)| {
                let same_az = same_az_pool || (*prev_az == w.az_id);
                request
                    .spec
                    .gpu_affinity
                    .compatible_pair(prev_topo, &w.topology, same_az)
            });
            if !pair_ok {
                continue;
            }

            let topo_s = topology_score(&w.topology, member.gpu_count);
            let spot_pref = u8::from(member.tier.is_reclaimable() && w.reclaimable);
            let score = PoolWorkerScore {
                topo: topo_s,
                spot_pref,
                free_mem: w.free_memory_mib,
                free_cpu: w.free_cpu_millis,
                worker_id: Reverse(w.worker_id),
            };
            if best_score.is_none_or(|b| score > b) {
                best_score = Some(score);
                best_pos = Some(pos);
            }
        }

        let pos = best_pos?;
        let w = &mut pool[pos];
        w.allocate_virtual(member);
        used_workers.insert(w.worker_id);
        chosen_topos.push((w.topology, w.az_id));
        min_tier = min_tier.min(w.topology.interconnect_tier as u8);
        sum_topo = sum_topo.saturating_add(topology_score(&w.topology, member.gpu_count));
        assignments.push(GangMemberAssignment {
            job_id: member.job_id,
            rank: member.rank,
            worker_id: w.worker_id,
            az_id: w.az_id,
        });
    }

    let total_rem_mem = pool.iter().fold(0u64, |acc, w| {
        acc.saturating_add(u64::from(w.free_memory_mib))
    });
    Some((assignments, min_tier, sum_topo, total_rem_mem))
}

/// Assign all members atomically inside `pool` maximizing distinct AZs first, then distinct
/// workers.
fn assign_spread_in_pool(
    table: &WorkerTable,
    request: &GangPlanRequest,
    mut pool: Vec<VirtualWorker>,
    order: &[usize],
) -> Option<(Vec<GangMemberAssignment>, usize, usize, u64)> {
    let mut az_counts: HashMap<u32, usize> = HashMap::new();
    let mut worker_counts: HashMap<WorkerId, usize> = HashMap::new();
    let mut chosen_topos: Vec<(GpuTopologySummary, u32)> = Vec::with_capacity(order.len());
    let mut assignments = Vec::with_capacity(order.len());
    let mut sum_topo = 0u64;

    for &m_idx in order {
        let member = &request.members[m_idx];
        let mut best_pos: Option<usize> = None;
        let mut best_score: Option<SpreadWorkerScore> = None;

        for (pos, w) in pool.iter().enumerate() {
            let w_used = worker_counts.get(&w.worker_id).copied().unwrap_or(0);
            if request.spec.anti_affinity_host && w_used > 0 {
                continue;
            }
            if !w.can_host_member(table, member, request) {
                continue;
            }
            let pair_ok = chosen_topos.iter().all(|(prev_topo, prev_az)| {
                request.spec.gpu_affinity.compatible_pair(
                    prev_topo,
                    &w.topology,
                    *prev_az == w.az_id,
                )
            });
            if !pair_ok {
                continue;
            }

            let az_used = az_counts.get(&w.az_id).copied().unwrap_or(0);
            let topo_s = topology_score(&w.topology, member.gpu_count);
            let spot_pref = u8::from(member.tier.is_reclaimable() && w.reclaimable);
            let score = SpreadWorkerScore {
                az_used: Reverse(az_used),
                worker_used: Reverse(w_used),
                topo: topo_s,
                spot_pref,
                free_mem: w.free_memory_mib,
                free_cpu: w.free_cpu_millis,
                worker_id: Reverse(w.worker_id),
            };
            if best_score.is_none_or(|b| score > b) {
                best_score = Some(score);
                best_pos = Some(pos);
            }
        }

        let pos = best_pos?;
        let w = &mut pool[pos];
        w.allocate_virtual(member);
        *az_counts.entry(w.az_id).or_insert(0) += 1;
        *worker_counts.entry(w.worker_id).or_insert(0) += 1;
        chosen_topos.push((w.topology, w.az_id));
        sum_topo = sum_topo.saturating_add(topology_score(&w.topology, member.gpu_count));
        assignments.push(GangMemberAssignment {
            job_id: member.job_id,
            rank: member.rank,
            worker_id: w.worker_id,
            az_id: w.az_id,
        });
    }

    Some((assignments, az_counts.len(), worker_counts.len(), sum_topo))
}
