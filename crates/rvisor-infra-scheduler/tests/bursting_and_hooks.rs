#![forbid(unsafe_code)]

use std::sync::Arc;

use rvisor_infra_scheduler::{
    BuiltinOomFallback, BuiltinPlacementFallback, BurstPlacementContext, ChainSwapError,
    ConstraintError, DEFAULT_DISK_MIB, DEFAULT_WASM_HOOK_FUEL, EqPeakHoldEstimator,
    FeasibilityReject, Hook, HookChain, HookChainHandle, HookVerdict, JobPlacementConstraints,
    MIN_RAM_MIB, MIN_VCPUS_MILLIS, NoopGuardrail, ObservationRing, OomCandidate, OomContext,
    OomEvictionDecision, OomProtectionGuardrail, PlacementHardGuardrail, TerminalFallback,
    TrackedJobUsage, UsageEstimate, UsageEstimator, UsageObservation, WasmHook,
    WorkerCapacityLedger, WorkerHardwareProfile, WorkerOomCore, build_wasm_hook_infinite_loop,
    build_wasm_hook_never_match, build_wasm_hook_select_constant, is_oom_eviction_allowed,
};
use rvisor_protocol::{HostArch, JobId, JobRuntime, JobTier, WorkerId};

fn base_worker(worker_id: WorkerId) -> WorkerHardwareProfile {
    WorkerHardwareProfile {
        vivid: false,
        vivid_partial_restore: false,
        worker_id,
        arch: HostArch::X86_64,
        cpu_caps: 0b1111,
        cpu_perf_score: 100.0,
        gpu_kind: None,
        gpu_total: 0,
        region: "us-east-1".to_string(),
        reclaimable: false,
        draining: false,
        sensitive_numa_isolated: false,
        allocatable_cpu_millis: 8_000,
        allocatable_ram_mib: 16_384,
        allocatable_disk_mib: 204_800,
    }
}

fn on_demand_job(
    cpu_req: u32,
    cpu_lim: u32,
    ram_req: u64,
    ram_lim: u64,
) -> JobPlacementConstraints {
    JobPlacementConstraints {
        tier: JobTier::OnDemand,
        runtime: JobRuntime::Rvisor,
        restoring: false,
        vcpus_requested_millis: cpu_req,
        vcpus_limit_millis: cpu_lim,
        ram_requested_mib: ram_req,
        ram_limit_mib: ram_lim,
        disk_mib: DEFAULT_DISK_MIB,
        arch: HostArch::X86_64,
        cpu_caps: 0b0011,
        min_cpu_perf_score: 50.0,
        gpu_kind: None,
        gpu_count: 0,
        gpu_exact_class: None,
        region: "us-east-1".to_string(),
        sensitive: false,
    }
}

#[test]
fn constraints_validation_enforces_minimums_and_sensitive_non_bursting() {
    let bad = JobPlacementConstraints {
        vcpus_requested_millis: MIN_VCPUS_MILLIS - 1,
        ..Default::default()
    };
    assert_eq!(
        bad.validate(),
        Err(ConstraintError::VcpusBelowMinimum {
            requested: 124,
            min: MIN_VCPUS_MILLIS
        })
    );

    let bad = JobPlacementConstraints {
        vcpus_requested_millis: 500,
        vcpus_limit_millis: 250,
        ..Default::default()
    };
    assert_eq!(
        bad.validate(),
        Err(ConstraintError::VcpusLimitBelowRequested {
            requested: 500,
            limit: 250
        })
    );

    let bad = JobPlacementConstraints {
        ram_requested_mib: MIN_RAM_MIB - 1,
        ..Default::default()
    };
    assert_eq!(
        bad.validate(),
        Err(ConstraintError::RamBelowMinimum {
            requested: 255,
            min: MIN_RAM_MIB
        })
    );

    let bad = JobPlacementConstraints {
        ram_requested_mib: 1024,
        ram_limit_mib: 512,
        ..Default::default()
    };
    assert_eq!(
        bad.validate(),
        Err(ConstraintError::RamLimitBelowRequested {
            requested: 1024,
            limit: 512
        })
    );

    let mut bad_sensitive = on_demand_job(500, 1000, 512, 512);
    bad_sensitive.sensitive = true;
    assert_eq!(
        bad_sensitive.validate(),
        Err(ConstraintError::SensitiveCannotBurst)
    );

    let bad_gpu = JobPlacementConstraints {
        gpu_count: 1,
        ..Default::default()
    };
    assert_eq!(
        bad_gpu.validate(),
        Err(ConstraintError::GpuCountWithoutKind(1))
    );

    let bare_ok = JobPlacementConstraints {
        runtime: JobRuntime::Bare,
        ..Default::default()
    };
    assert_eq!(bare_ok.runtime_tag(), 1);
    assert!(bare_ok.validate().is_ok());
}

#[test]
fn two_ledger_invariants_on_demand_vs_spot_and_batch() {
    let estimator = EqPeakHoldEstimator {
        ram_half_life_ms: 60_000,
        cpu_half_life_ms: 30_000,
        ram_floor_mib: 64,
        cpu_floor_millis: 25,
        startup_reservation_weight_bps: 5_000, // 50% startup reservation for Spot/Batch
    };

    let mut ledger = WorkerCapacityLedger::new(base_worker(1));

    // Place an OnDemand job: decrements BOTH guaranteed_free and effective_free.
    let od = on_demand_job(2_000, 4_000, 4_096, 8_192);
    let snap = ledger
        .place_job(JobId::new(0, 1), od, &estimator, 1_000)
        .expect("place on-demand");
    assert_eq!(snap.guaranteed_free_cpu_millis, 6_000);
    assert_eq!(snap.guaranteed_free_ram_mib, 12_288);
    assert_eq!(snap.effective_free_cpu_millis, 6_000);
    assert_eq!(snap.effective_free_ram_mib, 12_288);

    // Place a Spot job: takes 0 guaranteed_free, decrements effective_free by 50% startup weight.
    let mut spot = on_demand_job(2_000, 4_000, 4_096, 8_192);
    spot.tier = JobTier::Spot;
    let snap = ledger
        .place_job(JobId::new(0, 2), spot, &estimator, 1_000)
        .expect("place spot");
    assert_eq!(snap.guaranteed_free_cpu_millis, 6_000);
    assert_eq!(snap.guaranteed_free_ram_mib, 12_288);
    assert_eq!(snap.effective_free_cpu_millis, 5_000);
    assert_eq!(snap.effective_free_ram_mib, 10_240);

    // Place a Batch job: also takes 0 guaranteed_free, decrements effective_free by 50% startup weight.
    let mut batch = on_demand_job(1_000, 2_000, 2_048, 4_096);
    batch.tier = JobTier::Batch;
    let snap = ledger
        .place_job(JobId::new(0, 3), batch, &estimator, 1_000)
        .expect("place batch");
    assert_eq!(snap.guaranteed_free_cpu_millis, 6_000);
    assert_eq!(snap.guaranteed_free_ram_mib, 12_288);
    assert_eq!(snap.effective_free_cpu_millis, 4_500);
    assert_eq!(snap.effective_free_ram_mib, 9_216);

    // Record a live heartbeat for Spot job showing nested cgroup memory (warden=512 + guest=7680 = 8192 MiB).
    assert!(ledger.record_heartbeat_observation(
        JobId::new(0, 2),
        UsageObservation {
            timestamp_unix_ms: 2_000,
            cgroup_interval_peak_rss_mib: 7_800,
            cpu_usage_millis: 3_000,
            psi_mem_some_avg10_bps: 120,
            psi_cpu_some_avg10_bps: 50,
            warden_rss_mib: 512,
            guest_rss_mib: 7_680,
        },
    ));
    let snap = ledger.snapshot(&estimator, 2_000);
    // Spot now uses 8192 MiB effective RAM (nested warden+guest > interval peak 7800),
    // OnDemand uses 4096 (startup), Batch uses 1024 (startup) => total 13312 => free = 3072.
    assert_eq!(snap.guaranteed_free_ram_mib, 12_288);
    assert_eq!(
        snap.effective_free_ram_mib,
        16_384 - (4_096 + 8_192 + 1_024)
    );

    // OnDemand requesting 4096 MiB has enough guaranteed_free (12288) but NOT enough effective_free (3072).
    let od2 = on_demand_job(500, 500, 4_096, 4_096);
    assert_eq!(
        ledger.check_hard_feasibility(&od2, &estimator, 2_000),
        Err(FeasibilityReject::InsufficientEffectiveRam {
            required_mib: 4_096,
            free_mib: 3_072,
        })
    );

    // OnDemand is rejected on a reclaimable worker, while Spot/Batch succeed.
    let mut rec_profile = base_worker(2);
    rec_profile.reclaimable = true;
    let rec_ledger = WorkerCapacityLedger::new(rec_profile);
    assert_eq!(
        rec_ledger.check_hard_feasibility(&od2, &estimator, 2_000),
        Err(FeasibilityReject::OnDemandOnReclaimableWorker)
    );
    let mut spot_small = od2.clone();
    spot_small.tier = JobTier::Spot;
    assert!(
        rec_ledger
            .check_hard_feasibility(&spot_small, &estimator, 2_000)
            .is_ok()
    );
}

#[test]
fn sensitive_numa_pool_enforces_strict_bidirectional_isolation() {
    let estimator = EqPeakHoldEstimator::default();

    let normal_worker = WorkerCapacityLedger::new(base_worker(1));
    let mut isolated_profile = base_worker(2);
    isolated_profile.sensitive_numa_isolated = true;
    let isolated_worker = WorkerCapacityLedger::new(isolated_profile);

    let mut sensitive_job = on_demand_job(1_000, 1_000, 1_024, 1_024);
    sensitive_job.sensitive = true;

    let normal_job = on_demand_job(1_000, 1_000, 1_024, 1_024);

    // Sensitive job blocked from normal worker.
    assert_eq!(
        normal_worker.check_hard_feasibility(&sensitive_job, &estimator, 0),
        Err(FeasibilityReject::SensitiveRequiresIsolatedPool)
    );
    // Sensitive job allowed on isolated NUMA worker.
    assert!(
        isolated_worker
            .check_hard_feasibility(&sensitive_job, &estimator, 0)
            .is_ok()
    );
    // Non-sensitive job strictly blocked from isolated NUMA worker.
    assert_eq!(
        isolated_worker.check_hard_feasibility(&normal_job, &estimator, 0),
        Err(FeasibilityReject::NonSensitiveBlockedFromIsolatedPool)
    );

    // Bursting sensitive job rejected even on isolated NUMA worker.
    let mut bursting_sensitive = sensitive_job.clone();
    bursting_sensitive.ram_limit_mib = 2_048;
    assert_eq!(
        isolated_worker.check_hard_feasibility(&bursting_sensitive, &estimator, 0),
        Err(FeasibilityReject::InvalidConstraints(
            ConstraintError::SensitiveCannotBurst
        ))
    );
}

#[test]
fn bursting_vivid_placement_requires_the_advertised_boot_or_restore_capability() {
    let estimator = EqPeakHoldEstimator::default();
    let mut worker = WorkerCapacityLedger::new(base_worker(1));
    let mut job = on_demand_job(1_000, 1_000, 1_024, 1_024);
    assert!(worker.check_hard_feasibility(&job, &estimator, 0).is_ok());
    job.runtime = JobRuntime::Vivid;
    assert_eq!(
        worker.check_hard_feasibility(&job, &estimator, 0).err(),
        Some(FeasibilityReject::UnsupportedRuntime(JobRuntime::Vivid))
    );
    assert!(
        worker
            .place_job(JobId::new(0, 9), job.clone(), &estimator, 0)
            .is_err()
    );
    assert_eq!(worker.job_count(), 0);
    worker.profile.vivid = true;
    worker
        .place_job(JobId::new(0, 9), job.clone(), &estimator, 0)
        .unwrap();
    job.restoring = true;
    assert_eq!(
        worker
            .place_job(JobId::new(0, 10), job.clone(), &estimator, 0)
            .unwrap_err(),
        FeasibilityReject::UnsupportedRuntime(JobRuntime::Vivid)
    );
    worker.profile.vivid_partial_restore = true;
    worker
        .place_job(JobId::new(0, 10), job, &estimator, 0)
        .unwrap();
    assert_eq!(worker.job_count(), 2);
}

#[test]
fn bursting_fallback_selects_the_vivid_worker_before_comparing_headroom() {
    let mut ctx = BurstPlacementContext {
        job_id: JobId::new(0, 1),
        constraints: JobPlacementConstraints {
            runtime: JobRuntime::Vivid,
            ..on_demand_job(1000, 2000, 1024, 2048)
        },
        workers: vec![
            WorkerCapacityLedger::new(base_worker(1)),
            WorkerCapacityLedger::new(WorkerHardwareProfile {
                vivid: true,
                allocatable_ram_mib: 4096,
                ..base_worker(2)
            }),
        ],
        estimator: Arc::new(EqPeakHoldEstimator::default()),
        now_unix_ms: 0,
        rng_seed: 1,
    };
    let fallback = BuiltinPlacementFallback::default();
    assert_eq!(fallback.evaluate(&ctx), Some(2));
    ctx.constraints.restoring = true;
    assert_eq!(fallback.evaluate(&ctx), None);
    ctx.workers[1].profile.vivid_partial_restore = true;
    assert_eq!(fallback.evaluate(&ctx), Some(2));
    ctx.constraints.runtime = JobRuntime::Rvisor;
    assert_eq!(fallback.evaluate(&ctx), Some(1));
}

#[test]
fn eq_peak_hold_decay_math_and_core_ring_warm_start_across_estimator_swap() {
    // Verify fixed-capacity ring eviction.
    let mut ring: ObservationRing<u32, 3> = ObservationRing::new();
    for v in 1..=5 {
        ring.push(v);
    }
    assert_eq!(ring.len(), 3);
    assert_eq!(ring.iter().copied().collect::<Vec<_>>(), vec![3, 4, 5]);

    // Verify exact EQ peak-hold half-life decay.
    let est_a = EqPeakHoldEstimator {
        ram_half_life_ms: 10_000,
        cpu_half_life_ms: 10_000,
        ram_floor_mib: 128,
        cpu_floor_millis: 50,
        startup_reservation_weight_bps: 5_000,
    };

    let mut ledger = WorkerCapacityLedger::new(base_worker(1));
    let job = on_demand_job(500, 4_000, 512, 8_192);
    ledger
        .place_job(JobId::new(0, 10), job, &est_a, 0)
        .expect("place");

    // Spike to 4096 MiB RAM, 2000 mCPU at t=10_000.
    ledger.record_heartbeat_observation(
        JobId::new(0, 10),
        UsageObservation {
            timestamp_unix_ms: 10_000,
            cgroup_interval_peak_rss_mib: 4_096,
            cpu_usage_millis: 2_000,
            psi_mem_some_avg10_bps: 0,
            psi_cpu_some_avg10_bps: 0,
            warden_rss_mib: 96,
            guest_rss_mib: 4_000,
        },
    );
    // Low usage at t=20_000 (exactly 1 half-life later -> peak decays to 2048 MiB, 1000 mCPU).
    ledger.record_heartbeat_observation(
        JobId::new(0, 10),
        UsageObservation {
            timestamp_unix_ms: 20_000,
            cgroup_interval_peak_rss_mib: 256,
            cpu_usage_millis: 100,
            psi_mem_some_avg10_bps: 0,
            psi_cpu_some_avg10_bps: 0,
            warden_rss_mib: 56,
            guest_rss_mib: 200,
        },
    );

    let tracked = ledger.job(JobId::new(0, 10)).unwrap();
    let e_t20 = est_a.estimate(tracked, 20_000);
    assert_eq!(e_t20.ram_mib, 2_048);
    assert_eq!(e_t20.cpu_millis, 1_000);

    // At t=30_000 (2 half-lives from spike -> 1024 MiB, 500 mCPU).
    let e_t30 = est_a.estimate(tracked, 30_000);
    assert_eq!(e_t30.ram_mib, 1_024);
    assert_eq!(e_t30.cpu_millis, 500);

    // Very long idle (t=1_000_000) clamps to floor.
    let e_idle = est_a.estimate(tracked, 1_000_000);
    assert_eq!(e_idle.ram_mib, 128);
    assert_eq!(e_idle.cpu_millis, 50);

    // Swap in a completely different estimator (simulating estimator hook swap/deletion):
    // it immediately warm-starts from the core-owned raw observation ring!
    struct MaxHistoryEstimator;
    impl UsageEstimator for MaxHistoryEstimator {
        fn name(&self) -> &'static str {
            "max_history"
        }
        fn initial_effective_charge(&self, c: &JobPlacementConstraints) -> UsageEstimate {
            UsageEstimate {
                cpu_millis: c.vcpus_requested_millis,
                ram_mib: c.ram_requested_mib,
                warden_rss_mib: 0,
                guest_rss_mib: c.ram_requested_mib,
            }
        }
        fn estimate(&self, job: &TrackedJobUsage, _now_unix_ms: u64) -> UsageEstimate {
            let max_ram = job
                .observations
                .iter()
                .map(|o| o.effective_peak_rss_mib())
                .max()
                .unwrap_or(job.constraints.ram_requested_mib);
            let max_cpu = job
                .observations
                .iter()
                .map(|o| o.cpu_usage_millis)
                .max()
                .unwrap_or(job.constraints.vcpus_requested_millis);
            UsageEstimate {
                cpu_millis: max_cpu,
                ram_mib: max_ram,
                warden_rss_mib: 0,
                guest_rss_mib: max_ram,
            }
        }
    }

    let warm_snap = ledger.snapshot(&MaxHistoryEstimator, 30_000);
    assert_eq!(warm_snap.effective_free_ram_mib, 16_384 - 4_096);
    assert_eq!(warm_snap.effective_free_cpu_millis, 8_000 - 2_000);
}

#[test]
fn worker_oom_core_tier_weighted_excess_and_non_overridable_on_demand_guardrail() {
    let protected_od = OomCandidate {
        job_id: JobId::new(0, 1),
        tier: JobTier::OnDemand,
        runtime: JobRuntime::Rvisor,
        ram_requested_mib: 4_096,
        ram_limit_mib: 4_096,
        current_rss_mib: 4_096, // non-bursting (<= requested) -> strictly protected
        warden_rss_mib: 96,
        guest_rss_mib: 4_000,
        psi_mem_some_avg10_bps: 0,
    };
    let bursting_od = OomCandidate {
        job_id: JobId::new(0, 2),
        tier: JobTier::OnDemand,
        runtime: JobRuntime::Rvisor,
        ram_requested_mib: 256,
        ram_limit_mib: 4_096,
        current_rss_mib: 4_096, // excess = 3840 MiB!
        warden_rss_mib: 96,
        guest_rss_mib: 4_000,
        psi_mem_some_avg10_bps: 300,
    };
    let well_behaved_spot = OomCandidate {
        job_id: JobId::new(0, 3),
        tier: JobTier::Spot,
        runtime: JobRuntime::Rvisor,
        ram_requested_mib: 512,
        ram_limit_mib: 1_024,
        current_rss_mib: 512, // excess = 0 MiB
        warden_rss_mib: 64,
        guest_rss_mib: 448,
        psi_mem_some_avg10_bps: 50,
    };

    let ctx = OomContext {
        worker_id: 7,
        needed_reclaim_mib: 512,
        candidates: vec![protected_od, bursting_od, well_behaved_spot],
    };

    // Guardrail strictly forbids evicting protected_od when unprotected candidates exist.
    assert!(!is_oom_eviction_allowed(&ctx, protected_od.job_id));
    assert!(is_oom_eviction_allowed(&ctx, bursting_od.job_id));
    assert!(is_oom_eviction_allowed(&ctx, well_behaved_spot.job_id));

    // Tier-weighted excess_over_requested selects heavily bursting OnDemand BEFORE well-behaved Spot!
    let core = WorkerOomCore::default();
    let victim = core.select_eviction_victim(&ctx).expect("victim");
    assert_eq!(victim.job_id, bursting_od.job_id);

    // Adversarial OOM hook attempting to evict the protected non-bursting OnDemand job
    // MUST be blocked by OomProtectionGuardrail and fall through to BuiltinOomFallback.
    struct AdversarialEvictProtectedHook(JobId);
    impl Hook<OomContext, Option<OomEvictionDecision>> for AdversarialEvictProtectedHook {
        fn id(&self) -> &str {
            "adversarial_evict_protected"
        }
        fn match_predicate(&self, _ctx: &OomContext) -> bool {
            true
        }
        fn evaluate(&self, _ctx: &OomContext) -> HookVerdict<Option<OomEvictionDecision>> {
            HookVerdict::Action(Some(OomEvictionDecision {
                job_id: self.0,
                score: u64::MAX,
                estimated_reclaim_mib: 4_096,
            }))
        }
    }

    let chain = HookChain::new(
        vec![Arc::new(AdversarialEvictProtectedHook(protected_od.job_id))],
        Arc::new(BuiltinOomFallback::default()),
        Arc::new(OomProtectionGuardrail),
    );
    let handle = HookChainHandle::new(chain);
    let outcome = handle.evaluate(&ctx);
    assert!(outcome.used_terminal_fallback);
    assert_eq!(outcome.guardrail_rejected_count, 1);
    assert_eq!(outcome.action.unwrap().job_id, bursting_od.job_id);

    // Deterministic tie-breaking by (score desc, job_id asc).
    let tie_ctx = OomContext {
        worker_id: 7,
        needed_reclaim_mib: 256,
        candidates: vec![
            OomCandidate {
                job_id: JobId::new(0, 99),
                ..well_behaved_spot
            },
            OomCandidate {
                job_id: JobId::new(0, 42),
                ..well_behaved_spot
            },
        ],
    };
    assert_eq!(
        core.select_eviction_victim(&tie_ctx).unwrap().job_id,
        JobId::new(0, 42)
    );
}

#[test]
fn hook_chain_cas_swap_empty_fallback_wasm_hook_and_fuel_trap() {
    struct StaticFallback(u64);
    impl TerminalFallback<i64, u64> for StaticFallback {
        fn id(&self) -> &str {
            "static_fallback"
        }
        fn evaluate(&self, _ctx: &i64) -> u64 {
            self.0
        }
    }

    // 1. Empty hook list STILL executes the non-deletable terminal fallback.
    let empty_chain = HookChain::new(
        vec![],
        Arc::new(StaticFallback(999)),
        Arc::new(NoopGuardrail),
    );
    let empty_hash = empty_chain.chain_hash();
    let handle = HookChainHandle::new(empty_chain);
    assert_eq!(handle.epoch(), 0);
    let out0 = handle.evaluate(&42);
    assert_eq!(out0.action, 999);
    assert!(out0.used_terminal_fallback);
    assert_eq!(out0.checks_executed, 0);
    assert_eq!(out0.chain_epoch, 0);

    // 2. Real WasmHook execution via declarative CAS swap.
    let wasm_select = WasmHook::compile(
        "wasm_select_42",
        &build_wasm_hook_select_constant(42, 777),
        DEFAULT_WASM_HOOK_FUEL,
        |ctx: &i64| (*ctx, 0),
        |_ctx: &i64, raw: i64| Some(raw as u64),
    )
    .expect("compile wasm_select");

    let wasm_never = WasmHook::compile(
        "wasm_never",
        &build_wasm_hook_never_match(),
        DEFAULT_WASM_HOOK_FUEL,
        |ctx: &i64| (*ctx, 0),
        |_ctx: &i64, raw: i64| Some(raw as u64),
    )
    .expect("compile wasm_never");

    let chain_v1 = HookChain::new(
        vec![Arc::new(wasm_never), Arc::new(wasm_select)],
        Arc::new(StaticFallback(999)),
        Arc::new(NoopGuardrail),
    );
    let hash_v1 = chain_v1.chain_hash();
    assert_ne!(hash_v1, empty_hash);

    // Stale expected_epoch fails cleanly without mutating active chain.
    assert_eq!(
        handle.swap_chain(
            5,
            HookChain::new(
                vec![],
                Arc::new(StaticFallback(999)),
                Arc::new(NoopGuardrail)
            )
        ),
        Err(ChainSwapError::EpochMismatch {
            expected: 5,
            actual: 0
        })
    );
    assert_eq!(handle.epoch(), 0);

    // Correct expected_epoch succeeds and increments epoch.
    let receipt = handle.swap_chain(0, chain_v1).expect("cas swap 0->1");
    assert_eq!(receipt.previous_epoch, 0);
    assert_eq!(receipt.new_epoch, 1);
    assert_eq!(receipt.chain_hash, hash_v1);
    assert_eq!(receipt.hook_count, 2);

    // Matching input hits hook index 1 (checks_executed == 2).
    let out_hit = handle.evaluate(&42);
    assert_eq!(out_hit.action, 777);
    assert_eq!(out_hit.matched_hook_index, Some(1));
    assert!(!out_hit.used_terminal_fallback);
    assert_eq!(out_hit.checks_executed, 2);
    assert_eq!(out_hit.chain_epoch, 1);

    // Non-matching input falls through to terminal fallback.
    let out_miss = handle.evaluate(&99);
    assert_eq!(out_miss.action, 999);
    assert!(out_miss.used_terminal_fallback);
    assert_eq!(out_miss.checks_executed, 2);

    // 3. Adversarial WasmHook infinite loop traps on OutOfFuel and falls through cleanly.
    let wasm_loop = WasmHook::compile(
        "wasm_infinite_loop",
        &build_wasm_hook_infinite_loop(),
        10_000,
        |ctx: &i64| (*ctx, 0),
        |_ctx: &i64, raw: i64| Some(raw as u64),
    )
    .expect("compile wasm_loop");

    let chain_v2 = HookChain::new(
        vec![Arc::new(wasm_loop)],
        Arc::new(StaticFallback(999)),
        Arc::new(NoopGuardrail),
    );
    let receipt2 = handle.swap_chain(1, chain_v2).expect("cas swap 1->2");
    assert_eq!(receipt2.new_epoch, 2);

    // Repeated calls must all trap cleanly, reset, and return the terminal fallback.
    for _ in 0..3 {
        let out_trap = handle.evaluate(&42);
        assert_eq!(out_trap.action, 999);
        assert!(out_trap.used_terminal_fallback);
        assert_eq!(out_trap.checks_executed, 1);
        assert_eq!(out_trap.chain_epoch, 2);
    }
}

#[test]
fn deterministic_placement_replay_packing_pokc_and_placement_guardrail() {
    let estimator: Arc<dyn UsageEstimator> = Arc::new(EqPeakHoldEstimator::default());

    let make_workers = || {
        let mut w1 = WorkerCapacityLedger::new(base_worker(1));
        let mut w2 = WorkerCapacityLedger::new(base_worker(2));
        let w3 = WorkerCapacityLedger::new(base_worker(3));
        let mut w4_iso_prof = base_worker(4);
        w4_iso_prof.sensitive_numa_isolated = true;
        let w4_iso = WorkerCapacityLedger::new(w4_iso_prof);

        // Pre-fill w2 more than w1, and w1 more than w3 so packing picks w2 (fullest feasible).
        let filler = on_demand_job(2_000, 2_000, 4_096, 4_096);
        w2.place_job(JobId::new(0, 100), filler.clone(), estimator.as_ref(), 0)
            .unwrap();
        w2.place_job(JobId::new(0, 101), filler.clone(), estimator.as_ref(), 0)
            .unwrap();
        w1.place_job(JobId::new(0, 102), filler, estimator.as_ref(), 0)
            .unwrap();
        vec![w1, w2, w3, w4_iso]
    };

    // Adversarial hook tries to place a non-sensitive job onto sensitive worker 4.
    struct BadPlacementHook;
    impl Hook<BurstPlacementContext, Option<WorkerId>> for BadPlacementHook {
        fn id(&self) -> &str {
            "bad_placement_hook"
        }
        fn match_predicate(&self, _ctx: &BurstPlacementContext) -> bool {
            true
        }
        fn evaluate(&self, _ctx: &BurstPlacementContext) -> HookVerdict<Option<WorkerId>> {
            HookVerdict::Action(Some(4))
        }
    }

    let handle = HookChainHandle::new(HookChain::new(
        vec![Arc::new(BadPlacementHook)],
        Arc::new(BuiltinPlacementFallback::default()),
        Arc::new(PlacementHardGuardrail),
    ));

    // Non-bursting job: guardrail rejects worker 4, moving-trunk fallback picks fullest feasible worker (w2).
    let ctx_pack = BurstPlacementContext {
        job_id: JobId::new(0, 500),
        constraints: on_demand_job(500, 500, 1_024, 1_024),
        workers: make_workers(),
        estimator: Arc::clone(&estimator),
        now_unix_ms: 1_000,
        rng_seed: 0xDEAD_BEEF,
    };
    let out_pack = handle.evaluate(&ctx_pack);
    assert!(out_pack.used_terminal_fallback);
    assert_eq!(out_pack.guardrail_rejected_count, 1);
    assert_eq!(out_pack.action, Some(2));

    // Bursting job: deterministic Po(k)C spread produces bit-identical results across two replays.
    let run_burst_replay = || {
        let mut choices = Vec::new();
        for seq in 1..=32u64 {
            let ctx = BurstPlacementContext {
                job_id: JobId::new(0, seq),
                constraints: on_demand_job(500, 2_000, 512, 4_096),
                workers: make_workers(),
                estimator: Arc::clone(&estimator),
                now_unix_ms: 1_000,
                rng_seed: 0xCAFE_BABE_1234_5678,
            };
            choices.push(handle.evaluate(&ctx).action);
        }
        choices
    };

    let run1 = run_burst_replay();
    let run2 = run_burst_replay();
    assert_eq!(run1, run2);
    // Worker 4 (sensitive isolated) must never be chosen for non-sensitive bursting jobs.
    assert!(run1.iter().all(|w| *w != Some(4) && w.is_some()));
}

#[test]
fn non_finite_cpu_perf_score_is_rejected_and_psi_pressure_guides_burst_headroom() {
    let inf_job = JobPlacementConstraints {
        min_cpu_perf_score: f32::INFINITY,
        ..Default::default()
    };
    assert_eq!(
        inf_job.validate(),
        Err(ConstraintError::InvalidCpuPerfScore(f32::INFINITY))
    );

    let estimator: Arc<dyn UsageEstimator> = Arc::new(EqPeakHoldEstimator::default());
    let mut nan_worker_profile = base_worker(9);
    nan_worker_profile.cpu_perf_score = f32::NAN;
    let nan_worker = WorkerCapacityLedger::new(nan_worker_profile);
    assert!(matches!(
        nan_worker.check_hard_feasibility(
            &on_demand_job(500, 500, 512, 512),
            estimator.as_ref(),
            0
        ),
        Err(FeasibilityReject::CpuPerfScoreTooLow { .. })
    ));

    // Worker 1 has slightly more raw effective free RAM than Worker 2, but Worker 1
    // has severe memory PSI pressure (6000 bps = 60%), so PSI-adjusted headroom
    // ranks Worker 2 ahead of Worker 1 for bursting Po(k)C placement.
    let mut w1 = WorkerCapacityLedger::new(base_worker(1));
    let mut w2 = WorkerCapacityLedger::new(base_worker(2));
    w1.place_job(
        JobId::new(0, 1),
        on_demand_job(500, 1_000, 1_024, 2_048),
        estimator.as_ref(),
        0,
    )
    .unwrap();
    w1.record_heartbeat_observation(
        JobId::new(0, 1),
        UsageObservation {
            timestamp_unix_ms: 1_000,
            cgroup_interval_peak_rss_mib: 1_024,
            cpu_usage_millis: 500,
            psi_mem_some_avg10_bps: 6_000,
            psi_cpu_some_avg10_bps: 2_000,
            warden_rss_mib: 64,
            guest_rss_mib: 960,
        },
    );
    w2.place_job(
        JobId::new(0, 2),
        on_demand_job(500, 1_000, 2_048, 2_048),
        estimator.as_ref(),
        0,
    )
    .unwrap();

    let s1 = w1.snapshot(estimator.as_ref(), 1_000);
    let s2 = w2.snapshot(estimator.as_ref(), 1_000);
    assert_eq!(s1.max_psi_mem_some_avg10_bps, 6_000);
    assert_eq!(s2.max_psi_mem_some_avg10_bps, 0);
    assert!(s1.effective_free_ram_mib > s2.effective_free_ram_mib);
    assert!(s1.psi_adjusted_free_ram_mib() < s2.psi_adjusted_free_ram_mib());

    // With k >= 2 over 2 workers and a seed that samples both, Po(k)C prefers w2.
    let fallback = BuiltinPlacementFallback { pokc_k: 8 };
    let handle = HookChainHandle::new(HookChain::new(
        vec![],
        Arc::new(fallback),
        Arc::new(PlacementHardGuardrail),
    ));
    let ctx = BurstPlacementContext {
        job_id: JobId::new(0, 42),
        constraints: on_demand_job(500, 2_000, 512, 4_096),
        workers: vec![w1, w2],
        estimator,
        now_unix_ms: 1_000,
        rng_seed: 0x1234_5678,
    };
    assert_eq!(handle.evaluate(&ctx).action, Some(2));
}

#[test]
fn hook_chain_arc_rollback_and_multi_victim_oom_reclaim() {
    struct StaticFallback(&'static str, u64);
    impl TerminalFallback<i64, u64> for StaticFallback {
        fn id(&self) -> &str {
            self.0
        }
        fn evaluate(&self, _ctx: &i64) -> u64 {
            self.1
        }
    }

    let handle = HookChainHandle::new(HookChain::new(
        vec![],
        Arc::new(StaticFallback("rollback_v0", 1)),
        Arc::new(NoopGuardrail),
    ));
    let (ep0, snap0) = handle.snapshot();
    assert_eq!(ep0, 0);
    let hash0 = snap0.chain_hash();

    let r1 = handle
        .swap_chain(
            0,
            HookChain::new(
                vec![],
                Arc::new(StaticFallback("rollback_v1", 2)),
                Arc::new(NoopGuardrail),
            ),
        )
        .expect("swap to v1");
    assert_eq!(r1.new_epoch, 1);
    assert_ne!(r1.chain_hash, hash0);
    assert_eq!(handle.evaluate(&0).action, 2);

    // Zero-rebuild rollback to snap0 restores hash0 at epoch 2.
    let r2 = handle.swap_chain_arc(1, snap0).expect("rollback to snap0");
    assert_eq!(r2.previous_epoch, 1);
    assert_eq!(r2.new_epoch, 2);
    assert_eq!(r2.chain_hash, hash0);
    assert_eq!(handle.evaluate(&0).action, 1);

    // Multi-victim OOM reclaim stops once needed_reclaim_mib is met and never touches protected OnDemand.
    let protected_od = OomCandidate {
        job_id: JobId::new(0, 1),
        tier: JobTier::OnDemand,
        runtime: JobRuntime::Rvisor,
        ram_requested_mib: 2_048,
        ram_limit_mib: 2_048,
        current_rss_mib: 2_048,
        warden_rss_mib: 64,
        guest_rss_mib: 1_984,
        psi_mem_some_avg10_bps: 0,
    };
    let batch1 = OomCandidate {
        job_id: JobId::new(0, 2),
        tier: JobTier::Batch,
        runtime: JobRuntime::Rvisor,
        ram_requested_mib: 256,
        ram_limit_mib: 1_024,
        current_rss_mib: 768,
        warden_rss_mib: 64,
        guest_rss_mib: 704,
        psi_mem_some_avg10_bps: 100,
    };
    let spot1 = OomCandidate {
        job_id: JobId::new(0, 3),
        tier: JobTier::Spot,
        runtime: JobRuntime::Rvisor,
        ram_requested_mib: 256,
        ram_limit_mib: 1_024,
        current_rss_mib: 512,
        warden_rss_mib: 64,
        guest_rss_mib: 448,
        psi_mem_some_avg10_bps: 100,
    };
    let victims = WorkerOomCore::default().select_eviction_victims(&OomContext {
        worker_id: 1,
        needed_reclaim_mib: 1_000,
        candidates: vec![protected_od, batch1, spot1],
    });
    assert_eq!(victims.len(), 2);
    assert_eq!(victims[0].job_id, batch1.job_id);
    assert_eq!(victims[1].job_id, spot1.job_id);
}
