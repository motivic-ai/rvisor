use super::*;
use std::time::Duration;

use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, HashAlgorithm, HostArch,
    JobCreateRequest, JobId, JobKind, PreemptionOutcome, RECORD_VERSION,
};

use crate::plugin::wasm_gen::{
    build_hostile_bypass_wasm, build_infinite_loop_wasm, build_oom_plugin_wasm,
};
use crate::stages::FilterReject;
use crate::table::{WorkerHostMeta, WorkerRow};

fn make_req(seq: u64, tier: JobTier, cpu: u32, mem: u32, shape: u32) -> BatchPlacementRequest {
    BatchPlacementRequest::new(
        JobId::new(0, seq),
        JobCreateRequest {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            record_version: RECORD_VERSION,
            blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            kind: JobKind::Sandbox,
            runtime: rvisor_protocol::JobRuntime::Rvisor,
            shape_class: shape,
            tenant_id: 1,
            request_id: [seq as u8; 16],
            manifest_digest: [0; 32],
            spec_digest: [0x11; 32],
            cpu_millis: cpu,
            memory_mib: mem,
            deadline_unix_ms: 9_999_999_999,
            flags: CreateFlags::new(CreateMode::Create, tier, PreemptionOutcome::Move, false),
            policy_id: 0,
            affinity_hint: AffinityHint::default(),
            job_id: JobId::ZERO,
            batch_start_deadline_unix_ms: match tier {
                JobTier::Batch => 9_999_999_999,
                JobTier::OnDemand | JobTier::Spot => 0,
            },
            expected_incarnation: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            attribution_id: [0; 16],
            origin_request_id: [0; 16],
        },
    )
}

#[test]
fn gpu_batch_debits_the_last_card_across_native_and_wasm_tier_buckets() {
    let now = Instant::now();
    let mut table = WorkerTable::new();
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, now + Duration::from_secs(60));
    table.upsert(
        WorkerRow {
            worker_id: 1,
            lease_term: 1,
            shape_class: 1,
            free_cpu_millis: 4000,
            total_cpu_millis: 4000,
            free_memory_mib: 4096,
            total_memory_mib: 4096,
            ..Default::default()
        },
        meta,
    );
    table.set_worker_gpu_classes(1, 1, &[]);
    table.sync_soa_bytes();
    let reservations = ReservationTracker::new(0);
    let wasm = PluginHost::with_builtin_spread(PluginHostConfig::default()).unwrap();
    for second in [JobTier::OnDemand, JobTier::Spot] {
        let mut requests = [
            make_req(1, JobTier::OnDemand, 125, 256, 1),
            make_req(2, second, 125, 256, 1),
        ];
        for r in &mut requests {
            r.request.gpu_count = 1;
        }
        for result in [
            wasm.place_batch(&table, &reservations, &requests, 1, now),
            place_batch_native(
                &table,
                &reservations,
                &requests,
                1,
                0,
                now,
                BuiltinPolicy::Spread,
                0,
                true,
                FallbackReason::None,
            ),
        ] {
            assert_eq!(result.decisions[0].worker_id, Some(1));
            assert_eq!(result.decisions[1].worker_id, None);
        }
    }
}

#[test]
fn vivid_restore_filters_sticky_native_samples_and_validates_wasm_choices() {
    let now = Instant::now();
    let mut table = WorkerTable::new();
    let mut meta = WorkerHostMeta::compliant(HostArch::X86_64, now + Duration::from_secs(60));
    for worker_id in 1..=2 {
        meta.vivid = true;
        meta.vivid_partial_restore = worker_id == 2;
        table.upsert(
            WorkerRow {
                worker_id,
                lease_term: 1,
                shape_class: 1,
                free_cpu_millis: 4000,
                total_cpu_millis: 4000,
                free_memory_mib: 8192,
                total_memory_mib: 8192,
                ..Default::default()
            },
            meta,
        );
    }
    table.sync_soa_bytes();
    let reservations = ReservationTracker::new(0);
    let mut req = make_req(1, JobTier::OnDemand, 500, 256, 1);
    req.request.runtime = rvisor_protocol::JobRuntime::Vivid;
    req.request.manifest_digest = [9; 32];
    req.request.affinity_hint.worker_id = 1;
    let requests = [req];
    let host = PluginHost::with_builtin_spread(PluginHostConfig::default()).unwrap();
    for (index, expected) in [
        (
            0,
            FallbackReason::HostValidationRejected(FilterReject::VividLazyMemoryUnavailable),
        ),
        (1, FallbackReason::None),
    ] {
        host.swap_plugin_bytes(
            "fixed",
            &build_hostile_bypass_wasm(index, u64::from(index) + 1),
        )
        .unwrap();
        let result = host.place_batch(&table, &reservations, &requests, 1, now);
        assert_eq!(result.decisions[0].worker_id, Some(2));
        assert_eq!(result.decisions[0].fallback_reason, expected);
    }
    for sample_k in [0, 1] {
        let result = place_batch_native(
            &table,
            &reservations,
            &requests,
            1,
            1,
            now,
            BuiltinPolicy::Pack,
            sample_k,
            true,
            FallbackReason::NoPluginLoaded,
        );
        assert_eq!(result.decisions[0].worker_id, Some(2));
        assert_eq!(
            result.trace.requests[0].stage_rejections.vivid_lazy_memory,
            1
        );
    }
    let counts = count_builtin_rejections(
        &table,
        &SparseCapacityOverlay::with_capacity(0),
        &requests[0],
        0,
        now,
        2,
    );
    assert_eq!(counts.vivid_lazy_memory, 1);
    assert_eq!(counts.total_rejected(), 1);
    let recorded = RecordedBatch::capture(1, &table, &reservations, &requests, 1, 0, now, vec![]);
    let replay = RecordedBatch::decode(&recorded.encode()).unwrap();
    let (table, _) = replay.materialize(now);
    assert!(table.host_meta[0].vivid && !table.host_meta[0].vivid_partial_restore);
    assert!(table.host_meta[1].vivid && table.host_meta[1].vivid_partial_restore);
}

#[test]
fn pack_and_spread_wasm_match_native_bit_for_bit() {
    let now = Instant::now();
    let exp = now + Duration::from_secs(60);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);

    let mut table = WorkerTable::with_capacity(64);
    for i in 1..=64u64 {
        let used = ((i % 7) as u32) * 400;
        table.upsert(
            WorkerRow {
                worker_id: i,
                lease_term: 1,
                shape_class: if i % 4 == 0 { 2 } else { 1 },
                region_id: (i % 3 + 1) as u16,
                az_id: (i % 6 + 10) as u32,
                vpc_id: (i % 12 + 100) as u32,
                free_cpu_millis: 4000 - used,
                free_memory_mib: 8192 - used,
                total_cpu_millis: 4000,
                total_memory_mib: 8192,
                active_jobs: (i % 7) as u32,
                reclaimable: u8::from(i % 2 == 0),
                draining: u8::from(i % 19 == 0),
                ..Default::default()
            },
            meta,
        );
    }
    table.sync_soa_bytes();

    let mut reservations = ReservationTracker::new(0);
    reservations.record(3, JobId::new(0, 900), 1000, 1024);
    reservations.record(5, JobId::new(0, 901), 500, 512);

    let requests: Vec<BatchPlacementRequest> = (1..=16)
        .map(|i| {
            let tier = match i % 3 {
                0 => JobTier::Spot,
                1 => JobTier::OnDemand,
                _ => JobTier::Batch,
            };
            make_req(i, tier, 500, 512, 1)
        })
        .collect();

    for (policy, host_res_fn) in [
        (
            BuiltinPolicy::Pack,
            PluginHost::with_builtin_pack
                as fn(PluginHostConfig) -> Result<PluginHost, PluginError>,
        ),
        (BuiltinPolicy::Spread, PluginHost::with_builtin_spread),
    ] {
        for &sample_k in &[0u32, 16] {
            for &seed in &[0u64, 0xCAFE_BABE_1234_5678] {
                // One tier per bucket (OnDemand, Spot, Batch) for exact bit-parity; mixed
                // requests split into two Wasm buckets so OnDemand never sees spot workers.
                for tier in [JobTier::OnDemand, JobTier::Spot, JobTier::Batch] {
                    let reqs: Vec<BatchPlacementRequest> = requests
                        .iter()
                        .filter(|r| r.request.flags.tier().unwrap() == tier)
                        .cloned()
                        .collect();
                    let cfg = PluginHostConfig {
                        sample_k,
                        fallback_policy: policy,
                        ..Default::default()
                    };
                    let host = host_res_fn(cfg).expect("init host");
                    let wasm_res = host.place_batch(&table, &reservations, &reqs, seed, now);
                    let native_res = place_batch_native(
                        &table,
                        &reservations,
                        &reqs,
                        seed,
                        1,
                        now,
                        policy,
                        sample_k,
                        true,
                        FallbackReason::None,
                    );
                    assert_eq!(
                        wasm_res.decisions, native_res.decisions,
                        "mismatch for policy={policy:?} sample_k={sample_k} seed={seed} tier={tier:?}"
                    );
                    assert!(wasm_res.trace.fuel_consumed > 0);
                    assert_eq!(wasm_res.trace.fallback_count, 0);
                }
            }
        }
    }
}

#[test]
fn hostile_infinite_loop_oom_and_filter_bypass_plugins_trap_and_fallback_cleanly() {
    let now = Instant::now();
    let exp = now + Duration::from_secs(60);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);

    let mut table = WorkerTable::with_capacity(2);
    // Worker 1 (index 0): reclaimable (MUST NOT receive OnDemand!)
    table.upsert(
        WorkerRow {
            worker_id: 1,
            lease_term: 1,
            shape_class: 1,
            free_cpu_millis: 4000,
            free_memory_mib: 8192,
            total_cpu_millis: 4000,
            total_memory_mib: 8192,
            reclaimable: 1,
            ..Default::default()
        },
        meta,
    );
    // Worker 2 (index 1): steady on-demand eligible
    table.upsert(
        WorkerRow {
            worker_id: 2,
            lease_term: 1,
            shape_class: 1,
            free_cpu_millis: 4000,
            free_memory_mib: 8192,
            total_cpu_millis: 4000,
            total_memory_mib: 8192,
            reclaimable: 0,
            ..Default::default()
        },
        meta,
    );
    table.sync_soa_bytes();

    let reservations = ReservationTracker::new(0);
    let reqs = vec![make_req(1, JobTier::OnDemand, 1000, 512, 1)];

    // 1. Infinite loop plugin -> traps with OutOfFuel, falls back cleanly to Worker 2.
    let cfg = PluginHostConfig {
        fuel_budget: 100_000,
        ..Default::default()
    };
    let host = PluginHost::with_builtin_spread(cfg).unwrap();
    host.swap_plugin_bytes("evil_loop", &build_infinite_loop_wasm())
        .unwrap();
    let res = host.place_batch(&table, &reservations, &reqs, 0, now);
    assert_eq!(res.decisions[0].worker_id, Some(2));
    assert_eq!(res.decisions[0].fallback_reason, FallbackReason::OutOfFuel);
    assert_eq!(res.trace.batch_fallback_reason, FallbackReason::OutOfFuel);

    // 2. OOM plugin -> refused by 4 MiB StoreLimits, falls back cleanly to Worker 2.
    host.swap_plugin_bytes("evil_oom", &build_oom_plugin_wasm())
        .unwrap();
    let res_oom = host.place_batch(&table, &reservations, &reqs, 0, now);
    assert_eq!(res_oom.decisions[0].worker_id, Some(2));
    assert_eq!(
        res_oom.decisions[0].fallback_reason,
        FallbackReason::MemoryLimitExceeded
    );

    // 3. Hostile filter-bypass plugin attempting to place OnDemand onto reclaimable Worker 1!
    host.swap_plugin_bytes("evil_bypass", &build_hostile_bypass_wasm(0, 1))
        .unwrap();
    let res_bypass = host.place_batch(&table, &reservations, &reqs, 0, now);
    assert_eq!(
        res_bypass.decisions[0].worker_id,
        Some(2),
        "host MUST reject reclaimable worker for OnDemand and re-place onto steady Worker 2"
    );
    assert_eq!(
        res_bypass.decisions[0].fallback_reason,
        FallbackReason::HostValidationRejected(FilterReject::OnDemandTierExcludesReclaimable)
    );
}

#[test]
fn place_batch_short_circuits_workflow_and_places_image_build_without_wasm_fallback() {
    let now = Instant::now();
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, now + Duration::from_secs(60));
    let mut table = WorkerTable::with_capacity(2);
    table.upsert(
        WorkerRow {
            worker_id: 1,
            lease_term: 1,
            last_telemetry_ms: 0,
            shape_class: 1,
            az_id: 1,
            vpc_id: 1,
            reclaim_notice_ms: 0,
            free_cpu_millis: 4000,
            free_memory_mib: 8192,
            total_cpu_millis: 4000,
            total_memory_mib: 8192,
            active_jobs: 0,
            region_id: 1,
            reclaimable: 0,
            draining: 0,
        },
        meta,
    );
    table.sync_soa_bytes();

    let reservations = ReservationTracker::new(0);
    let host = PluginHost::with_builtin_spread(PluginHostConfig::default()).unwrap();

    let mut build_req = make_req(10, JobTier::OnDemand, 500, 256, 1);
    build_req.request.kind = JobKind::ImageBuild;
    let mut wf_req = make_req(12, JobTier::OnDemand, 500, 256, 1);
    wf_req.request.kind = JobKind::Workflow;
    let sandbox_req = make_req(11, JobTier::OnDemand, 500, 256, 1);

    // 1. Pure Workflow batch -> zero Wasm invocation, zero fallback_count.
    let res_only_wf = host.place_batch(&table, &reservations, &[wf_req.clone()], 0, now);
    assert_eq!(res_only_wf.decisions.len(), 1);
    assert_eq!(res_only_wf.decisions[0].worker_id, None);
    assert_eq!(
        res_only_wf.decisions[0].fallback_reason,
        FallbackReason::None
    );
    assert_eq!(res_only_wf.trace.placed_count, 0);
    assert_eq!(res_only_wf.trace.fallback_count, 0);
    assert_eq!(res_only_wf.trace.fuel_consumed, 0);
    assert_eq!(
        res_only_wf.trace.batch_fallback_reason,
        FallbackReason::None
    );

    // 2. Mixed [Workflow, ImageBuild, Sandbox] batch -> ImageBuild and Sandbox place cleanly,
    //    Workflow refused with fallback_count == 0.
    let res_mixed = host.place_batch(
        &table,
        &reservations,
        &[wf_req, build_req, sandbox_req],
        0,
        now,
    );
    assert_eq!(res_mixed.decisions.len(), 3);
    assert_eq!(res_mixed.decisions[0].worker_id, None);
    assert_eq!(res_mixed.decisions[1].worker_id, Some(1));
    assert_eq!(res_mixed.decisions[2].worker_id, Some(1));
    assert_eq!(res_mixed.trace.placed_count, 2);
    assert_eq!(res_mixed.trace.fallback_count, 0);
    assert_eq!(res_mixed.trace.batch_fallback_reason, FallbackReason::None);
}

#[test]
fn mixed_model_worker_reservations_track_last_matching_card() {
    use rvisor_protocol::{GpuClass, GpuSlotClass};

    let now = Instant::now();
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, now + Duration::from_secs(60));
    let mut table = WorkerTable::with_capacity(2);
    table.upsert(
        WorkerRow {
            worker_id: 1,
            lease_term: 1,
            last_telemetry_ms: 0,
            shape_class: 1,
            az_id: 1,
            vpc_id: 1,
            reclaim_notice_ms: 0,
            free_cpu_millis: 8000,
            free_memory_mib: 16384,
            total_cpu_millis: 8000,
            total_memory_mib: 16384,
            active_jobs: 0,
            region_id: 1,
            reclaimable: 0,
            draining: 0,
        },
        meta,
    );
    table.set_worker_gpu_classes(
        1,
        2,
        &[
            GpuSlotClass {
                class: GpuClass {
                    pci_device_id: 1,
                    ..Default::default()
                },
                model: "NVIDIA L40S".into(),
                count: 1,
            },
            GpuSlotClass {
                class: GpuClass {
                    pci_device_id: 2,
                    ..Default::default()
                },
                model: "NVIDIA H100 80GB HBM3".into(),
                count: 1,
            },
        ],
    );
    table.sync_soa_bytes();

    let reservations = ReservationTracker::new(0);
    let host = PluginHost::with_builtin_spread(PluginHostConfig::default()).unwrap();

    let gpu_req = |seq: u64, tier: JobTier, kind: &str| {
        let mut r = make_req(seq, tier, 500, 256, 1);
        r.request.gpu_count = 1;
        r.request.gpu_kind = GpuKind::new(kind).unwrap();
        r
    };

    // 1. Same-tier batch: 1 L40S + 1 L40S + 1 H100 on a worker with 1 L40S + 1 H100.
    //    First L40S takes the last L40S; second L40S cannot place; H100 still places.
    let same_tier = host.place_batch(
        &table,
        &reservations,
        &[
            gpu_req(1, JobTier::OnDemand, "l40s"),
            gpu_req(2, JobTier::OnDemand, "l40s"),
            gpu_req(3, JobTier::OnDemand, "h100"),
        ],
        0,
        now,
    );
    assert_eq!(same_tier.decisions[0].worker_id, Some(1));
    assert_eq!(same_tier.decisions[1].worker_id, None);
    assert_eq!(same_tier.decisions[2].worker_id, Some(1));

    // 2. Mixed-tier batch (OnDemand L40S carries forward into Spot bucket):
    //    OnDemand L40S takes the last L40S; Spot L40S cannot place; Spot H100 places.
    let mixed_tier = host.place_batch(
        &table,
        &reservations,
        &[
            gpu_req(4, JobTier::OnDemand, "l40s"),
            gpu_req(5, JobTier::Spot, "l40s"),
            gpu_req(6, JobTier::Spot, "h100"),
        ],
        0,
        now,
    );
    assert_eq!(mixed_tier.decisions[0].worker_id, Some(1));
    assert_eq!(mixed_tier.decisions[1].worker_id, None);
    assert_eq!(mixed_tier.decisions[2].worker_id, Some(1));

    // 3. Prior active GPU placement on the worker (1 L40S held):
    //    a new L40S cannot place, while an H100 still places.
    table
        .gpu_jobs
        .insert(1, vec![(GpuKind::new("l40s").unwrap(), 1)]);
    let with_held = host.place_batch(
        &table,
        &reservations,
        &[
            gpu_req(7, JobTier::OnDemand, "l40s"),
            gpu_req(8, JobTier::OnDemand, "h100"),
        ],
        0,
        now,
    );
    assert_eq!(with_held.decisions[0].worker_id, None);
    assert_eq!(with_held.decisions[1].worker_id, Some(1));
}
