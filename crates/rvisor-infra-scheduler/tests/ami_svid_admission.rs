#![forbid(unsafe_code)]

use std::sync::Arc;

use rvisor_infra_ami::{
    ARCH_AARCH64, ARCH_X86_64, BinaryVersion, HelloVerifyError, HostHardwareFacts, MachineRegistry,
    VersionRolloutWindow, VersionSkewError, cpu_caps,
};
use rvisor_infra_scheduler::{
    AmiCatalogFilterHook, BuiltinPlacementFallback, BurstPlacementContext, EqPeakHoldEstimator,
    HookChain, HookChainHandle, HookPriority, JobPlacementConstraints, JobPlacementRequirements,
    JoinAdmissionError, PlacementHardGuardrail, RequirementsResolveError, VerifiedWorkerProfile,
    WorkerCapacityLedger, WorkerCatalogSnapshot, WorkerJoinAdmissionPolicy,
    compute_catalog_worker_score,
};
use rvisor_infra_svid::{SvidId, SvidRole, SvidRoleKind};
use rvisor_protocol::{HostArch, JobId, JobRuntime, JobTier, WorkerId};

const TRUST_DOMAIN: &str = "prod.rvisor.internal";
const REGION: &str = "us-east-1";

fn worker_svid(region: &str, id: &str) -> SvidId {
    SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(region, id)).expect("valid worker SVID")
}

fn hello_from_registry(
    registry: &MachineRegistry,
    machine_type: &str,
    binary_version: BinaryVersion,
) -> HostHardwareFacts {
    let entry = registry
        .get(machine_type)
        .expect("machine_type must exist in builtin registry");
    HostHardwareFacts {
        machine_type: entry.profile.machine_type.clone(),
        arch: entry.profile.arch.clone(),
        observed_vcpus: entry.profile.vcpus(),
        observed_ram_mib: entry.profile.ram_mib,
        observed_disk_mib: entry.profile.disk_mib,
        observed_cpu_caps_mask: entry.cpu_caps_mask,
        observed_numa_nodes: entry.profile.numa_nodes,
        observed_gpu_kind: entry.profile.gpu_kind.clone(),
        observed_gpu_count: entry.profile.gpu_count,
        binary_version,
    }
}

fn admit_worker(
    policy: &WorkerJoinAdmissionPolicy,
    name: &str,
    machine_type: &str,
    version: BinaryVersion,
) -> VerifiedWorkerProfile {
    let svid = worker_svid(REGION, name);
    let hello = hello_from_registry(policy.registry(), machine_type, version);
    policy
        .verify_worker_join(&svid, version, &hello)
        .expect("valid worker join should succeed")
}

#[test]
fn valid_worker_join_succeeds_across_aws_gcp_bare_metal_and_n_minus_one_versions() {
    let v_current = BinaryVersion::new(10).unwrap();
    let v_prev = BinaryVersion::new(9).unwrap();
    let window = VersionRolloutWindow::n_minus_one(v_current).unwrap();
    let policy = WorkerJoinAdmissionPolicy::new(TRUST_DOMAIN, REGION, window);
    let expected_digest = policy.registry().registry_digest();

    // AWS Graviton3 on version N
    let aws_arm = admit_worker(&policy, "aws-arm-01", "c7g.8xlarge", v_current);
    assert_eq!(aws_arm.spiffe_worker_id, "aws-arm-01");
    assert_eq!(aws_arm.region, REGION);
    assert_eq!(aws_arm.profile.machine_type, "c7g.8xlarge");
    assert_eq!(aws_arm.host_arch(), Some(HostArch::Arm64));
    assert_eq!(aws_arm.binary_version, v_current);
    assert_eq!(aws_arm.registry_digest, expected_digest);
    assert_eq!(aws_arm.cpu_perf_score, 1.0);

    // GCP Axion on version N-1
    let gcp_axion = admit_worker(&policy, "gcp-axion-02", "c4a-standard-32", v_prev);
    assert_eq!(gcp_axion.spiffe_worker_id, "gcp-axion-02");
    assert_eq!(gcp_axion.profile.machine_type, "c4a-standard-32");
    assert_eq!(gcp_axion.binary_version, v_prev);
    assert_eq!(gcp_axion.cpu_perf_score, 1.25);

    // Bare-metal Zen 5 on version N
    let bm_zen5 = admit_worker(&policy, "bm-zen5-03", "bm-zen5-32c", v_current);
    assert_eq!(bm_zen5.spiffe_worker_id, "bm-zen5-03");
    assert_eq!(bm_zen5.host_arch(), Some(HostArch::X86_64));
    assert_eq!(bm_zen5.cpu_perf_score, 1.5);
    assert!(bm_zen5.catalog_entry.sensitive_pool_eligible);
    assert_eq!(bm_zen5.observed_numa_nodes, 2);
}

#[test]
fn rejects_non_worker_spiffe_roles_wrong_trust_domain_and_wrong_region() {
    let v10 = BinaryVersion::new(10).unwrap();
    let policy = WorkerJoinAdmissionPolicy::new(
        TRUST_DOMAIN,
        REGION,
        VersionRolloutWindow::n_minus_one(v10).unwrap(),
    );
    let hello = hello_from_registry(policy.registry(), "c7g.8xlarge", v10);

    // Non-worker roles must all be rejected with JoinAdmissionError::UnauthorizedRole.
    let non_worker_roles = [
        (SvidRole::edge(REGION, "edge-1"), SvidRoleKind::Edge),
        (SvidRole::api(REGION, "api-1"), SvidRoleKind::Api),
        (
            SvidRole::scheduler(REGION, "sched-1"),
            SvidRoleKind::Scheduler,
        ),
        (SvidRole::switch(REGION, "sw-1"), SvidRoleKind::Switch),
        (SvidRole::log(REGION, "0", "n1"), SvidRoleKind::Log),
        (SvidRole::membership(REGION, "m1"), SvidRoleKind::Membership),
        (
            SvidRole::autoscaler(REGION, "as-1"),
            SvidRoleKind::Autoscaler,
        ),
    ];
    for (role, expected_kind) in non_worker_roles {
        let svid = SvidId::from_role(TRUST_DOMAIN, &role).unwrap();
        let err = policy.verify_worker_join(&svid, v10, &hello).unwrap_err();
        assert_eq!(
            err,
            JoinAdmissionError::UnauthorizedRole {
                actual: expected_kind
            }
        );
    }

    // Wrong trust domain
    let foreign_td =
        SvidId::from_role("staging.rvisor.internal", &SvidRole::worker(REGION, "w-1")).unwrap();
    assert_eq!(
        policy.verify_worker_join(&foreign_td, v10, &hello),
        Err(JoinAdmissionError::TrustDomainMismatch {
            expected: TRUST_DOMAIN.to_owned(),
            actual: "staging.rvisor.internal".to_owned(),
        })
    );

    // Cross-region worker join
    let wrong_region = worker_svid("eu-west-1", "w-1");
    assert_eq!(
        policy.verify_worker_join(&wrong_region, v10, &hello),
        Err(JoinAdmissionError::RegionMismatch {
            expected: REGION.to_owned(),
            actual: "eu-west-1".to_owned(),
        })
    );

    // Malformed SVID workload path
    let malformed = SvidId::new(TRUST_DOMAIN, "custom/unknown/path");
    assert!(matches!(
        policy.verify_worker_join(&malformed, v10, &hello),
        Err(JoinAdmissionError::InvalidSvidRole(_))
    ));
}

#[test]
fn rollout_window_rejects_skewed_versions_and_accepts_after_atomic_advance() {
    let v8 = BinaryVersion::new(8).unwrap();
    let v9 = BinaryVersion::new(9).unwrap();
    let v10 = BinaryVersion::new(10).unwrap();
    let v11 = BinaryVersion::new(11).unwrap();

    let policy = WorkerJoinAdmissionPolicy::new(
        TRUST_DOMAIN,
        REGION,
        VersionRolloutWindow::n_minus_one(v10).unwrap(),
    );
    let svid = worker_svid(REGION, "w-rollout");

    // N-2 (v8) is too old
    let hello_v8 = hello_from_registry(policy.registry(), "c7g.8xlarge", v8);
    assert_eq!(
        policy.verify_worker_join(&svid, v8, &hello_v8),
        Err(JoinAdmissionError::UnsupportedBinaryVersion(
            VersionSkewError::TooOld {
                observed: v8,
                min_supported: v9,
                current: v10,
            }
        ))
    );

    // N+1 (v11) is unrecognized / too new
    let hello_v11 = hello_from_registry(policy.registry(), "c7g.8xlarge", v11);
    assert_eq!(
        policy.verify_worker_join(&svid, v11, &hello_v11),
        Err(JoinAdmissionError::UnsupportedBinaryVersion(
            VersionSkewError::TooNew {
                observed: v11,
                min_supported: v9,
                current: v10,
            }
        ))
    );

    // Declared version != hello.binary_version is rejected
    let hello_v9 = hello_from_registry(policy.registry(), "c7g.8xlarge", v9);
    assert_eq!(
        policy.verify_worker_join(&svid, v10, &hello_v9),
        Err(JoinAdmissionError::BinaryVersionMismatch {
            declared: v10,
            hello: v9,
        })
    );

    // Regressing the rollout window fails
    assert_eq!(
        policy.advance_rollout_window(v9),
        Err(JoinAdmissionError::RolloutWindowRegression {
            current: v10,
            attempted: v9,
        })
    );

    // Advance rollout window to v11 -> [v10, v11]
    let updated = policy
        .advance_rollout_window(v11)
        .expect("advance to v11 succeeds");
    assert_eq!(updated.min_supported(), v10);
    assert_eq!(updated.current(), v11);

    // Now v11 is accepted
    assert!(policy.verify_worker_join(&svid, v11, &hello_v11).is_ok());

    // And v9 is now N-2 -> rejected
    assert_eq!(
        policy.verify_worker_join(&svid, v9, &hello_v9),
        Err(JoinAdmissionError::UnsupportedBinaryVersion(
            VersionSkewError::TooOld {
                observed: v9,
                min_supported: v10,
                current: v11,
            }
        ))
    );
}

#[test]
fn rejects_spoofed_or_mismatched_hardware_claims_against_machine_registry() {
    let v10 = BinaryVersion::new(10).unwrap();
    let policy = WorkerJoinAdmissionPolicy::new(
        TRUST_DOMAIN,
        REGION,
        VersionRolloutWindow::n_minus_one(v10).unwrap(),
    );
    let svid = worker_svid(REGION, "w-spoof");

    // 1. Unknown machine type
    let mut bad_type = hello_from_registry(policy.registry(), "c7g.8xlarge", v10);
    bad_type.machine_type = "c99z.imaginary".to_owned();
    assert_eq!(
        policy.verify_worker_join(&svid, v10, &bad_type),
        Err(JoinAdmissionError::HardwareVerificationFailed(
            HelloVerifyError::UnknownMachineType {
                machine_type: "c99z.imaginary".to_owned(),
            }
        ))
    );

    // 2. Spoofed vCPU count
    let mut bad_vcpu = hello_from_registry(policy.registry(), "c7g.8xlarge", v10);
    bad_vcpu.observed_vcpus = 16;
    assert_eq!(
        policy.verify_worker_join(&svid, v10, &bad_vcpu),
        Err(JoinAdmissionError::HardwareVerificationFailed(
            HelloVerifyError::CpuCountMismatch {
                expected_vcpus: 32,
                observed_vcpus: 16,
            }
        ))
    );

    // 3. Spoofed RAM below tolerance
    let mut bad_ram = hello_from_registry(policy.registry(), "c7g.8xlarge", v10);
    bad_ram.observed_ram_mib = 16_384;
    assert!(matches!(
        policy.verify_worker_join(&svid, v10, &bad_ram),
        Err(JoinAdmissionError::HardwareVerificationFailed(
            HelloVerifyError::RamOutOfBounds { .. }
        ))
    ));

    // 4. Spoofed architecture
    let mut bad_arch = hello_from_registry(policy.registry(), "m8a.16xlarge", v10);
    bad_arch.arch = ARCH_AARCH64.to_owned();
    assert_eq!(
        policy.verify_worker_join(&svid, v10, &bad_arch),
        Err(JoinAdmissionError::HardwareVerificationFailed(
            HelloVerifyError::ArchMismatch {
                expected: ARCH_X86_64.to_owned(),
                observed: ARCH_AARCH64.to_owned(),
            }
        ))
    );

    // 5. Spoofed GPU count on p5.48xlarge (reports 4 instead of 8 H100s)
    let mut bad_gpu = hello_from_registry(policy.registry(), "p5.48xlarge", v10);
    bad_gpu.observed_gpu_count = 4;
    assert!(matches!(
        policy.verify_worker_join(&svid, v10, &bad_gpu),
        Err(JoinAdmissionError::HardwareVerificationFailed(
            HelloVerifyError::GpuMismatch {
                expected_count: 8,
                observed_count: 4,
                ..
            }
        ))
    ));

    // 6. Missing required CPU capabilities
    let mut bad_caps = hello_from_registry(policy.registry(), "c7i.8xlarge", v10);
    bad_caps.observed_cpu_caps_mask &= !cpu_caps::X86_AMX_TILE;
    assert!(matches!(
        policy.verify_worker_join(&svid, v10, &bad_caps),
        Err(JoinAdmissionError::HardwareVerificationFailed(
            HelloVerifyError::MissingCpuCaps { .. }
        ))
    ));

    // 7. Wrong NUMA node count on sensitive-eligible bm-zen5-32c
    let mut bad_numa = hello_from_registry(policy.registry(), "bm-zen5-32c", v10);
    bad_numa.observed_numa_nodes = 1;
    assert_eq!(
        policy.verify_worker_join(&svid, v10, &bad_numa),
        Err(JoinAdmissionError::HardwareVerificationFailed(
            HelloVerifyError::NumaMismatch {
                expected_nodes: 2,
                observed_nodes: 1,
                strict: true,
            }
        ))
    );
}

fn build_fleet_catalog() -> (
    Arc<MachineRegistry>,
    Arc<WorkerCatalogSnapshot>,
    Vec<WorkerCapacityLedger>,
) {
    let v10 = BinaryVersion::new(10).unwrap();
    let policy = WorkerJoinAdmissionPolicy::new(
        TRUST_DOMAIN,
        REGION,
        VersionRolloutWindow::n_minus_one(v10).unwrap(),
    );
    let registry = Arc::new(policy.registry().clone());

    // (worker_id, name, machine_type, reclaimable, sensitive_isolated)
    let fleet_spec = [
        (1u64, "w-grav3", "c7g.8xlarge", false, false),
        (2u64, "w-grav4", "c8g.16xlarge", false, false),
        (3u64, "w-sr", "c7i.8xlarge", false, false),
        (4u64, "w-zen4", "m7a.8xlarge", false, false),
        (5u64, "w-zen5-aws", "m8a.16xlarge", false, false),
        (6u64, "w-zen5-bm", "bm-zen5-32c", false, false),
        (7u64, "w-zen5-bm-sens", "bm-zen5-32c", false, true),
        (8u64, "w-l40s", "g6e.12xlarge", false, false),
        (9u64, "w-h100", "p5.48xlarge", false, false),
    ];

    let mut catalog = WorkerCatalogSnapshot::new();
    let mut ledgers = Vec::new();
    for (wid, name, mtype, reclaimable, sensitive_isolated) in fleet_spec {
        let verified = admit_worker(&policy, name, mtype, v10);
        let hw = verified
            .to_worker_hardware_profile(wid, reclaimable, false, sensitive_isolated)
            .expect("valid arch");
        catalog.insert(wid, verified);
        ledgers.push(WorkerCapacityLedger::new(hw));
    }

    (registry, Arc::new(catalog), ledgers)
}

fn placement_ctx(
    job_seq: u64,
    constraints: JobPlacementConstraints,
    workers: Vec<WorkerCapacityLedger>,
) -> BurstPlacementContext {
    BurstPlacementContext {
        job_id: JobId::new(0, job_seq),
        constraints,
        workers,
        estimator: Arc::new(EqPeakHoldEstimator::default()),
        now_unix_ms: 10_000,
        rng_seed: 0xDEAD_BEEF_CAFE_BABE,
    }
}

#[test]
fn ami_catalog_filter_hook_filters_by_cpu_class_gpu_arch_sensitive_and_scores_deterministically() {
    let (registry, catalog, ledgers) = build_fleet_catalog();

    // 1. Symbolic cpu_class("zen5") resolves via MachineRegistry::resolve_cpu_class:
    //    Only non-sensitive Zen 5 workers (5 = m8a.16xlarge, 6 = bm-zen5-32c) survive.
    //    bm-zen5-32c (hourly_on_demand = 110_000) beats m8a.16xlarge (384_000) deterministically.
    let zen5_hook = Arc::new(AmiCatalogFilterHook::with_registry(
        "ami_zen5_hook",
        Arc::clone(&registry),
        Arc::clone(&catalog),
        JobPlacementRequirements::new().with_cpu_class("zen5"),
    ));
    assert_eq!(zen5_hook.priority(), HookPriority::Filter);

    let chain = HookChain::new(
        vec![Arc::clone(&zen5_hook) as _],
        Arc::new(BuiltinPlacementFallback::default()),
        Arc::new(PlacementHardGuardrail),
    );
    let handle = HookChainHandle::new(chain);

    let x86_job = JobPlacementConstraints {
        arch: HostArch::X86_64,
        region: REGION.to_owned(),
        ..Default::default()
    };
    let ctx = placement_ctx(1, x86_job.clone(), ledgers.clone());

    let scored = zen5_hook.filter_and_score(&ctx);
    let surviving_ids: Vec<WorkerId> = scored.iter().map(|s| s.worker_id).collect();
    assert_eq!(surviving_ids, vec![6, 5]);
    assert!(scored[0].score > scored[1].score);
    assert_eq!(
        compute_catalog_worker_score(1.5, 110_000).0,
        scored[0].score
    );

    let outcome = handle.evaluate(&ctx);
    assert_eq!(outcome.action, Some(6));
    assert_eq!(outcome.matched_hook_index, Some(0));
    assert!(!outcome.used_terminal_fallback);
    assert_eq!(outcome.guardrail_rejected_count, 0);

    // 2. Atomic HookChainHandle CAS hot-swap to NVIDIA H100 GPU policy.
    let epoch_before = handle.epoch();
    let hash_before = handle.chain_hash();

    let h100_hook = Arc::new(AmiCatalogFilterHook::with_registry(
        "ami_h100_hook",
        Arc::clone(&registry),
        Arc::clone(&catalog),
        JobPlacementRequirements::new().with_gpu("nvidia-h100", 4),
    ));
    let receipt = handle
        .swap_chain(
            epoch_before,
            HookChain::new(
                vec![h100_hook],
                Arc::new(BuiltinPlacementFallback::default()),
                Arc::new(PlacementHardGuardrail),
            ),
        )
        .expect("CAS swap succeeds");
    assert_eq!(receipt.previous_epoch, 0);
    assert_eq!(receipt.new_epoch, 1);
    assert_ne!(receipt.chain_hash, hash_before);

    let gpu_job = JobPlacementConstraints {
        arch: HostArch::X86_64,
        gpu_kind: Some("nvidia-h100".to_owned()),
        gpu_count: 4,
        region: REGION.to_owned(),
        ..Default::default()
    };
    let gpu_ctx = placement_ctx(2, gpu_job, ledgers.clone());
    let gpu_outcome = handle.evaluate(&gpu_ctx);
    assert_eq!(gpu_outcome.action, Some(9));
    assert_eq!(gpu_outcome.chain_epoch, 1);

    // Requesting 16 H100s (more than p5.48xlarge's 8) returns None.
    let too_many_gpus = JobPlacementConstraints {
        arch: HostArch::X86_64,
        gpu_kind: Some("nvidia-h100".to_owned()),
        gpu_count: 16,
        region: REGION.to_owned(),
        ..Default::default()
    };
    let too_many_outcome = handle.evaluate(&placement_ctx(3, too_many_gpus, ledgers.clone()));
    assert_eq!(too_many_outcome.action, None);

    // 3. Hot-swap to ARM64 + min_cpu_perf_score >= 1.25 -> selects Graviton4 (worker 2, perf 1.3),
    //    filtering out Graviton3 (worker 1, perf 1.0) and all x86_64 nodes.
    let arm_hook = Arc::new(AmiCatalogFilterHook::with_registry(
        "ami_arm_perf_hook",
        Arc::clone(&registry),
        Arc::clone(&catalog),
        JobPlacementRequirements::new()
            .with_arch(HostArch::Arm64)
            .with_min_cpu_perf_score(1.25),
    ));
    handle
        .swap_chain(
            1,
            HookChain::new(
                vec![arm_hook],
                Arc::new(BuiltinPlacementFallback::default()),
                Arc::new(PlacementHardGuardrail),
            ),
        )
        .expect("CAS swap to arm hook");

    let arm_job = JobPlacementConstraints {
        arch: HostArch::Arm64,
        region: REGION.to_owned(),
        ..Default::default()
    };
    let arm_outcome = handle.evaluate(&placement_ctx(4, arm_job, ledgers.clone()));
    assert_eq!(arm_outcome.action, Some(2));

    // 4. Sensitive non-bursting isolation:
    //    - Non-bursting sensitive job lands ONLY on worker 7 (bm-zen5-32c, sensitive_numa_isolated=true).
    //    - Bursting sensitive job is rejected (None).
    let sensitive_hook = Arc::new(AmiCatalogFilterHook::with_registry(
        "ami_sensitive_hook",
        Arc::clone(&registry),
        Arc::clone(&catalog),
        JobPlacementRequirements::new()
            .with_cpu_class("zen5")
            .with_sensitive(true),
    ));
    handle
        .swap_chain(
            2,
            HookChain::new(
                vec![sensitive_hook],
                Arc::new(BuiltinPlacementFallback::default()),
                Arc::new(PlacementHardGuardrail),
            ),
        )
        .expect("CAS swap to sensitive hook");

    let sens_job = JobPlacementConstraints {
        tier: JobTier::OnDemand,
        runtime: JobRuntime::Warden,
        vcpus_requested_millis: 1_000,
        vcpus_limit_millis: 1_000,
        ram_requested_mib: 1_024,
        ram_limit_mib: 1_024,
        arch: HostArch::X86_64,
        region: REGION.to_owned(),
        sensitive: true,
        ..Default::default()
    };
    let sens_outcome = handle.evaluate(&placement_ctx(5, sens_job.clone(), ledgers.clone()));
    assert_eq!(sens_outcome.action, Some(7));

    let mut bursting_sens = sens_job;
    bursting_sens.vcpus_limit_millis = 2_000;
    let bursting_outcome = handle.evaluate(&placement_ctx(6, bursting_sens, ledgers));
    assert_eq!(bursting_outcome.action, None);
}

#[test]
fn job_placement_requirements_detects_unknown_cpu_class_and_arch_conflicts() {
    let registry = MachineRegistry::builtin();

    let unknown = JobPlacementRequirements::new().with_cpu_class("quantum-9000");
    assert_eq!(
        unknown.resolve(&registry),
        Err(RequirementsResolveError::UnknownCpuClass(
            "quantum-9000".to_owned()
        ))
    );

    let conflict = JobPlacementRequirements::new()
        .with_cpu_class("zen5")
        .with_arch(HostArch::Arm64);
    assert_eq!(
        conflict.resolve(&registry),
        Err(RequirementsResolveError::ConflictingArch {
            explicit: HostArch::Arm64,
            from_cpu_class: HostArch::X86_64,
        })
    );

    let ok = JobPlacementRequirements::new()
        .with_cpu_class("sapphire-rapids")
        .with_min_cpu_perf_score(1.1);
    let resolved = ok.resolve(&registry).expect("valid requirements");
    assert_eq!(resolved.required_arch, Some(HostArch::X86_64));
    assert_eq!(resolved.min_cpu_perf_score, 1.15);
    assert_ne!(resolved.required_cpu_caps & cpu_caps::X86_AMX_TILE, 0);
}
