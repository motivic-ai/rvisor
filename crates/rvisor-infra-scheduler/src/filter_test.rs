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
        gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
        gpu_classes: Vec::new(),
        vivid_machine_view_digest: [0; 32],
        vivid_cpu_tags: Vec::new(),
    }
}

fn base_request(tier: JobTier, cpu: u32, mem: u32) -> JobCreateRequest {
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: rvisor_protocol::JobRuntime::Warden,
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
    for runtime in [JobRuntime::Warden, JobRuntime::Bare] {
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
fn vivid_d11_cpu_tag_and_machine_view_digest_filtering() {
    let now = Instant::now();
    let excluded = HashSet::new();
    let mut probe_spr = base_probe(HostArch::X86_64, false);
    probe_spr.has_kvm = true;
    probe_spr.vivid = true;
    probe_spr.vivid_partial_restore = true;
    probe_spr.vivid_machine_view_digest = [0xAA; 32];
    probe_spr.vivid_cpu_tags = vec![
        "intel-ice-lake".to_owned(),
        "intel-sapphire-rapids".to_owned(),
    ];

    let mut probe_zen = base_probe(HostArch::X86_64, false);
    probe_zen.has_kvm = true;
    probe_zen.vivid = true;
    probe_zen.vivid_partial_restore = true;
    probe_zen.vivid_machine_view_digest = [0xBB; 32];
    probe_zen.vivid_cpu_tags = vec!["amd-zen4".to_owned()];

    let cand_spr = PlacementCandidate {
        worker_id: 1,
        probe: &probe_spr,
        free_cpu_millis: 4000,
        free_memory_mib: 8192,
        active_jobs: 0,
        draining: false,
        connected: true,
        lease_expires_at: now + Duration::from_secs(30),
    };
    let cand_zen = PlacementCandidate {
        worker_id: 2,
        probe: &probe_zen,
        free_cpu_millis: 4000,
        free_memory_mib: 8192,
        active_jobs: 0,
        draining: false,
        connected: true,
        lease_expires_at: now + Duration::from_secs(30),
    };

    let mut req = base_request(JobTier::OnDemand, 1000, 512);
    req.runtime = JobRuntime::Vivid;
    req.manifest_digest = [0x42; 32];

    // 1. Baked cpu_tag matches only workers advertising that tag.
    assert_eq!(
        filter_candidate_with_vivid_view(
            &cand_spr,
            &req,
            Some("intel-sapphire-rapids"),
            Some([0x11; 32]),
            &excluded,
            now
        ),
        Ok(())
    );
    assert_eq!(
        filter_candidate_with_vivid_view(
            &cand_zen,
            &req,
            Some("intel-sapphire-rapids"),
            Some([0x11; 32]),
            &excluded,
            now
        ),
        Err(FilterReject::VividCpuTagMismatch)
    );

    // 2. Without cpu_tag, fail-closed machine_view_digest backstop enforces exact digest.
    assert_eq!(
        filter_candidate_with_vivid_view(&cand_zen, &req, None, Some([0xBB; 32]), &excluded, now),
        Ok(())
    );
    assert_eq!(
        filter_candidate_with_vivid_view(&cand_spr, &req, None, Some([0xBB; 32]), &excluded, now),
        Err(FilterReject::VividMachineViewMismatch)
    );
    assert_eq!(
        filter_candidate_with_vivid_view(&cand_spr, &req, None, Some([0; 32]), &excluded, now),
        Err(FilterReject::VividMachineViewMismatch)
    );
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
