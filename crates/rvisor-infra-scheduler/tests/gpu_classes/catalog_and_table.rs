use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_infra_ami::{BinaryVersion, HostHardwareFacts, MachineRegistry, VersionRolloutWindow};
use rvisor_infra_membership::{Locality as MembershipLocality, WorkerRecord, WorkerStatus};
use rvisor_infra_scheduler::{
    AmiCatalogFilterHook, AmiRolloutVersionHook, BuiltinPlacementFallback, BurstPlacementContext,
    ConstraintError, DEFAULT_JOIN_SHAPE_CLASS, FeasibilityReject, GpuClassRequirement, Guardrail,
    Hook, HookChain, JobPlacementConstraints, JobPlacementRequirements, MachinePerfTierHook,
    MembershipWorkerBridge, PlacementCandidate, PlacementHardGuardrail, ProductionPlacementConfig,
    RegionLocalityHook, ReservationTracker, SensitiveNumaPoolHook, WorkerCapacityLedger,
    WorkerCatalogSnapshot, WorkerHardwareIndex, WorkerJoinAdmissionPolicy, WorkerTable,
    build_production_placement_chain, select_worker_with_gpu_requirement,
};
use rvisor_infra_svid::{SvidId, SvidRole};
use rvisor_protocol::{HostProbe, JobId, LeaseTerm, WorkerId};

use crate::harness::{
    burst_ctx, gpu_constraints, gpu_worker_ledger, gpu_worker_meta, h100_mig_1g10gb,
    h100_with_driver, make_gpu_probe, sample_job_request,
};

#[test]
fn all_hooks_fallback_and_catalog_filter_honor_gpu_exact_class() {
    let v10 = BinaryVersion::new(10).unwrap();
    let window = VersionRolloutWindow::n_minus_one(v10).unwrap();

    // Legacy workers (id 3 / 13) have empty gpu_classes and the tightest RAM (4 GiB).
    // Wrong-driver workers (id 1 / 11) have 8 GiB RAM; matching-class workers (id 2 / 12) have 32 GiB.
    let w_legacy = gpu_worker_ledger(3, Some("nvidia-h100"), 4, 4_096, false);
    let w1 = gpu_worker_ledger(1, Some("nvidia-h100"), 4, 8_192, false);
    let w2 = gpu_worker_ledger(2, Some("nvidia-h100"), 4, 32_768, false);
    let w_split = gpu_worker_ledger(4, Some("nvidia-h100"), 4, 4_096, false);
    let w_legacy_sens = gpu_worker_ledger(13, Some("nvidia-h100"), 4, 4_096, true);
    let w1_sens = gpu_worker_ledger(11, Some("nvidia-h100"), 4, 8_192, true);
    let w2_sens = gpu_worker_ledger(12, Some("nvidia-h100"), 4, 32_768, true);

    let slot_570 = h100_with_driver("570.124.06", 4);
    let slot_580 = h100_with_driver("580.105.08", 4);

    let mut index = WorkerHardwareIndex::new();
    index.insert(
        3,
        gpu_worker_meta(v10, 1, Some("nvidia-h100"), 4, Vec::new(), false),
    );
    index.insert(
        1,
        gpu_worker_meta(
            v10,
            1,
            Some("nvidia-h100"),
            4,
            vec![slot_570.clone()],
            false,
        ),
    );
    index.insert(
        2,
        gpu_worker_meta(
            v10,
            1,
            Some("nvidia-h100"),
            4,
            vec![slot_580.clone()],
            false,
        ),
    );
    index.insert(
        4,
        gpu_worker_meta(
            v10,
            1,
            Some("nvidia-h100"),
            4,
            vec![
                h100_with_driver("580.105.08", 1),
                h100_with_driver("580.105.08", 1),
            ],
            false,
        ),
    );
    index.insert(
        13,
        gpu_worker_meta(v10, 1, Some("nvidia-h100"), 4, Vec::new(), true),
    );
    index.insert(
        11,
        gpu_worker_meta(v10, 1, Some("nvidia-h100"), 4, vec![slot_570], true),
    );
    index.insert(
        12,
        gpu_worker_meta(v10, 1, Some("nvidia-h100"), 4, vec![slot_580.clone()], true),
    );
    let index = Arc::new(index);

    let exact_req = gpu_constraints(Some("nvidia-h100"), 2, Some(slot_580.class.clone()));
    let kind_req = gpu_constraints(Some("nvidia-h100"), 2, None);
    let std_workers = [w_legacy.clone(), w1.clone(), w2.clone()];
    let rjob = |seq| JobId::with_region(1, 0, seq).unwrap();
    let one_hook = |hook: Arc<dyn Hook<BurstPlacementContext, Option<WorkerId>>>| {
        HookChain::new(
            vec![hook],
            Arc::new(BuiltinPlacementFallback::default()),
            Arc::new(PlacementHardGuardrail),
        )
    };
    let eval = |chain: &HookChain<BurstPlacementContext, Option<WorkerId>>,
                id: JobId,
                req: &JobPlacementConstraints,
                workers: &[WorkerCapacityLedger]| {
        chain
            .evaluate(&burst_ctx(id, req.clone(), workers.to_vec()), 0)
            .action
    };

    // 1. Production chain (AmiRolloutVersionHook precedes GpuAffinityScarcityHook).
    let prod_chain = build_production_placement_chain(ProductionPlacementConfig::new(
        Arc::clone(&index),
        window,
    ));
    assert_eq!(
        eval(&prod_chain, rjob(1), &exact_req, &std_workers),
        Some(2)
    );
    assert_eq!(eval(&prod_chain, rjob(2), &kind_req, &std_workers), Some(3));
    assert_eq!(
        eval(
            &prod_chain,
            rjob(3),
            &exact_req,
            &[w_legacy, w1.clone(), w_split]
        ),
        None
    );

    // 2. AmiRolloutVersionHook honors exact class and rejects legacy only when set.
    let rollout_chain = one_hook(Arc::new(AmiRolloutVersionHook::for_window(
        window,
        Arc::clone(&index),
    )));
    assert_eq!(
        eval(&rollout_chain, JobId::new(1, 4), &exact_req, &std_workers),
        Some(2)
    );
    assert_eq!(
        eval(&rollout_chain, JobId::new(1, 5), &kind_req, &std_workers),
        Some(3)
    );

    // 3. SensitiveNumaPoolHook honors exact class and rejects legacy only when set.
    let mut sens_req = exact_req.clone();
    sens_req.sensitive = true;
    let mut sens_kind_req = kind_req.clone();
    sens_kind_req.sensitive = true;
    let sens_workers = [w_legacy_sens, w1_sens, w2_sens];
    let sens_chain = one_hook(Arc::new(SensitiveNumaPoolHook::new(Arc::clone(&index))));
    assert_eq!(
        eval(&sens_chain, JobId::new(1, 6), &sens_req, &sens_workers),
        Some(12)
    );
    assert_eq!(
        eval(&sens_chain, JobId::new(1, 7), &sens_kind_req, &sens_workers),
        Some(13)
    );

    // 4. MachinePerfTierHook honors exact class and rejects legacy only when set.
    let perf_chain = one_hook(Arc::new(
        MachinePerfTierHook::new(Arc::new(MachineRegistry::builtin()), Arc::clone(&index))
            .with_min_cpu_perf_milli(1_000),
    ));
    assert_eq!(
        eval(&perf_chain, JobId::new(1, 8), &exact_req, &std_workers),
        Some(2)
    );
    assert_eq!(
        eval(&perf_chain, JobId::new(1, 9), &kind_req, &std_workers),
        Some(3)
    );

    // 5. RegionLocalityHook honors exact class and rejects legacy only when set.
    let region_chain = one_hook(Arc::new(RegionLocalityHook::new(Arc::clone(&index), true)));
    assert_eq!(
        eval(&region_chain, rjob(10), &exact_req, &std_workers),
        Some(2)
    );
    assert_eq!(
        eval(&region_chain, rjob(11), &kind_req, &std_workers),
        Some(3)
    );

    // 6. BuiltinPlacementFallback cannot verify exact class -> refuses (None); non-exact places.
    let empty_chain = HookChain::new(
        Vec::new(),
        Arc::new(BuiltinPlacementFallback::default()),
        Arc::new(PlacementHardGuardrail),
    );
    let out_fb = empty_chain.evaluate(
        &burst_ctx(
            JobId::new(1, 12),
            exact_req.clone(),
            vec![w1.clone(), w2.clone()],
        ),
        0,
    );
    assert_eq!(out_fb.action, None);
    assert!(out_fb.used_terminal_fallback);
    assert_eq!(
        eval(&empty_chain, JobId::new(1, 13), &kind_req, &[w1, w2]),
        Some(1)
    );

    // 7. AmiCatalogFilterHook has no per-host gpu_classes -> refuses exact-class requests
    //    whenever effective_gpu_count > 0 (including via hook min_gpu_count), while non-exact matches.
    let registry = Arc::new(MachineRegistry::builtin());
    let policy = WorkerJoinAdmissionPolicy::new("prod.rvisor.internal", "us-east-1", window);
    let entry = registry
        .get("p5.48xlarge")
        .expect("p5.48xlarge in registry");
    let svid = SvidId::from_role(
        "prod.rvisor.internal",
        &SvidRole::worker("us-east-1", "gpu-01"),
    )
    .expect("valid svid");
    let hello = HostHardwareFacts {
        machine_type: entry.profile.machine_type.clone(),
        arch: entry.profile.arch.clone(),
        observed_vcpus: entry.profile.vcpus(),
        observed_ram_mib: entry.profile.ram_mib,
        observed_disk_mib: entry.profile.disk_mib,
        observed_cpu_caps_mask: entry.cpu_caps_mask,
        observed_numa_nodes: entry.profile.numa_nodes,
        observed_gpu_kind: entry.profile.gpu_kind.clone(),
        observed_gpu_count: entry.profile.gpu_count,
        binary_version: v10,
    };
    let verified = policy
        .verify_worker_join(&svid, v10, &hello)
        .expect("admit p5.48xlarge");
    let ledger = WorkerCapacityLedger::new(
        verified
            .to_worker_hardware_profile(9, false, false, false)
            .expect("profile"),
    );
    let mut catalog = WorkerCatalogSnapshot::new();
    catalog.insert(9, verified);
    let catalog_hook = Arc::new(AmiCatalogFilterHook::with_registry(
        "ami_gpu_hook",
        registry,
        Arc::new(catalog),
        JobPlacementRequirements::new().with_gpu("nvidia-h100", 2),
    ));
    let score_len = |seq, req| {
        catalog_hook
            .filter_and_score(&burst_ctx(JobId::new(1, seq), req, vec![ledger.clone()]))
            .len()
    };
    assert_eq!(score_len(14, exact_req), 0);
    assert_eq!(score_len(15, kind_req), 1);
    let zero_count_exact = gpu_constraints(None, 0, Some(slot_580.class));
    assert_eq!(score_len(16, zero_count_exact.clone()), 0);
    let catalog_chain = one_hook(Arc::clone(&catalog_hook) as _);
    let out_cat = catalog_chain.evaluate(
        &burst_ctx(JobId::new(1, 17), zero_count_exact, vec![ledger.clone()]),
        0,
    );
    assert_eq!(out_cat.action, None);
    assert_eq!(out_cat.matched_hook_index, Some(0));
    assert_eq!(score_len(18, gpu_constraints(None, 0, None)), 1);
}

#[test]
fn guardrail_and_place_job_enforce_gpu_kind_with_exact_class() {
    let h100_class = h100_with_driver("580.105.08", 4).class;
    let w_l4 = gpu_worker_ledger(1, Some("nvidia-l4"), 4, 32_768, false);
    let w_h100 = gpu_worker_ledger(2, Some("nvidia-h100"), 4, 32_768, false);

    let req_both = gpu_constraints(Some("nvidia-h100"), 1, Some(h100_class.clone()));
    let ctx_both = burst_ctx(
        JobId::new(1, 50),
        req_both.clone(),
        vec![w_l4.clone(), w_h100.clone()],
    );
    assert!(!PlacementHardGuardrail.validate(&ctx_both, &Some(1)));
    assert!(PlacementHardGuardrail.validate(&ctx_both, &Some(2)));
    assert_eq!(
        w_l4.clone().place_job(
            JobId::new(1, 51),
            req_both.clone(),
            ctx_both.estimator.as_ref(),
            ctx_both.now_unix_ms,
        ),
        Err(FeasibilityReject::GpuMismatch)
    );
    assert!(
        w_h100
            .clone()
            .place_job(
                JobId::new(1, 52),
                req_both,
                ctx_both.estimator.as_ref(),
                ctx_both.now_unix_ms,
            )
            .is_ok()
    );

    let req_exact_only = gpu_constraints(None, 1, Some(h100_class));
    let ctx_exact_only = burst_ctx(
        JobId::new(1, 53),
        req_exact_only.clone(),
        vec![w_l4.clone()],
    );
    assert!(PlacementHardGuardrail.validate(&ctx_exact_only, &Some(1)));
    assert!(
        w_l4.clone()
            .place_job(
                JobId::new(1, 54),
                req_exact_only,
                ctx_exact_only.estimator.as_ref(),
                ctx_exact_only.now_unix_ms,
            )
            .is_ok()
    );

    let err = gpu_constraints(None, 1, None).validate().unwrap_err();
    assert_eq!(err, ConstraintError::GpuCountWithoutKind(1));
    assert_eq!(
        err.to_string(),
        "gpu_count=1 requires gpu_kind or gpu_exact_class"
    );
}

#[test]
fn table_and_filter_exact_class_matching_rejects_mismatched_short_and_legacy() {
    let now = Instant::now();
    let lease_exp = now + Duration::from_secs(30);

    let slot_570 = h100_with_driver("570.124.06", 4);
    let slot_580 = h100_with_driver("580.105.08", 4);
    let probe_570 = make_gpu_probe(4, vec![slot_570]);
    let probe_580 = make_gpu_probe(4, vec![slot_580.clone()]);
    let probe_short = make_gpu_probe(
        4,
        vec![h100_with_driver("580.105.08", 1), h100_mig_1g10gb(7)],
    );
    let probe_legacy = make_gpu_probe(4, Vec::new());

    let candidates = vec![
        PlacementCandidate {
            worker_id: 1,
            probe: &probe_570,
            connected: true,
            draining: false,
            lease_expires_at: lease_exp,
            free_cpu_millis: 16_000,
            free_memory_mib: 65_536,
            active_jobs: 0,
        },
        PlacementCandidate {
            worker_id: 2,
            probe: &probe_580,
            connected: true,
            draining: false,
            lease_expires_at: lease_exp,
            free_cpu_millis: 16_000,
            free_memory_mib: 65_536,
            active_jobs: 0,
        },
        PlacementCandidate {
            worker_id: 3,
            probe: &probe_short,
            connected: true,
            draining: false,
            lease_expires_at: lease_exp,
            free_cpu_millis: 16_000,
            free_memory_mib: 65_536,
            active_jobs: 0,
        },
        PlacementCandidate {
            worker_id: 4,
            probe: &probe_legacy,
            connected: true,
            draining: false,
            lease_expires_at: lease_exp,
            free_cpu_millis: 16_000,
            free_memory_mib: 65_536,
            active_jobs: 0,
        },
    ];

    let req = sample_job_request();
    let exact_req = GpuClassRequirement::exact(slot_580.class.clone(), 2);
    assert_eq!(
        select_worker_with_gpu_requirement(
            candidates.iter().cloned(),
            &req,
            Some(&exact_req),
            &HashSet::new(),
            now,
        ),
        Some(2)
    );
    // Excluding worker 2 leaves no candidate (short-count worker 3 and legacy worker 4 rejected).
    assert_eq!(
        select_worker_with_gpu_requirement(
            candidates,
            &req,
            Some(&exact_req),
            &HashSet::from([2]),
            now,
        ),
        None
    );

    // Same check on WorkerTable::filter_workers_by_gpu_requirement.
    let mut bridge = MembershipWorkerBridge::new(DEFAULT_JOIN_SHAPE_CLASS);
    let mut table = WorkerTable::new();
    let mut reservations = ReservationTracker::new(1);
    let mk_rec = |worker_id: WorkerId, probe: HostProbe| WorkerRecord {
        worker_id,
        identity: format!("w-{worker_id}"),
        listen_addr: format!("10.0.3.{worker_id}:9100"),
        probe,
        locality: MembershipLocality::new("us-east-1", "use1-az1", "vpc-gpu"),
        lease_term: LeaseTerm(1),
        lease_renewal_seq: 0,
        lease_duration_ms: 15_000,
        fence_margin_ms: 3_000,
        tunnel_key: [0x10; 32],
        telemetry_interval_ms: 5_000,
        status: WorkerStatus::Active,
        tunnel_addr: String::new(),
    };
    bridge.apply_snapshot(
        &[
            mk_rec(1, probe_570),
            mk_rec(2, probe_580),
            mk_rec(3, probe_short),
            mk_rec(4, probe_legacy),
        ],
        &mut table,
        &mut reservations,
        now,
    );
    assert_eq!(table.filter_workers_by_gpu_requirement(&exact_req), vec![2]);
}
