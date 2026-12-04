#![forbid(unsafe_code)]

use std::sync::Arc;

use rvisor_infra_ami::{BinaryVersion, MachineRegistry, VersionRolloutWindow, cpu_caps};
use rvisor_infra_scheduler::{
    AmiRolloutVersionHook, BuiltinPlacementFallback, BurstPlacementContext, ChainSwapError,
    EqPeakHoldEstimator, GpuAffinityScarcityHook, Hook, HookChain, HookChainHandle, HookVerdict,
    JobPlacementConstraints, MachinePerfTierHook, PlacementHardGuardrail,
    ProductionPlacementConfig, RegionLocalityHook, SensitiveNumaPoolHook, UsageEstimator,
    WorkerCapacityLedger, WorkerHardwareIndex, WorkerHardwareProfile, WorkerPlacementMeta,
    build_production_placement_chain, perf_score_to_milli,
};
use rvisor_protocol::{HostArch, JobId, JobRuntime, JobTier, WorkerId};

fn estimator() -> Arc<dyn UsageEstimator> {
    Arc::new(EqPeakHoldEstimator::default())
}

fn base_constraints() -> JobPlacementConstraints {
    JobPlacementConstraints {
        tier: JobTier::OnDemand,
        runtime: JobRuntime::Rvisor,
        vcpus_requested_millis: 1_000,
        vcpus_limit_millis: 1_000,
        ram_requested_mib: 1_024,
        ram_limit_mib: 1_024,
        disk_mib: 10_240,
        arch: HostArch::X86_64,
        cpu_caps: 0,
        min_cpu_perf_score: 0.0,
        gpu_kind: None,
        gpu_count: 0,
        gpu_exact_class: None,
        region: "us-east-1".to_string(),
        sensitive: false,
    }
}

fn make_worker_profile(worker_id: WorkerId) -> WorkerHardwareProfile {
    WorkerHardwareProfile {
        vivid: false,
        vivid_partial_restore: false,
        worker_id,
        arch: HostArch::X86_64,
        cpu_caps: cpu_caps::X86_BASELINE,
        cpu_perf_score: 1.0,
        gpu_kind: None,
        gpu_total: 0,
        region: "us-east-1".to_string(),
        reclaimable: false,
        draining: false,
        sensitive_numa_isolated: false,
        allocatable_cpu_millis: 16_000,
        allocatable_memory_mib: 32_768,
        allocatable_disk_mib: 204_800,
    }
}

fn make_meta(
    binary_version: BinaryVersion,
    region_id: u16,
    machine_class: &str,
    cpu_perf_score_milli: u32,
    cpu_caps_mask: u64,
) -> WorkerPlacementMeta {
    WorkerPlacementMeta {
        binary_version,
        region_id,
        machine_class: machine_class.to_string(),
        cpu_perf_score_milli,
        gpu_kind: None,
        gpu_free: 0,
        gpu_classes: Vec::new(),
        dedicated_sensitive_pool: false,
        cpu_caps_mask,
    }
}

fn make_ctx(
    job_id: JobId,
    constraints: JobPlacementConstraints,
    workers: Vec<WorkerCapacityLedger>,
    rng_seed: u64,
) -> BurstPlacementContext {
    BurstPlacementContext {
        job_id,
        constraints,
        workers,
        estimator: estimator(),
        now_unix_ms: 1_700_000_000_000,
        rng_seed,
    }
}

fn chain_with_single_hook(
    hook: Arc<dyn Hook<BurstPlacementContext, Option<WorkerId>>>,
) -> HookChain<BurstPlacementContext, Option<WorkerId>> {
    HookChain::new(
        vec![hook],
        Arc::new(BuiltinPlacementFallback::default()),
        Arc::new(PlacementHardGuardrail),
    )
}

#[test]
fn worker_placement_meta_from_machine_profile_and_catalog_entry() {
    let registry = MachineRegistry::builtin();
    let entry = registry
        .get("c7g.8xlarge")
        .expect("builtin registry should contain c7g.8xlarge");
    let v5 = BinaryVersion::new(5).unwrap();

    let from_profile =
        WorkerPlacementMeta::from_machine_profile(&entry.profile, v5, 3, entry.cpu_caps_mask, true);
    assert_eq!(from_profile.binary_version, v5);
    assert_eq!(from_profile.region_id, 3);
    assert_eq!(from_profile.machine_class, "c7g.8xlarge");
    assert_eq!(
        from_profile.cpu_perf_score_milli,
        perf_score_to_milli(entry.profile.cpu_perf_score)
    );
    assert_eq!(from_profile.cpu_caps_mask, entry.cpu_caps_mask);
    assert!(from_profile.dedicated_sensitive_pool);
    assert_eq!(from_profile.gpu_kind, entry.profile.gpu_kind);
    assert_eq!(from_profile.gpu_free, entry.profile.gpu_count);

    // c7g.8xlarge has sensitive_pool_eligible == false, so from_catalog_entry clamps it to false.
    let from_catalog = WorkerPlacementMeta::from_catalog_entry(entry, v5, 3, true);
    assert!(!from_catalog.dedicated_sensitive_pool);
    assert_eq!(from_catalog.machine_class, "c7g.8xlarge");
}

#[test]
fn sensitive_numa_pool_hook_isolates_and_never_spills_to_shared_hosts() {
    let v5 = BinaryVersion::new(5).unwrap();

    // Worker 1: shared non-dedicated host (abundant capacity).
    let shared_worker = WorkerCapacityLedger::new(make_worker_profile(1));

    // Worker 2: dedicated sensitive pool, 32 GiB free.
    let mut p2 = make_worker_profile(2);
    p2.sensitive_numa_isolated = true;
    let dedicated_large = WorkerCapacityLedger::new(p2);

    // Worker 3: dedicated sensitive pool, 8 GiB free (tighter fit).
    let mut p3 = make_worker_profile(3);
    p3.sensitive_numa_isolated = true;
    p3.allocatable_memory_mib = 8_192;
    let dedicated_tight = WorkerCapacityLedger::new(p3);

    let mut index = WorkerHardwareIndex::new();
    index.insert(
        1,
        make_meta(v5, 1, "c7a.metal", 1_200, cpu_caps::X86_BASELINE),
    );
    let mut m2 = make_meta(v5, 1, "c7a.metal", 1_200, cpu_caps::X86_BASELINE);
    m2.dedicated_sensitive_pool = true;
    index.insert(2, m2);
    let mut m3 = make_meta(v5, 1, "c7a.metal", 1_200, cpu_caps::X86_BASELINE);
    m3.dedicated_sensitive_pool = true;
    index.insert(3, m3);

    let hook = Arc::new(SensitiveNumaPoolHook::new(Arc::new(index)));
    let chain = chain_with_single_hook(hook);

    // Sensitive job picks tightest-fit dedicated worker (3), never shared worker (1).
    let mut sensitive_constraints = base_constraints();
    sensitive_constraints.sensitive = true;
    let ctx = make_ctx(
        JobId::new(1, 10),
        sensitive_constraints.clone(),
        vec![shared_worker.clone(), dedicated_large, dedicated_tight],
        42,
    );
    let out = chain.evaluate(&ctx, 0);
    assert_eq!(out.action, Some(3));
    assert_eq!(out.matched_hook_index, Some(0));
    assert!(!out.used_terminal_fallback);

    // When only shared workers exist, sensitive job is hard-rejected (None) rather than spilling.
    let ctx_shared_only = make_ctx(
        JobId::new(1, 11),
        sensitive_constraints,
        vec![shared_worker.clone()],
        42,
    );
    let out_reject = chain.evaluate(&ctx_shared_only, 0);
    assert_eq!(out_reject.action, None);
    assert_eq!(out_reject.matched_hook_index, Some(0));
    assert!(!out_reject.used_terminal_fallback);

    // Non-sensitive job does not match SensitiveNumaPoolHook and falls through to fallback.
    let ctx_normal = make_ctx(
        JobId::new(1, 12),
        base_constraints(),
        vec![shared_worker],
        42,
    );
    let out_normal = chain.evaluate(&ctx_normal, 0);
    assert_eq!(out_normal.action, Some(1));
    assert!(out_normal.used_terminal_fallback);
}

#[test]
fn ami_rollout_version_hook_prefers_vn_falls_back_to_vn_minus_1_and_refuses_vn_minus_2() {
    let v8 = BinaryVersion::new(8).unwrap();
    let v9 = BinaryVersion::new(9).unwrap();
    let v10 = BinaryVersion::new(10).unwrap();
    let window = VersionRolloutWindow::n_minus_one(v10).unwrap();

    // Worker 10: v10 (target), Worker 9: v9 (vN-1), Worker 8: v8 (vN-2, out of window).
    let w10 = WorkerCapacityLedger::new(make_worker_profile(10));
    let w9 = WorkerCapacityLedger::new(make_worker_profile(9));
    let w8 = WorkerCapacityLedger::new(make_worker_profile(8));

    let mut index = WorkerHardwareIndex::new();
    index.insert(
        10,
        make_meta(v10, 1, "c7a.metal", 1_200, cpu_caps::X86_BASELINE),
    );
    index.insert(
        9,
        make_meta(v9, 1, "c7a.metal", 1_200, cpu_caps::X86_BASELINE),
    );
    index.insert(
        8,
        make_meta(v8, 1, "c7a.metal", 1_200, cpu_caps::X86_BASELINE),
    );

    let hook = Arc::new(AmiRolloutVersionHook::for_window(window, Arc::new(index)));
    let chain = chain_with_single_hook(hook.clone());

    // 1. Both v10 and v9 feasible -> prefers v10 directly.
    let ctx_both = make_ctx(
        JobId::new(1, 1),
        base_constraints(),
        vec![w9.clone(), w10.clone()],
        7,
    );
    let out_both = chain.evaluate(&ctx_both, 0);
    assert_eq!(out_both.action, Some(10));
    assert_eq!(out_both.matched_hook_index, Some(0));
    assert!(!out_both.used_terminal_fallback);

    // 2. v10 is full (draining or insufficient RAM), v9 is feasible -> hook returns Continue,
    //    fallback picks v9.
    let mut w10_full_profile = make_worker_profile(10);
    w10_full_profile.allocatable_memory_mib = 512; // job needs 1024 MiB
    let w10_full = WorkerCapacityLedger::new(w10_full_profile);
    let ctx_fallback = make_ctx(JobId::new(1, 2), base_constraints(), vec![w10_full, w9], 7);
    assert_eq!(hook.evaluate(&ctx_fallback), HookVerdict::Continue);
    let out_fallback = chain.evaluate(&ctx_fallback, 0);
    assert_eq!(out_fallback.action, Some(9));
    assert!(out_fallback.used_terminal_fallback);

    // 3. Only v8 (vN-2, outside VersionRolloutWindow) is feasible -> hard-rejected (None).
    let ctx_stale = make_ctx(JobId::new(1, 3), base_constraints(), vec![w8], 7);
    let out_stale = chain.evaluate(&ctx_stale, 0);
    assert_eq!(out_stale.action, None);
    assert_eq!(out_stale.matched_hook_index, Some(0));
    assert!(!out_stale.used_terminal_fallback);
}

#[test]
fn gpu_affinity_scarcity_hook_packs_gpu_jobs_and_protects_gpu_hosts_from_cpu_jobs() {
    let v5 = BinaryVersion::new(5).unwrap();

    // Worker 1: CPU-only host.
    let cpu_worker = WorkerCapacityLedger::new(make_worker_profile(1));

    // Worker 2: 8x H100 host (all 8 free).
    let mut p2 = make_worker_profile(2);
    p2.gpu_kind = Some("nvidia-h100".to_string());
    p2.gpu_total = 8;
    let gpu_8_free = WorkerCapacityLedger::new(p2);

    // Worker 3: 4x H100 host (2 free after placing a 2-GPU job -> tightest fit for 2-GPU job).
    let mut p3 = make_worker_profile(3);
    p3.gpu_kind = Some("nvidia-h100".to_string());
    p3.gpu_total = 4;
    let mut gpu_2_free = WorkerCapacityLedger::new(p3);
    let mut existing_gpu_job = base_constraints();
    existing_gpu_job.gpu_kind = Some("nvidia-h100".to_string());
    existing_gpu_job.gpu_count = 2;
    gpu_2_free
        .place_job(
            JobId::new(1, 99),
            existing_gpu_job,
            estimator().as_ref(),
            1_700_000_000_000,
        )
        .expect("place existing gpu job");

    // Worker 4: 4x L40S host (wrong GPU model for H100 job).
    let mut p4 = make_worker_profile(4);
    p4.gpu_kind = Some("nvidia-l40s".to_string());
    p4.gpu_total = 4;
    let gpu_l40s = WorkerCapacityLedger::new(p4);

    let mut index = WorkerHardwareIndex::new();
    index.insert(
        1,
        make_meta(v5, 1, "c7a.metal", 1_200, cpu_caps::X86_BASELINE),
    );
    let mut m2 = make_meta(v5, 1, "p5.48xlarge", 1_300, cpu_caps::X86_BASELINE);
    m2.gpu_kind = Some("nvidia-h100".to_string());
    m2.gpu_free = 8;
    index.insert(2, m2);
    let mut m3 = make_meta(v5, 1, "p5.48xlarge", 1_300, cpu_caps::X86_BASELINE);
    m3.gpu_kind = Some("nvidia-h100".to_string());
    m3.gpu_free = 2;
    index.insert(3, m3);
    let mut m4 = make_meta(v5, 1, "g6e.xlarge", 1_200, cpu_caps::X86_BASELINE);
    m4.gpu_kind = Some("nvidia-l40s".to_string());
    m4.gpu_free = 4;
    index.insert(4, m4);

    let index = Arc::new(index);
    let soft_chain = chain_with_single_hook(Arc::new(GpuAffinityScarcityHook::new(
        Arc::clone(&index),
        false,
    )));
    let strict_chain = chain_with_single_hook(Arc::new(GpuAffinityScarcityHook::new(index, true)));

    // 1. 2-GPU H100 job packs onto Worker 3 (2 free) rather than Worker 2 (8 free).
    let mut gpu_req = base_constraints();
    gpu_req.gpu_kind = Some("nvidia-h100".to_string());
    gpu_req.gpu_count = 2;
    let ctx_gpu = make_ctx(
        JobId::new(1, 20),
        gpu_req,
        vec![
            cpu_worker.clone(),
            gpu_8_free.clone(),
            gpu_2_free.clone(),
            gpu_l40s.clone(),
        ],
        11,
    );
    let out_gpu = soft_chain.evaluate(&ctx_gpu, 0);
    assert_eq!(out_gpu.action, Some(3));
    assert_eq!(out_gpu.matched_hook_index, Some(0));

    // 2. CPU-only job avoids GPU hosts and lands on Worker 1 even though GPU hosts have capacity.
    let ctx_cpu = make_ctx(
        JobId::new(1, 21),
        base_constraints(),
        vec![gpu_2_free.clone(), gpu_8_free.clone(), cpu_worker],
        11,
    );
    let out_cpu = soft_chain.evaluate(&ctx_cpu, 0);
    assert_eq!(out_cpu.action, Some(1));
    assert_eq!(out_cpu.matched_hook_index, Some(0));

    // 3. CPU-only job when ONLY GPU hosts exist:
    //    - soft mode falls through to fallback and places on a GPU host
    //    - strict mode hard-rejects (None)
    let ctx_gpu_only = make_ctx(
        JobId::new(1, 22),
        base_constraints(),
        vec![gpu_8_free, gpu_l40s],
        11,
    );
    let out_soft = soft_chain.evaluate(&ctx_gpu_only, 0);
    assert!(out_soft.action.is_some());
    assert!(out_soft.used_terminal_fallback);

    let out_strict = strict_chain.evaluate(&ctx_gpu_only, 0);
    assert_eq!(out_strict.action, None);
    assert_eq!(out_strict.matched_hook_index, Some(0));
    assert!(!out_strict.used_terminal_fallback);
}

#[test]
fn region_locality_hook_honors_job_id_region_strict_and_soft_modes() {
    let v5 = BinaryVersion::new(5).unwrap();

    let w_region_1 = WorkerCapacityLedger::new(make_worker_profile(101));
    let w_region_2 = WorkerCapacityLedger::new(make_worker_profile(202));

    let mut index = WorkerHardwareIndex::new();
    index.insert(
        101,
        make_meta(v5, 1, "c7a.metal", 1_200, cpu_caps::X86_BASELINE),
    );
    index.insert(
        202,
        make_meta(v5, 2, "c7a.metal", 1_200, cpu_caps::X86_BASELINE),
    );
    let index = Arc::new(index);

    let strict_chain =
        chain_with_single_hook(Arc::new(RegionLocalityHook::new(Arc::clone(&index), true)));
    let soft_chain = chain_with_single_hook(Arc::new(RegionLocalityHook::new(index, false)));

    // Job tagged with region_id = 2 selects Worker 202.
    let job_r2 = JobId::with_region(2, 5, 100).unwrap();
    let ctx_r2 = make_ctx(
        job_r2,
        base_constraints(),
        vec![w_region_1.clone(), w_region_2],
        19,
    );
    let out_r2 = strict_chain.evaluate(&ctx_r2, 0);
    assert_eq!(out_r2.action, Some(202));
    assert_eq!(out_r2.matched_hook_index, Some(0));

    // Job tagged with region_id = 3 when only region 1 worker is present:
    // strict mode refuses (None), soft mode falls through to fallback (Some(101)).
    let job_r3 = JobId::with_region(3, 1, 101).unwrap();
    let ctx_r3 = make_ctx(job_r3, base_constraints(), vec![w_region_1.clone()], 19);

    let out_strict = strict_chain.evaluate(&ctx_r3, 0);
    assert_eq!(out_strict.action, None);
    assert_eq!(out_strict.matched_hook_index, Some(0));
    assert!(!out_strict.used_terminal_fallback);

    let out_soft = soft_chain.evaluate(&ctx_r3, 0);
    assert_eq!(out_soft.action, Some(101));
    assert!(out_soft.used_terminal_fallback);

    // Job with region_id = 0 does not match RegionLocalityHook and uses fallback.
    let job_r0 = JobId::with_region(0, 7, 102).unwrap();
    let ctx_r0 = make_ctx(job_r0, base_constraints(), vec![w_region_1], 19);
    let out_r0 = strict_chain.evaluate(&ctx_r0, 0);
    assert_eq!(out_r0.action, Some(101));
    assert!(out_r0.used_terminal_fallback);
}

#[test]
fn machine_perf_tier_hook_enforces_caps_and_min_perf_preferring_tightest_fit_tier() {
    let registry = Arc::new(MachineRegistry::builtin());
    let v5 = BinaryVersion::new(5).unwrap();

    // Worker 1: Zen 3 tier (perf 1.1, X86_BASELINE only).
    let mut p1 = make_worker_profile(1);
    p1.cpu_perf_score = 1.1;
    p1.cpu_caps = cpu_caps::X86_BASELINE;
    let w_zen3 = WorkerCapacityLedger::new(p1);

    // Worker 2: Zen 4 tier (perf 1.25, X86_AVX512_AI).
    let mut p2 = make_worker_profile(2);
    p2.cpu_perf_score = 1.25;
    p2.cpu_caps = cpu_caps::X86_AVX512_AI;
    let w_zen4 = WorkerCapacityLedger::new(p2);

    // Worker 3: Zen 5 tier (perf 1.5, X86_AVX512_AI).
    let mut p3 = make_worker_profile(3);
    p3.cpu_perf_score = 1.5;
    p3.cpu_caps = cpu_caps::X86_AVX512_AI;
    let w_zen5 = WorkerCapacityLedger::new(p3);

    let mut index = WorkerHardwareIndex::new();
    index.insert(
        1,
        make_meta(v5, 1, "c6a.8xlarge", 1_100, cpu_caps::X86_BASELINE),
    );
    index.insert(
        2,
        make_meta(v5, 1, "c7a.8xlarge", 1_250, cpu_caps::X86_AVX512_AI),
    );
    index.insert(
        3,
        make_meta(v5, 1, "c8a.metal-24xl", 1_500, cpu_caps::X86_AVX512_AI),
    );
    let index = Arc::new(index);

    // 1. Job requesting zen4 class (min perf 1.25 + AVX512_AI) picks Worker 2 (1.25)
    //    instead of wasting Worker 3 (1.5).
    let hook_zen4 = Arc::new(
        MachinePerfTierHook::new(Arc::clone(&registry), Arc::clone(&index)).with_cpu_class("zen4"),
    );
    let chain_zen4 = chain_with_single_hook(hook_zen4);
    let ctx = make_ctx(
        JobId::new(1, 50),
        base_constraints(),
        vec![w_zen3.clone(), w_zen5.clone(), w_zen4.clone()],
        31,
    );
    let out_zen4 = chain_zen4.evaluate(&ctx, 0);
    assert_eq!(out_zen4.action, Some(2));
    assert_eq!(out_zen4.matched_hook_index, Some(0));

    // 2. Job requesting zen5 class (min perf 1.5) picks Worker 3.
    let hook_zen5 = Arc::new(
        MachinePerfTierHook::new(Arc::clone(&registry), Arc::clone(&index)).with_cpu_class("zen5"),
    );
    let chain_zen5 = chain_with_single_hook(hook_zen5);
    let out_zen5 = chain_zen5.evaluate(&ctx, 0);
    assert_eq!(out_zen5.action, Some(3));

    // 3. Job requiring AMX_TILE (not present on any worker) -> hard-rejected (None).
    let hook_amx = Arc::new(
        MachinePerfTierHook::new(registry, index)
            .with_required_cpu_caps_mask(cpu_caps::X86_AMX_TILE),
    );
    let chain_amx = chain_with_single_hook(hook_amx);
    let out_amx = chain_amx.evaluate(&ctx, 0);
    assert_eq!(out_amx.action, None);
    assert_eq!(out_amx.matched_hook_index, Some(0));
    assert!(!out_amx.used_terminal_fallback);
}

struct MisbehavingOverloadedHook {
    bad_worker_id: WorkerId,
}

impl Hook<BurstPlacementContext, Option<WorkerId>> for MisbehavingOverloadedHook {
    fn id(&self) -> &str {
        "misbehaving_overloaded_hook"
    }

    fn match_predicate(&self, _ctx: &BurstPlacementContext) -> bool {
        true
    }

    fn evaluate(&self, _ctx: &BurstPlacementContext) -> HookVerdict<Option<WorkerId>> {
        HookVerdict::Action(Some(self.bad_worker_id))
    }
}

#[test]
fn guardrail_overrides_misbehaving_hook_and_falls_back_cleanly() {
    // Worker 1: overloaded / draining (infeasible).
    let mut p_bad = make_worker_profile(1);
    p_bad.draining = true;
    let w_bad = WorkerCapacityLedger::new(p_bad);

    // Worker 2: healthy feasible worker.
    let w_good = WorkerCapacityLedger::new(make_worker_profile(2));

    let chain = HookChain::new(
        vec![Arc::new(MisbehavingOverloadedHook { bad_worker_id: 1 })],
        Arc::new(BuiltinPlacementFallback::default()),
        Arc::new(PlacementHardGuardrail),
    );

    let ctx = make_ctx(
        JobId::new(1, 77),
        base_constraints(),
        vec![w_bad, w_good],
        99,
    );
    let out = chain.evaluate(&ctx, 0);

    assert_eq!(out.action, Some(2));
    assert_eq!(out.guardrail_rejected_count, 1);
    assert!(out.used_terminal_fallback);
    assert_eq!(out.matched_hook_index, None);
}

#[test]
fn production_chain_composition_atomic_hot_swap_and_deterministic_repeatability() {
    let v9 = BinaryVersion::new(9).unwrap();
    let v10 = BinaryVersion::new(10).unwrap();
    let window_v10 = VersionRolloutWindow::n_minus_one(v10).unwrap();

    // Build a heterogeneous fleet:
    // - Worker 1: v10, region 1, sensitive dedicated pool
    // - Worker 2: v10, region 1, standard CPU host
    // - Worker 3: v9,  region 2, standard CPU host
    // - Worker 4: v10, region 1, GPU H100 host
    let mut p1 = make_worker_profile(1);
    p1.sensitive_numa_isolated = true;
    let w1 = WorkerCapacityLedger::new(p1);

    let w2 = WorkerCapacityLedger::new(make_worker_profile(2));
    let w3 = WorkerCapacityLedger::new(make_worker_profile(3));

    let mut p4 = make_worker_profile(4);
    p4.gpu_kind = Some("nvidia-h100".to_string());
    p4.gpu_total = 4;
    let w4 = WorkerCapacityLedger::new(p4);

    let mut index = WorkerHardwareIndex::new();
    let mut m1 = make_meta(v10, 1, "c7a.metal", 1_250, cpu_caps::X86_AVX512_AI);
    m1.dedicated_sensitive_pool = true;
    index.insert(1, m1);
    index.insert(
        2,
        make_meta(v10, 1, "c7a.8xlarge", 1_250, cpu_caps::X86_AVX512_AI),
    );
    index.insert(
        3,
        make_meta(v9, 2, "c7a.8xlarge", 1_250, cpu_caps::X86_AVX512_AI),
    );
    let mut m4 = make_meta(v10, 1, "p5.48xlarge", 1_300, cpu_caps::X86_AVX512_AI);
    m4.gpu_kind = Some("nvidia-h100".to_string());
    m4.gpu_free = 4;
    index.insert(4, m4);

    let index = Arc::new(index);
    let initial_chain = build_production_placement_chain(
        ProductionPlacementConfig::new(Arc::clone(&index), window_v10)
            .with_strict_gpu_isolation(true)
            .with_strict_region(false),
    );
    assert_eq!(initial_chain.hook_count(), 5);

    let handle = HookChainHandle::new(initial_chain);
    let (epoch0, snap0) = handle.snapshot();
    assert_eq!(epoch0, 0);

    // Deterministic repeatability across 20 identical evaluations for both sensitive and bursting jobs.
    let mut sens = base_constraints();
    sens.sensitive = true;
    let ctx_sens = make_ctx(
        JobId::with_region(1, 0, 1).unwrap(),
        sens,
        vec![w1.clone(), w2.clone(), w3.clone(), w4.clone()],
        12345,
    );
    let first_sens = handle.evaluate(&ctx_sens);
    assert_eq!(first_sens.action, Some(1));
    assert_eq!(first_sens.matched_hook_index, Some(0));
    for _ in 0..20 {
        assert_eq!(handle.evaluate(&ctx_sens), first_sens);
    }

    let mut bursting = base_constraints();
    bursting.vcpus_limit_millis = 4_000;
    bursting.ram_limit_mib = 4_096;
    let ctx_burst = make_ctx(
        JobId::with_region(1, 2, 42).unwrap(),
        bursting,
        vec![w1.clone(), w2.clone(), w3.clone(), w4.clone()],
        0xDEAD_BEEF,
    );
    let first_burst = handle.evaluate(&ctx_burst);
    assert!(first_burst.action.is_some());
    for _ in 0..20 {
        assert_eq!(handle.evaluate(&ctx_burst), first_burst);
    }

    // Atomic hot-swap via HookChainHandle CAS: advance rollout window to v11 (window [v10, v11]).
    let v11 = BinaryVersion::new(11).unwrap();
    let window_v11 = VersionRolloutWindow::n_minus_one(v11).unwrap();
    let next_chain = build_production_placement_chain(
        ProductionPlacementConfig::new(Arc::clone(&index), window_v11)
            .with_strict_gpu_isolation(true)
            .with_strict_region(true),
    );

    // Stale expected_epoch must fail with EpochMismatch.
    assert_eq!(
        handle.swap_chain(
            99,
            build_production_placement_chain(ProductionPlacementConfig::new(
                Arc::clone(&index),
                window_v11
            ))
        ),
        Err(ChainSwapError::EpochMismatch {
            expected: 99,
            actual: 0,
        })
    );

    let receipt = handle
        .swap_chain(0, next_chain)
        .expect("CAS swap at epoch 0 must succeed");
    assert_eq!(receipt.previous_epoch, 0);
    assert_eq!(receipt.new_epoch, 1);
    assert_eq!(receipt.hook_count, 5);
    assert_ne!(receipt.chain_hash, snap0.chain_hash());

    // After swap to [v10, v11], worker 3 (v9) alone is refused as out-of-window.
    let ctx_v9_only = make_ctx(
        JobId::with_region(2, 0, 50).unwrap(),
        base_constraints(),
        vec![w3.clone()],
        77,
    );
    let out_v9_after_swap = handle.evaluate(&ctx_v9_only);
    assert_eq!(out_v9_after_swap.action, None);
    assert_eq!(out_v9_after_swap.chain_epoch, 1);

    // Rollback to snap0 via swap_chain_arc restores acceptance of v9 worker.
    let rollback_receipt = handle
        .swap_chain_arc(1, snap0)
        .expect("rollback CAS swap at epoch 1 must succeed");
    assert_eq!(rollback_receipt.new_epoch, 2);
    let out_v9_after_rollback = handle.evaluate(&ctx_v9_only);
    assert_eq!(out_v9_after_rollback.action, Some(3));
    assert_eq!(out_v9_after_rollback.chain_epoch, 2);
}
