//! Built-in native placement policy, sticky restore affinity (`worker -> VPC -> AZ -> region`),
//! deterministic seeded tie-breaking, and backwards-compatible G1 filter helpers.
//!
//! All non-bypassable filter checks are delegated to the Repo Rule 6 generated stage
//! table in [`crate::stages::BUILTIN_STAGES`].

use std::collections::HashSet;
use std::time::Instant;

use rvisor_protocol::{HostProbe, JobCreateRequest, JobTier, WorkerId};

use crate::gpu_class::GpuClassRequirement;
pub use crate::stages::{
    BUILTIN_STAGES, FilterReject, MIN_ARM64_USER_VA_BITS, MIN_X86_64_USER_VA_BITS,
    REQUIRED_PAGE_SIZE_BYTES, StageContext, StageSpec, check_host_guardrails, run_builtin_stages,
};
use crate::table::{WorkerLocality, WorkerRow};

/// Sticky restore affinity level (`worker > VPC > AZ > region > none`, M5 Demo 5).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(u8)]
pub enum AffinityTier {
    #[default]
    None = 0,
    Region = 1,
    Az = 2,
    Vpc = 3,
    Worker = 4,
}

impl AffinityTier {
    pub const fn from_u32(v: u32) -> Self {
        match v {
            4 => Self::Worker,
            3 => Self::Vpc,
            2 => Self::Az,
            1 => Self::Region,
            _ => Self::None,
        }
    }

    /// Strict discriminant decoder for binary envelopes; rejects any value `>= 5`.
    pub const fn try_from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::None),
            1 => Some(Self::Region),
            2 => Some(Self::Az),
            3 => Some(Self::Vpc),
            4 => Some(Self::Worker),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Region => "region",
            Self::Az => "az",
            Self::Vpc => "vpc",
            Self::Worker => "worker",
        }
    }
}

/// Built-in scoring policy mode (matching the `pack.wasm` and `spread.wasm` plugins bit-for-bit).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum BuiltinPolicy {
    /// Bin-pack onto fullest eligible worker matching affinity/tier.
    Pack,
    /// Spread onto emptiest eligible worker matching affinity/tier (default).
    #[default]
    Spread,
}

/// Snapshot of a worker's placement-relevant state evaluated by the G1/N3 compatibility API.
#[derive(Clone, Debug)]
pub struct PlacementCandidate<'a> {
    pub worker_id: WorkerId,
    pub probe: &'a HostProbe,
    pub connected: bool,
    pub draining: bool,
    pub lease_expires_at: Instant,
    pub free_cpu_millis: u32,
    pub free_memory_mib: u32,
    pub active_jobs: u32,
}

/// Classify sticky restore affinity tier (`worker > VPC > AZ > region > none`).
#[allow(clippy::too_many_arguments)]
#[inline]
pub const fn classify_affinity(
    worker_id: WorkerId,
    worker_vpc: u32,
    worker_az: u32,
    worker_region: u16,
    pref_worker_id: WorkerId,
    pref_vpc: u32,
    pref_az: u32,
    pref_region: u16,
) -> AffinityTier {
    if pref_worker_id != 0 && worker_id == pref_worker_id {
        AffinityTier::Worker
    } else if pref_vpc != 0 && worker_vpc == pref_vpc {
        AffinityTier::Vpc
    } else if pref_az != 0 && worker_az == pref_az {
        AffinityTier::Az
    } else if pref_region != 0 && worker_region == pref_region {
        AffinityTier::Region
    } else {
        AffinityTier::None
    }
}

/// Deterministic 18-bit seeded tie-breaker (`0..=262_143`).
///
/// When `seed == 0`, deterministically favors lowest `worker_id` (preserving G1 N3 ordering).
/// When `seed != 0`, mixes `(seed, req_idx, worker_id)` via SplitMix64 so different shards
/// randomize ties without stampeding identical workers.
#[inline]
pub const fn deterministic_tie_breaker(seed: u64, req_idx: u32, worker_id: WorkerId) -> u64 {
    if seed == 0 {
        let clamped = if worker_id > 262_143 {
            262_143
        } else {
            worker_id
        };
        262_143 - clamped
    } else {
        let mut z = seed ^ worker_id ^ ((req_idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        z & 0x3_FFFF
    }
}

/// Compute the deterministic integer score used identically by both native Rust and
/// the compiled `pack.wasm` / `spread.wasm` WebAssembly plugins.
///
/// Bit layout (always non-negative signed `i64`, higher compares better):
/// - bits `56..=58`: [`AffinityTier`] (`4`=worker, `3`=VPC, `2`=AZ, `1`=region, `0`=none)
/// - bit  `55`:      `JobTier::Spot` preference for reclaimable workers (`1` or `0`)
/// - bits `34..=53`: utilization primary in `[0, 1_000_000]`
///   - `Pack`: `1_000_000 - avg_remaining_ppm` (fullest eligible worker wins)
///   - `Spread`: `avg_remaining_ppm` (emptiest eligible worker wins)
/// - bits `18..=33`: active-job tie-breaker in `[0, 65_535]`
///   - `Pack`: `active_jobs.min(65_535)`
///   - `Spread`: `65_535 - active_jobs.min(65_535)`
/// - bits `0..=17`:  [`deterministic_tie_breaker`]
#[allow(clippy::too_many_arguments)]
#[inline]
pub const fn compute_placement_score(
    policy: BuiltinPolicy,
    affinity: AffinityTier,
    tier: JobTier,
    reclaimable: bool,
    free_cpu: u32,
    total_cpu: u32,
    free_mem: u32,
    total_mem: u32,
    active_jobs: u32,
    req_cpu: u32,
    req_mem: u32,
    worker_id: WorkerId,
    seed: u64,
    req_idx: u32,
) -> i64 {
    let rem_cpu = free_cpu.saturating_sub(req_cpu) as u64;
    let rem_mem = free_mem.saturating_sub(req_mem) as u64;
    let cpu_ppm = if total_cpu > 0 {
        (rem_cpu * 1_000_000) / (total_cpu as u64)
    } else {
        0
    };
    let mem_ppm = if total_mem > 0 {
        (rem_mem * 1_000_000) / (total_mem as u64)
    } else {
        0
    };
    let avg_rem_ppm = (cpu_ppm + mem_ppm) / 2;
    let clamped_rem = if avg_rem_ppm > 1_000_000 {
        1_000_000
    } else {
        avg_rem_ppm
    };
    let clamped_active = if active_jobs > 65_535 {
        65_535u64
    } else {
        active_jobs as u64
    };

    let (util_primary, active_secondary) = match policy {
        BuiltinPolicy::Pack => (1_000_000 - clamped_rem, clamped_active),
        BuiltinPolicy::Spread => (clamped_rem, 65_535 - clamped_active),
    };

    let spot_pref = (tier.is_reclaimable() && reclaimable) as u64;
    let tie = deterministic_tie_breaker(seed, req_idx, worker_id);

    let packed = ((affinity as u64) << 56)
        | (spot_pref << 55)
        | (util_primary << 34)
        | (active_secondary << 18)
        | tie;
    packed as i64
}

/// Run the full non-bypassable built-in placement filter pipeline for one G1 [`PlacementCandidate`].
pub fn filter_candidate(
    candidate: &PlacementCandidate<'_>,
    request: &JobCreateRequest,
    excluded_workers: &HashSet<WorkerId>,
    now: Instant,
) -> Result<(), FilterReject> {
    let row = WorkerRow {
        worker_id: candidate.worker_id,
        lease_term: 1,
        last_telemetry_ms: 0,
        // G1 PlacementCandidate does not carry a shape_class; match request shape_class
        // for backwards compatibility while WorkerTable/WorkerRow enforces it strictly.
        shape_class: request.shape_class,
        az_id: 0,
        vpc_id: 0,
        reclaim_notice_ms: candidate.probe.reclaim_notice_ms,
        free_cpu_millis: candidate.free_cpu_millis,
        free_memory_mib: candidate.free_memory_mib,
        total_cpu_millis: candidate.probe.total_cpu_millis,
        total_memory_mib: candidate.probe.total_memory_mib,
        active_jobs: candidate.active_jobs,
        region_id: 0,
        reclaimable: u8::from(candidate.probe.reclaimable),
        draining: u8::from(candidate.draining),
    };
    let ctx = StageContext {
        free_gpus: if request.gpu_count == 0 {
            0
        } else if candidate.probe.gpu_classes.is_empty()
            && request.gpu_kind == rvisor_protocol::GpuKind::ANY
        {
            candidate.probe.gpu_count
        } else {
            candidate
                .probe
                .gpu_classes
                .iter()
                .filter(|s| request.gpu_kind.matches(&s.model))
                .fold(0u16, |n, s| n.saturating_add(s.count))
        },
        worker: &row,
        arch: candidate.probe.arch,
        page_size_bytes: candidate.probe.page_size_bytes,
        user_va_bits: candidate.probe.user_va_bits,
        vivid: candidate.probe.vivid,
        vivid_partial_restore: candidate.probe.vivid_partial_restore,
        connected: candidate.connected,
        lease_expired: now >= candidate.lease_expires_at,
        effective_free_cpu_millis: candidate.free_cpu_millis,
        effective_free_memory_mib: candidate.free_memory_mib,
        request,
        request_tier: request.flags.tier().map_err(|_| ()),
        excluded: excluded_workers.contains(&candidate.worker_id),
        resolved_pinned_region: request.affinity_hint.region_id,
    };
    run_builtin_stages(&ctx)
}

/// Return `true` when `candidate.probe` satisfies `gpu_req` (matching `probe.gpu_classes`,
/// or `probe.gpu_count` for count-only requests when `gpu_classes` is empty).
#[inline]
pub fn candidate_matches_gpu_requirement(
    candidate: &PlacementCandidate<'_>,
    gpu_req: &GpuClassRequirement,
) -> bool {
    gpu_req.matches_probe(candidate.probe)
}

/// Select the highest-scoring eligible worker passing all built-in filter stages
/// using the default spread policy (`seed = 0`).
pub fn select_worker<'a>(
    candidates: impl IntoIterator<Item = PlacementCandidate<'a>>,
    request: &JobCreateRequest,
    excluded_workers: &HashSet<WorkerId>,
    now: Instant,
) -> Option<WorkerId> {
    select_worker_with_gpu_requirement(candidates, request, None, excluded_workers, now)
}

/// Select the highest-scoring eligible worker passing all built-in filter stages and an
/// optional [`GpuClassRequirement`] (matching `HostProbe::gpu_classes` or `gpu_count`),
/// using the default spread policy (`seed = 0`).
pub fn select_worker_with_gpu_requirement<'a>(
    candidates: impl IntoIterator<Item = PlacementCandidate<'a>>,
    request: &JobCreateRequest,
    gpu_req: Option<&GpuClassRequirement>,
    excluded_workers: &HashSet<WorkerId>,
    now: Instant,
) -> Option<WorkerId> {
    let tier = request.flags.tier().ok()?;
    let mut best: Option<(i64, WorkerId)> = None;
    for candidate in candidates {
        if let Some(req) = gpu_req
            && !candidate_matches_gpu_requirement(&candidate, req)
        {
            continue;
        }
        if filter_candidate(&candidate, request, excluded_workers, now).is_err() {
            continue;
        }
        let affinity = classify_affinity(
            candidate.worker_id,
            0,
            0,
            0,
            request.affinity_hint.worker_id,
            0,
            request.affinity_hint.az_id,
            request.affinity_hint.region_id,
        );
        let score = compute_placement_score(
            BuiltinPolicy::Spread,
            affinity,
            tier,
            candidate.probe.reclaimable,
            candidate.free_cpu_millis,
            candidate.probe.total_cpu_millis,
            candidate.free_memory_mib,
            candidate.probe.total_memory_mib,
            candidate.active_jobs,
            request.cpu_millis,
            request.memory_mib,
            candidate.worker_id,
            0,
            0,
        );
        let better = match best {
            None => true,
            Some((best_score, best_wid)) => {
                score > best_score || (score == best_score && candidate.worker_id < best_wid)
            }
        };
        if better {
            best = Some((score, candidate.worker_id));
        }
    }
    best.map(|(_, id)| id)
}

/// Resolve sticky restore target `(worker_id, vpc_id, az_id, region_id)` combining
/// explicit request hints with remembered locality for `affinity_hint.worker_id`.
#[inline]
pub fn resolve_sticky_target(
    request: &JobCreateRequest,
    explicit_vpc_id: u32,
    remembered: Option<WorkerLocality>,
) -> (WorkerId, u32, u32, u16) {
    let pref_worker = request.affinity_hint.worker_id;
    let pref_vpc = if explicit_vpc_id != 0 {
        explicit_vpc_id
    } else {
        remembered.map_or(0, |l| l.vpc_id)
    };
    let pref_az = if request.affinity_hint.az_id != 0 {
        request.affinity_hint.az_id
    } else {
        remembered.map_or(0, |l| l.az_id)
    };
    let pref_region = if request.affinity_hint.region_id != 0 {
        request.affinity_hint.region_id
    } else {
        remembered.map_or(0, |l| l.region_id)
    };
    (pref_worker, pref_vpc, pref_az, pref_region)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use rvisor_protocol::{
        AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, HashAlgorithm, HostArch, JobId,
        JobKind, JobRuntime, PreemptionOutcome, RECORD_VERSION,
    };

    fn base_probe(arch: HostArch, reclaimable: bool) -> HostProbe {
        HostProbe {
            arch,
            cpu_feature_fingerprint: [0x11; 32],
            total_memory_mib: 8192,
            total_cpu_millis: 4000,
            has_kvm: false,
            vivid: false,
            vivid_partial_restore: false,
            reclaimable,
            reclaim_notice_ms: if reclaimable { 60_000 } else { 0 },
            gpu_count: 0,
            kernel_major: 6,
            kernel_minor: 12,
            page_size_bytes: 4096,
            user_va_bits: match arch {
                HostArch::Arm64 => 48,
                HostArch::X86_64 => 47,
            },
            warden_build_digest: [0x22; 32],
            gpu_classes: Vec::new(),
        }
    }

    fn base_request(tier: JobTier, cpu: u32, mem: u32) -> JobCreateRequest {
        JobCreateRequest {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            record_version: RECORD_VERSION,
            blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            kind: JobKind::Sandbox,
            runtime: rvisor_protocol::JobRuntime::Rvisor,
            shape_class: 1,
            tenant_id: 1,
            request_id: [1; 16],
            manifest_digest: [0; 32],
            spec_digest: [0xAA; 32],
            cpu_millis: cpu,
            memory_mib: mem,
            deadline_unix_ms: 9_000_000_000_000,
            flags: CreateFlags::new(CreateMode::Create, tier, PreemptionOutcome::Move, false),
            policy_id: 0,
            affinity_hint: AffinityHint::default(),
            job_id: JobId::ZERO,
            batch_start_deadline_unix_ms: 0,
            expected_incarnation: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            attribution_id: [0; 16],
            origin_request_id: [0; 16],
        }
    }

    #[test]
    fn host_guardrails_reject_non_4k_and_narrow_va() {
        let mut p16k = base_probe(HostArch::Arm64, false);
        p16k.page_size_bytes = 16_384;
        assert_eq!(
            check_host_guardrails(&p16k),
            Err(FilterReject::UnsupportedPageSize)
        );

        let mut arm39 = base_probe(HostArch::Arm64, false);
        arm39.user_va_bits = 39;
        assert_eq!(
            check_host_guardrails(&arm39),
            Err(FilterReject::UnsupportedUserVaBits)
        );

        let mut x86_46 = base_probe(HostArch::X86_64, false);
        x86_46.user_va_bits = 46;
        assert_eq!(
            check_host_guardrails(&x86_46),
            Err(FilterReject::UnsupportedUserVaBits)
        );

        assert!(check_host_guardrails(&base_probe(HostArch::Arm64, false)).is_ok());
        assert!(check_host_guardrails(&base_probe(HostArch::X86_64, false)).is_ok());
    }

    #[test]
    fn on_demand_tier_excludes_reclaimable_and_spot_prefers_reclaimable() {
        let now = Instant::now();
        let exp = now + Duration::from_secs(30);
        let reclaimable_probe = base_probe(HostArch::Arm64, true);
        let steady_probe = base_probe(HostArch::Arm64, false);
        let excluded = HashSet::new();

        let reclaim_only = vec![PlacementCandidate {
            worker_id: 1,
            probe: &reclaimable_probe,
            connected: true,
            draining: false,
            lease_expires_at: exp,
            free_cpu_millis: 4000,
            free_memory_mib: 8192,
            active_jobs: 0,
        }];
        let on_demand_req = base_request(JobTier::OnDemand, 500, 256);
        let spot_req = base_request(JobTier::Spot, 500, 256);

        assert_eq!(
            select_worker(reclaim_only.clone(), &on_demand_req, &excluded, now),
            None
        );
        assert_eq!(
            select_worker(reclaim_only, &spot_req, &excluded, now),
            Some(1)
        );

        // With both steady (worker 1) and reclaimable (worker 2), Spot prefers reclaimable (2),
        // while OnDemand must pick steady (1).
        let both = vec![
            PlacementCandidate {
                worker_id: 1,
                probe: &steady_probe,
                connected: true,
                draining: false,
                lease_expires_at: exp,
                free_cpu_millis: 4000,
                free_memory_mib: 8192,
                active_jobs: 0,
            },
            PlacementCandidate {
                worker_id: 2,
                probe: &reclaimable_probe,
                connected: true,
                draining: false,
                lease_expires_at: exp,
                free_cpu_millis: 4000,
                free_memory_mib: 8192,
                active_jobs: 0,
            },
        ];
        assert_eq!(
            select_worker(both.clone(), &on_demand_req, &excluded, now),
            Some(1)
        );
        assert_eq!(select_worker(both, &spot_req, &excluded, now), Some(2));
    }

    #[test]
    fn expired_lease_draining_and_excluded_workers_are_filtered_out() {
        let now = Instant::now();
        let probe = base_probe(HostArch::X86_64, false);
        let req = base_request(JobTier::OnDemand, 500, 256);

        let expired = PlacementCandidate {
            worker_id: 1,
            probe: &probe,
            connected: true,
            draining: false,
            lease_expires_at: now,
            free_cpu_millis: 4000,
            free_memory_mib: 8192,
            active_jobs: 0,
        };
        assert_eq!(
            filter_candidate(&expired, &req, &HashSet::new(), now),
            Err(FilterReject::LeaseExpired)
        );

        let draining = PlacementCandidate {
            worker_id: 2,
            probe: &probe,
            connected: true,
            draining: true,
            lease_expires_at: now + Duration::from_secs(30),
            free_cpu_millis: 4000,
            free_memory_mib: 8192,
            active_jobs: 0,
        };
        assert_eq!(
            filter_candidate(&draining, &req, &HashSet::new(), now),
            Err(FilterReject::Draining)
        );

        let mut excluded = HashSet::new();
        excluded.insert(3);
        let ok = PlacementCandidate {
            worker_id: 3,
            probe: &probe,
            connected: true,
            draining: false,
            lease_expires_at: now + Duration::from_secs(30),
            free_cpu_millis: 4000,
            free_memory_mib: 8192,
            active_jobs: 0,
        };
        assert_eq!(
            filter_candidate(&ok, &req, &excluded, now),
            Err(FilterReject::ExcludedWorker)
        );
    }

    #[test]
    fn builtin_filter_admits_function_and_image_build_and_refuses_workflow_job_kind() {
        let now = Instant::now();
        let probe = base_probe(HostArch::X86_64, false);
        let reclaimable_probe = base_probe(HostArch::X86_64, true);
        let make_candidate = || PlacementCandidate {
            worker_id: 1,
            probe: &probe,
            connected: true,
            draining: false,
            lease_expires_at: now + Duration::from_secs(30),
            free_cpu_millis: 4000,
            free_memory_mib: 8192,
            active_jobs: 0,
        };

        for kind in [JobKind::Function, JobKind::ImageBuild] {
            let mut req = base_request(JobTier::OnDemand, 500, 256);
            req.kind = kind;
            let candidate = make_candidate();
            assert_eq!(
                filter_candidate(&candidate, &req, &HashSet::new(), now),
                Ok(())
            );
            assert_eq!(
                select_worker(vec![candidate], &req, &HashSet::new(), now),
                Some(1)
            );
        }

        // ImageBuild obeys the same OnDemand vs Spot reclaimable-worker rules as Sandbox.
        let reclaimable_cand = PlacementCandidate {
            worker_id: 2,
            probe: &reclaimable_probe,
            connected: true,
            draining: false,
            lease_expires_at: now + Duration::from_secs(30),
            free_cpu_millis: 4000,
            free_memory_mib: 8192,
            active_jobs: 0,
        };
        let mut od_build = base_request(JobTier::OnDemand, 500, 256);
        od_build.kind = JobKind::ImageBuild;
        assert_eq!(
            filter_candidate(&reclaimable_cand, &od_build, &HashSet::new(), now),
            Err(FilterReject::OnDemandTierExcludesReclaimable)
        );
        let mut spot_build = base_request(JobTier::Spot, 500, 256);
        spot_build.kind = JobKind::ImageBuild;
        assert_eq!(
            filter_candidate(&reclaimable_cand, &spot_build, &HashSet::new(), now),
            Ok(())
        );

        let mut wf_req = base_request(JobTier::OnDemand, 500, 256);
        wf_req.kind = JobKind::Workflow;
        let candidate = make_candidate();
        assert_eq!(
            filter_candidate(&candidate, &wf_req, &HashSet::new(), now),
            Err(FilterReject::UnsupportedJobKind)
        );
        assert_eq!(
            select_worker(vec![candidate], &wf_req, &HashSet::new(), now),
            None
        );

        for kind in [JobKind::Function, JobKind::ImageBuild] {
            let req = JobCreateRequest {
                kind,
                runtime: JobRuntime::Vivid,
                ..wf_req
            };
            assert_eq!(
                filter_candidate(&make_candidate(), &req, &HashSet::new(), now),
                Err(FilterReject::UnsupportedRuntime)
            );
            assert_eq!(
                select_worker([make_candidate()], &req, &HashSet::new(), now),
                None
            );
        }
    }

    #[test]
    fn vivid_placement_filters_capabilities_before_scoring_or_sticky_affinity() {
        let now = Instant::now();
        let plain = HostProbe {
            has_kvm: true,
            ..base_probe(HostArch::Arm64, false)
        };
        let vivid_only = HostProbe {
            vivid: true,
            ..plain.clone()
        };
        let capable = HostProbe {
            vivid_partial_restore: true,
            ..vivid_only.clone()
        };
        let candidate = |worker_id, probe| PlacementCandidate {
            worker_id,
            probe,
            connected: true,
            draining: false,
            lease_expires_at: now + Duration::from_secs(30),
            free_cpu_millis: 4000,
            free_memory_mib: 8192,
            active_jobs: 0,
        };
        let workers = [
            candidate(1, &plain),
            candidate(2, &vivid_only),
            candidate(3, &capable),
        ];
        let excluded = HashSet::new();
        let mut req = base_request(JobTier::OnDemand, 500, 256);
        req.runtime = JobRuntime::Vivid;
        req.affinity_hint.worker_id = 1;
        assert_eq!(
            filter_candidate(&workers[0], &req, &excluded, now),
            Err(FilterReject::VividUnavailable)
        );
        req.affinity_hint.worker_id = 2;
        for digest in [[0; 32], [1; 32]] {
            req.manifest_digest = digest;
            assert_eq!(
                filter_candidate(&workers[1], &req, &excluded, now),
                Err(FilterReject::VividLazyMemoryUnavailable)
            );
            assert_eq!(
                select_worker(workers.iter().cloned(), &req, &excluded, now),
                Some(3)
            );
        }
        for kind in [JobKind::Function, JobKind::ImageBuild] {
            assert_eq!(
                filter_candidate(
                    &workers[2],
                    &JobCreateRequest { kind, ..req },
                    &excluded,
                    now
                ),
                Err(FilterReject::UnsupportedRuntime)
            );
        }
        req.manifest_digest = [0; 32];
        req.flags = CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Terminate,
            false,
        );
        for runtime in [JobRuntime::Rvisor, JobRuntime::Bare] {
            req.runtime = runtime;
            for worker in &workers {
                assert_eq!(
                    select_worker([worker.clone()], &req, &excluded, now),
                    Some(worker.worker_id)
                );
            }
        }
    }

    #[test]
    fn batch_tier_scores_reclaimable_workers_like_spot() {
        let score = |tier, reclaimable| {
            compute_placement_score(
                BuiltinPolicy::Pack,
                AffinityTier::None,
                tier,
                reclaimable,
                2000,
                4000,
                4096,
                8192,
                1,
                500,
                256,
                7,
                0xCAFE,
                0,
            )
        };
        assert_eq!(score(JobTier::Batch, true), score(JobTier::Spot, true));
        assert_eq!(score(JobTier::Batch, false), score(JobTier::Spot, false));
        assert!(score(JobTier::Batch, true) > score(JobTier::Batch, false));
        assert_eq!(
            score(JobTier::OnDemand, true),
            score(JobTier::OnDemand, false)
        );
    }

    #[test]
    fn batch_tier_is_placed_like_spot_on_reclaimable_workers() {
        let now = Instant::now();
        let reclaimable = base_probe(HostArch::X86_64, true);
        let candidate = |probe| PlacementCandidate {
            worker_id: 7,
            probe,
            connected: true,
            draining: false,
            lease_expires_at: now + Duration::from_secs(30),
            free_cpu_millis: 4000,
            free_memory_mib: 8192,
            active_jobs: 0,
        };
        let mut batch = base_request(JobTier::Batch, 500, 256);
        batch.batch_start_deadline_unix_ms = 1_800_000_000_000;
        assert_eq!(
            filter_candidate(&candidate(&reclaimable), &batch, &HashSet::new(), now),
            Ok(())
        );
        let on_demand = base_request(JobTier::OnDemand, 500, 256);
        assert_eq!(
            filter_candidate(&candidate(&reclaimable), &on_demand, &HashSet::new(), now),
            Err(FilterReject::OnDemandTierExcludesReclaimable)
        );
    }
}
