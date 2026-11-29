//! Non-bypassable built-in placement filter stages and deterministic worker scoring.
//!
//! Every candidate worker must satisfy ALL built-in filters before scoring:
//! 1. Active & lease valid (connected, not draining, monotonic lease unexpired).
//! 2. Host platform guardrails (#18): 4096-byte page size and sufficient user VA width
//!    (`>= 48` on arm64, `>= 47` on x86-64).
//! 3. Refusal/cancel exclusion: not in the job's excluded worker set.
//! 4. Strict job-tier filter: [`JobTier::General`] MUST exclude any worker with
//!    `probe.reclaimable == true`.
//! 5. Capacity: sufficient unreserved CPU and memory headroom.

use std::collections::HashSet;
use std::time::Instant;

use rvisor_protocol::{HostArch, HostProbe, JobCreateRequest, JobTier, WorkerId};

/// Required host OS page size in bytes for placement eligibility (#18).
pub const REQUIRED_PAGE_SIZE_BYTES: u32 = 4096;

/// Minimum required guest-usable virtual address width on arm64 (#18).
pub const MIN_ARM64_USER_VA_BITS: u8 = 48;

/// Minimum required guest-usable virtual address width on x86-64 (#18).
pub const MIN_X86_64_USER_VA_BITS: u8 = 47;

/// Snapshot of a worker's placement-relevant state evaluated by the filter pipeline.
#[derive(Clone, Debug)]
pub struct PlacementCandidate<'a> {
    pub worker_id: WorkerId,
    pub probe: &'a HostProbe,
    pub connected: bool,
    pub draining: bool,
    pub lease_expires_at: Option<Instant>,
    pub free_cpu_millis: u32,
    pub free_memory_mib: u32,
    pub active_jobs: u32,
}

/// Reason a built-in filter stage rejected a candidate worker.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum FilterReject {
    Disconnected,
    Draining,
    LeaseExpired,
    UnsupportedPageSize,
    UnsupportedUserVaBits,
    ExcludedWorker,
    InvalidRequestTier,
    GeneralTierExcludesReclaimable,
    InsufficientCapacity,
}

/// Evaluate all non-bypassable host platform guardrails (#18) for a [`HostProbe`].
pub fn check_host_guardrails(probe: &HostProbe) -> Result<(), FilterReject> {
    if probe.page_size_bytes != REQUIRED_PAGE_SIZE_BYTES {
        return Err(FilterReject::UnsupportedPageSize);
    }
    let min_va = match probe.arch {
        HostArch::Arm64 => MIN_ARM64_USER_VA_BITS,
        HostArch::X86_64 => MIN_X86_64_USER_VA_BITS,
    };
    if probe.user_va_bits < min_va {
        return Err(FilterReject::UnsupportedUserVaBits);
    }
    Ok(())
}

/// Run the full non-bypassable built-in placement filter pipeline for one candidate.
pub fn filter_candidate(
    candidate: &PlacementCandidate<'_>,
    request: &JobCreateRequest,
    excluded_workers: &HashSet<WorkerId>,
    now: Instant,
) -> Result<(), FilterReject> {
    // Stage 1: Active & monotonic lease valid.
    if !candidate.connected {
        return Err(FilterReject::Disconnected);
    }
    if candidate.draining {
        return Err(FilterReject::Draining);
    }
    if candidate.lease_expires_at.is_some_and(|exp| now >= exp) {
        return Err(FilterReject::LeaseExpired);
    }

    // Stage 2: Host platform guardrails (#18).
    check_host_guardrails(candidate.probe)?;

    // Stage 3: Excluded workers (refusals / cancelled placements).
    if excluded_workers.contains(&candidate.worker_id) {
        return Err(FilterReject::ExcludedWorker);
    }

    // Stage 4: Strict job-tier filter.
    let tier = request
        .flags
        .tier()
        .map_err(|_| FilterReject::InvalidRequestTier)?;
    if tier == JobTier::General && candidate.probe.reclaimable {
        return Err(FilterReject::GeneralTierExcludesReclaimable);
    }

    // Stage 5: Capacity check (accounting for in-flight reservations).
    if candidate.free_cpu_millis < request.cpu_millis
        || candidate.free_memory_mib < request.memory_mib
    {
        return Err(FilterReject::InsufficientCapacity);
    }

    Ok(())
}

/// Deterministic placement score tuple (higher compares better).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct CandidateScore {
    /// Spot jobs prefer reclaimable capacity over non-reclaimable capacity.
    tier_preference: u8,
    /// Honour soft worker affinity hint when eligible.
    affinity_match: u8,
    /// Spread load across workers (fewer active jobs scores higher).
    inverse_active_jobs: u32,
    /// Prefer more free memory headroom.
    free_memory_mib: u32,
    /// Prefer more free CPU headroom.
    free_cpu_millis: u32,
    /// Deterministic tie-breaker preferring lowest `worker_id`.
    inverse_worker_id: u64,
}

fn score_candidate(
    candidate: &PlacementCandidate<'_>,
    request: &JobCreateRequest,
    tier: JobTier,
) -> CandidateScore {
    let tier_preference = match tier {
        JobTier::Spot => u8::from(candidate.probe.reclaimable),
        JobTier::General => 0,
    };
    let affinity_match = u8::from(
        request.affinity_hint.worker_id != 0
            && request.affinity_hint.worker_id == candidate.worker_id,
    );
    CandidateScore {
        tier_preference,
        affinity_match,
        inverse_active_jobs: u32::MAX - candidate.active_jobs,
        free_memory_mib: candidate.free_memory_mib,
        free_cpu_millis: candidate.free_cpu_millis,
        inverse_worker_id: u64::MAX - candidate.worker_id,
    }
}

/// Select the highest-scoring eligible worker passing all built-in filter stages.
pub fn select_worker<'a>(
    candidates: impl IntoIterator<Item = PlacementCandidate<'a>>,
    request: &JobCreateRequest,
    excluded_workers: &HashSet<WorkerId>,
    now: Instant,
) -> Option<WorkerId> {
    let tier = request.flags.tier().ok()?;
    let mut best: Option<(CandidateScore, WorkerId)> = None;
    for candidate in candidates {
        if filter_candidate(&candidate, request, excluded_workers, now).is_err() {
            continue;
        }
        let score = score_candidate(&candidate, request, tier);
        if best.is_none_or(|(best_score, _)| score > best_score) {
            best = Some((score, candidate.worker_id));
        }
    }
    best.map(|(_, id)| id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use rvisor_protocol::{
        AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, HashAlgorithm, JobId, JobKind,
        PreemptionOutcome, RECORD_VERSION,
    };

    fn base_probe(arch: HostArch, reclaimable: bool) -> HostProbe {
        HostProbe {
            arch,
            cpu_feature_fingerprint: [0x11; 32],
            total_memory_mib: 8192,
            total_cpu_millis: 4000,
            has_kvm: false,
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
        }
    }

    fn base_request(tier: JobTier, cpu: u32, mem: u32) -> JobCreateRequest {
        JobCreateRequest {
            record_version: RECORD_VERSION,
            blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            kind: JobKind::Sandbox,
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
    fn general_tier_excludes_reclaimable_and_spot_prefers_reclaimable() {
        let now = Instant::now();
        let exp = Some(now + Duration::from_secs(30));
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
        let gen_req = base_request(JobTier::General, 500, 256);
        let spot_req = base_request(JobTier::Spot, 500, 256);

        assert_eq!(
            select_worker(reclaim_only.clone(), &gen_req, &excluded, now),
            None
        );
        assert_eq!(
            select_worker(reclaim_only, &spot_req, &excluded, now),
            Some(1)
        );

        // With both steady (worker 1) and reclaimable (worker 2), Spot prefers reclaimable (2),
        // while General must pick steady (1).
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
            select_worker(both.clone(), &gen_req, &excluded, now),
            Some(1)
        );
        assert_eq!(select_worker(both, &spot_req, &excluded, now), Some(2));
    }

    #[test]
    fn expired_lease_draining_and_excluded_workers_are_filtered_out() {
        let now = Instant::now();
        let probe = base_probe(HostArch::X86_64, false);
        let req = base_request(JobTier::General, 500, 256);

        let expired = PlacementCandidate {
            worker_id: 1,
            probe: &probe,
            connected: true,
            draining: false,
            lease_expires_at: Some(now),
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
            lease_expires_at: Some(now + Duration::from_secs(30)),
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
            lease_expires_at: Some(now + Duration::from_secs(30)),
            free_cpu_millis: 4000,
            free_memory_mib: 8192,
            active_jobs: 0,
        };
        assert_eq!(
            filter_candidate(&ok, &req, &excluded, now),
            Err(FilterReject::ExcludedWorker)
        );
    }
}
