#![forbid(unsafe_code)]

//! Integration tests for Step 11 GPU class wiring in `rvisor-infra-scheduler`:
//! - Accepting `JOIN_GPU_CLASSES_VERSION` (v4) `JoinRequest` frames while negotiating session
//!   `PROTOCOL_VERSION` (`<= 3`).
//! - Interning and storing `HostProbe::gpu_classes` in `WorkerTable` from both direct worker
//!   joins and `MembershipWorkerBridge`.
//! - Filtering placement candidates by GPU model, VRAM, MIG profile, checkpointability, and count
//!   while keeping legacy `gpu_count`-only and non-GPU jobs working identically.

use std::collections::HashSet;
use std::io::Write;
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_infra_ami::{
    BinaryVersion, HostHardwareFacts, MachineRegistry, VersionRolloutWindow, cpu_caps,
};
use rvisor_infra_membership::{Locality as MembershipLocality, WorkerRecord, WorkerStatus};
use rvisor_infra_scheduler::wire::read_worker_frame_after_magic;
use rvisor_infra_scheduler::{
    AmiCatalogFilterHook, AmiRolloutVersionHook, BuiltinPlacementFallback, BurstPlacementContext,
    ConstraintError, DEFAULT_JOIN_SHAPE_CLASS, EqPeakHoldEstimator, FeasibilityReject,
    GpuAffinityScarcityHook, GpuClassRequirement, Guardrail, Hook, HookChain, HookVerdict,
    JobPlacementConstraints, JobPlacementRequirements, MachinePerfTierHook, MembershipWorkerBridge,
    PlacementCandidate, PlacementHardGuardrail, ProductionPlacementConfig, RegionLocalityHook,
    ReservationTracker, SchedulerConfig, SchedulerServer, SensitiveNumaPoolHook, UsageEstimator,
    WorkerCapacityLedger, WorkerCatalogSnapshot, WorkerHardwareIndex, WorkerHardwareProfile,
    WorkerJoinAdmissionPolicy, WorkerPlacementMeta, WorkerTable, build_production_placement_chain,
    select_worker_with_gpu_requirement,
};
use rvisor_infra_svid::{SvidId, SvidRole};
use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, FRAME_MAGIC, GpuClass,
    GpuRequirement, GpuSlotClass, HashAlgorithm, HostArch, HostProbe, JOIN_GPU_CLASSES_VERSION,
    JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, JoinRequest, LeaseTerm,
    MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION, PreemptionOutcome, RECORD_VERSION, WorkerId,
    WorkerMessage,
};

fn make_gpu_probe(gpu_count: u16, gpu_classes: Vec<GpuSlotClass>) -> HostProbe {
    HostProbe {
        arch: HostArch::X86_64,
        cpu_feature_fingerprint: [0x42; 32],
        total_memory_mib: 65_536,
        total_cpu_millis: 16_000,
        has_kvm: true,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable: false,
        reclaim_notice_ms: 0,
        gpu_count,
        kernel_major: 6,
        kernel_minor: 8,
        page_size_bytes: 4096,
        user_va_bits: 47,
        warden_build_digest: [0x11; 32],
        gpu_classes,
    }
}

fn h100_whole(count: u16) -> GpuSlotClass {
    GpuSlotClass {
        class: GpuClass {
            pci_vendor_id: 0x10de,
            pci_device_id: 0x2330,
            memory_mib: 81_920,
            driver_version: "580.105.08".into(),
            mig_profile: String::new(),
        },
        model: "NVIDIA H100 80GB HBM3".into(),
        count,
    }
}

fn h100_mig_1g10gb(count: u16) -> GpuSlotClass {
    GpuSlotClass {
        class: GpuClass {
            pci_vendor_id: 0x10de,
            pci_device_id: 0x2330,
            memory_mib: 10_240,
            driver_version: "580.105.08".into(),
            mig_profile: "1g.10gb".into(),
        },
        model: "NVIDIA H100 80GB HBM3".into(),
        count,
    }
}

fn l4_whole(count: u16) -> GpuSlotClass {
    GpuSlotClass {
        class: GpuClass {
            pci_vendor_id: 0x10de,
            pci_device_id: 0x27b8,
            memory_mib: 23_034,
            driver_version: "580.105.08".into(),
            mig_profile: String::new(),
        },
        model: "NVIDIA L4".into(),
        count,
    }
}

fn sample_job_request() -> JobCreateRequest {
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        request_id: [0xAA; 16],
        job_id: JobId::new(1, 1),
        tenant_id: 1,
        policy_id: 1,
        shape_class: 1,
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        cpu_millis: 2_000,
        memory_mib: 4_096,
        deadline_unix_ms: u64::MAX,
        batch_start_deadline_unix_ms: 0,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        manifest_digest: [0u8; 32],
        spec_digest: [0u8; 32],
        expected_incarnation: 0,
        affinity_hint: AffinityHint::default(),
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    }
}

#[test]
fn scheduler_accepts_join_gpu_classes_v4_negotiates_session_protocol_and_filters() {
    let mut server = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let addr = server.local_addr();

    // Connect worker 1 with JOIN_GPU_CLASSES_VERSION (v4) carrying H100 MIG + whole-card slots.
    let h100_slots = vec![h100_mig_1g10gb(7), h100_whole(4)];
    let mut s1 = TcpStream::connect(addr).expect("connect worker 1");
    s1.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let join1 = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: "gpu-h100-worker".into(),
        listen_addr: "10.0.1.1:9100".into(),
        tunnel_addr: String::new(),
        probe: make_gpu_probe(5, h100_slots.clone()),
    });
    let frame1 = join1
        .encode_frame_with_version(JOIN_GPU_CLASSES_VERSION, 11)
        .expect("encode v4 join");
    s1.write_all(&frame1).expect("send v4 join 1");

    let mut magic = [0u8; 4];
    std::io::Read::read_exact(&mut s1, &mut magic).expect("read magic 1");
    assert_eq!(magic, FRAME_MAGIC);
    let (resp_hdr1, resp_msg1) =
        read_worker_frame_after_magic(&mut s1, magic).expect("read JoinResponse 1");
    assert_eq!(resp_hdr1.correlation_id, 11);
    assert_eq!(resp_hdr1.version, PROTOCOL_VERSION);
    let wid1 = match resp_msg1 {
        WorkerMessage::JoinResponse(r) => {
            assert_eq!(r.negotiated_protocol_version, PROTOCOL_VERSION);
            r.worker_id
        }
        other => panic!("expected JoinResponse, got {other:?}"),
    };

    // Connect worker 2 with JOIN_GPU_CLASSES_VERSION (v4) carrying L4 whole cards.
    let l4_slots = vec![l4_whole(2)];
    let mut s2 = TcpStream::connect(addr).expect("connect worker 2");
    s2.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let join2 = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: "gpu-l4-worker".into(),
        listen_addr: "10.0.1.2:9100".into(),
        tunnel_addr: String::new(),
        probe: make_gpu_probe(2, l4_slots.clone()),
    });
    let frame2 = join2
        .encode_frame_with_version(JOIN_GPU_CLASSES_VERSION, 12)
        .expect("encode v4 join 2");
    s2.write_all(&frame2).expect("send v4 join 2");

    std::io::Read::read_exact(&mut s2, &mut magic).expect("read magic 2");
    let (_resp_hdr2, resp_msg2) =
        read_worker_frame_after_magic(&mut s2, magic).expect("read JoinResponse 2");
    let wid2 = match resp_msg2 {
        WorkerMessage::JoinResponse(r) => r.worker_id,
        other => panic!("expected JoinResponse, got {other:?}"),
    };

    // Wait briefly for both joins to register into WorkerTable.
    let deadline = Instant::now() + Duration::from_secs(2);
    while server.worker_table_len() < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(server.worker_gpu_classes(wid1), h100_slots);
    assert_eq!(server.worker_gpu_classes(wid2), l4_slots);

    // Filter by H100 whole card >= 80 GiB, checkpointable -> only wid1.
    let h100_req = GpuClassRequirement::from_gpu_requirement(&GpuRequirement {
        kind: "H100".into(),
        count: 4,
    })
    .with_min_memory_mib(80_000)
    .whole_card_only()
    .with_require_checkpointable(true);
    assert_eq!(
        server.filter_workers_by_gpu_requirement(&h100_req),
        vec![wid1]
    );

    // Filter by L4 x 2 -> only wid2.
    let l4_req = GpuClassRequirement::from_gpu_requirement(&GpuRequirement {
        kind: "L4".into(),
        count: 2,
    });
    assert_eq!(
        server.filter_workers_by_gpu_requirement(&l4_req),
        vec![wid2]
    );

    // Filter by MIG 1g.10gb x 6 -> only wid1 (unless checkpointability is required).
    let mig_req = GpuClassRequirement::from_gpu_requirement(&GpuRequirement {
        kind: "H100".into(),
        count: 6,
    })
    .with_mig_profile("1g.10gb");
    assert_eq!(
        server.filter_workers_by_gpu_requirement(&mig_req),
        vec![wid1]
    );
    assert!(
        server
            .filter_workers_by_gpu_requirement(&mig_req.with_require_checkpointable(true))
            .is_empty()
    );

    drop(s1);
    drop(s2);
    server.shutdown();
}

#[test]
fn placement_select_worker_with_gpu_requirement_respects_classes_and_legacy_count() {
    let now = Instant::now();
    let lease_exp = now + Duration::from_secs(30);

    let probe_h100_mig_only = make_gpu_probe(1, vec![h100_mig_1g10gb(7)]);
    let probe_h100_whole = make_gpu_probe(4, vec![h100_whole(4)]);
    let probe_l4 = make_gpu_probe(2, vec![l4_whole(2)]);
    let probe_legacy_gpu = make_gpu_probe(4, Vec::new());

    let candidates = vec![
        PlacementCandidate {
            worker_id: 1,
            probe: &probe_h100_mig_only,
            connected: true,
            draining: false,
            lease_expires_at: lease_exp,
            free_cpu_millis: 16_000,
            free_memory_mib: 65_536,
            active_jobs: 0,
        },
        PlacementCandidate {
            worker_id: 2,
            probe: &probe_h100_whole,
            connected: true,
            draining: false,
            lease_expires_at: lease_exp,
            free_cpu_millis: 16_000,
            free_memory_mib: 65_536,
            active_jobs: 0,
        },
        PlacementCandidate {
            worker_id: 3,
            probe: &probe_l4,
            connected: true,
            draining: false,
            lease_expires_at: lease_exp,
            free_cpu_millis: 16_000,
            free_memory_mib: 65_536,
            active_jobs: 0,
        },
        PlacementCandidate {
            worker_id: 4,
            probe: &probe_legacy_gpu,
            connected: true,
            draining: false,
            lease_expires_at: lease_exp,
            free_cpu_millis: 16_000,
            free_memory_mib: 65_536,
            active_jobs: 0,
        },
    ];

    let req = sample_job_request();
    let excluded = HashSet::new();

    // Checkpointable H100 skips worker 1 (MIG-only), worker 3 (L4), and worker 4 (legacy empty classes).
    let req_h100_ckpt = GpuClassRequirement::from_gpu_requirement(&GpuRequirement {
        kind: "H100".into(),
        count: 2,
    })
    .with_require_checkpointable(true);
    assert_eq!(
        select_worker_with_gpu_requirement(
            candidates.iter().cloned(),
            &req,
            Some(&req_h100_ckpt),
            &excluded,
            now,
        ),
        Some(2)
    );

    // MIG 1g.10gb x 5 picks worker 1.
    let req_mig = GpuClassRequirement::from_gpu_requirement(&GpuRequirement {
        kind: "H100".into(),
        count: 5,
    })
    .with_mig_profile("1g.10gb");
    assert_eq!(
        select_worker_with_gpu_requirement(
            candidates.iter().cloned(),
            &req,
            Some(&req_mig),
            &excluded,
            now,
        ),
        Some(1)
    );

    // L4 x 2 picks worker 3; L4 x 4 finds no match.
    let req_l4 = GpuClassRequirement::from_gpu_requirement(&GpuRequirement {
        kind: "L4".into(),
        count: 2,
    });
    assert_eq!(
        select_worker_with_gpu_requirement(
            candidates.iter().cloned(),
            &req,
            Some(&req_l4),
            &excluded,
            now,
        ),
        Some(3)
    );
    let req_l4_4 = GpuClassRequirement::from_gpu_requirement(&GpuRequirement {
        kind: "L4".into(),
        count: 4,
    });
    assert_eq!(
        select_worker_with_gpu_requirement(
            candidates.iter().cloned(),
            &req,
            Some(&req_l4_4),
            &excluded,
            now,
        ),
        None
    );

    // Count-only GPU request still matches legacy worker 4 when others are excluded.
    let mut only_legacy_excluded = HashSet::from([1, 2, 3]);
    let req_count_only = GpuClassRequirement::count_only(4);
    assert_eq!(
        select_worker_with_gpu_requirement(
            candidates.iter().cloned(),
            &req,
            Some(&req_count_only),
            &only_legacy_excluded,
            now,
        ),
        Some(4)
    );
    only_legacy_excluded.insert(4);
    assert_eq!(
        select_worker_with_gpu_requirement(
            candidates,
            &req,
            Some(&req_count_only),
            &only_legacy_excluded,
            now,
        ),
        None
    );
}

#[test]
fn membership_bridge_propagates_gpu_classes_into_worker_table_and_filters() {
    let mut bridge = MembershipWorkerBridge::new(DEFAULT_JOIN_SHAPE_CLASS);
    let mut table = WorkerTable::new();
    let mut reservations = ReservationTracker::new(1);
    let now = Instant::now();

    let h100_slots = vec![h100_mig_1g10gb(7), h100_whole(4)];
    let l4_slots = vec![l4_whole(2)];

    let rec_h100 = WorkerRecord {
        worker_id: 10,
        identity: "mem-h100".into(),
        listen_addr: "10.0.2.10:9100".into(),
        tunnel_addr: String::new(),
        probe: make_gpu_probe(5, h100_slots.clone()),
        locality: MembershipLocality::new("us-west-2", "usw2-az1", "vpc-gpu"),
        lease_term: LeaseTerm(1),
        lease_renewal_seq: 0,
        lease_duration_ms: 15_000,
        fence_margin_ms: 3_000,
        tunnel_key: [0x10; 32],
        telemetry_interval_ms: 5_000,
        status: WorkerStatus::Active,
    };
    let rec_l4 = WorkerRecord {
        worker_id: 20,
        identity: "mem-l4".into(),
        listen_addr: "10.0.2.20:9100".into(),
        tunnel_addr: String::new(),
        probe: make_gpu_probe(2, l4_slots.clone()),
        locality: MembershipLocality::new("us-west-2", "usw2-az1", "vpc-gpu"),
        lease_term: LeaseTerm(2),
        lease_renewal_seq: 0,
        lease_duration_ms: 15_000,
        fence_margin_ms: 3_000,
        tunnel_key: [0x20; 32],
        telemetry_interval_ms: 5_000,
        status: WorkerStatus::Active,
    };

    let summary = bridge.apply_snapshot(&[rec_h100, rec_l4], &mut table, &mut reservations, now);
    assert_eq!(summary.upserted, 2);
    assert_eq!(table.worker_gpu_classes(10), h100_slots);
    assert_eq!(table.worker_gpu_classes(20), l4_slots);
    assert_eq!(table.gpu_class_interner().len(), 3);

    let req_h100 = GpuClassRequirement::from_gpu_requirement(&GpuRequirement {
        kind: "H100".into(),
        count: 4,
    })
    .whole_card_only();
    assert_eq!(table.filter_workers_by_gpu_requirement(&req_h100), vec![10]);

    let req_l4 = GpuClassRequirement::from_gpu_requirement(&GpuRequirement {
        kind: "L4".into(),
        count: 1,
    });
    assert_eq!(table.filter_workers_by_gpu_requirement(&req_l4), vec![20]);
}

fn gpu_worker_ledger(
    worker_id: WorkerId,
    gpu_kind: Option<&str>,
    gpu_total: u16,
    allocatable_ram_mib: u64,
    sensitive_numa_isolated: bool,
) -> WorkerCapacityLedger {
    WorkerCapacityLedger::new(WorkerHardwareProfile {
        vivid: false,
        vivid_partial_restore: false,
        worker_id,
        arch: HostArch::X86_64,
        cpu_caps: cpu_caps::X86_AVX512_AI,
        cpu_perf_score: 1.3,
        gpu_kind: gpu_kind.map(str::to_owned),
        gpu_total,
        region: "us-east-1".to_string(),
        reclaimable: false,
        draining: false,
        sensitive_numa_isolated,
        allocatable_cpu_millis: 16_000,
        allocatable_ram_mib,
        allocatable_disk_mib: 204_800,
    })
}

fn gpu_worker_meta(
    version: BinaryVersion,
    region_id: u16,
    gpu_kind: Option<&str>,
    gpu_free: u16,
    gpu_classes: Vec<GpuSlotClass>,
    dedicated_sensitive_pool: bool,
) -> WorkerPlacementMeta {
    WorkerPlacementMeta {
        binary_version: version,
        region_id,
        machine_class: "p5.48xlarge".to_string(),
        cpu_perf_score: 1_300,
        gpu_kind: gpu_kind.map(str::to_owned),
        gpu_free,
        gpu_classes,
        dedicated_sensitive_pool,
        cpu_caps_mask: cpu_caps::X86_AVX512_AI,
    }
}

fn gpu_constraints(
    gpu_kind: Option<&str>,
    gpu_count: u16,
    gpu_exact_class: Option<GpuClass>,
) -> JobPlacementConstraints {
    JobPlacementConstraints {
        gpu_kind: gpu_kind.map(str::to_owned),
        gpu_count,
        gpu_exact_class,
        ..Default::default()
    }
}

fn burst_ctx(
    job_id: JobId,
    constraints: JobPlacementConstraints,
    workers: Vec<WorkerCapacityLedger>,
) -> BurstPlacementContext {
    let estimator: Arc<dyn UsageEstimator> = Arc::new(EqPeakHoldEstimator::default());
    BurstPlacementContext {
        job_id,
        constraints,
        workers,
        estimator,
        now_unix_ms: 1_700_000_000_000,
        rng_seed: 42,
    }
}

fn h100_with_driver(driver_version: &str, count: u16) -> GpuSlotClass {
    let mut slot = h100_whole(count);
    slot.class.driver_version = driver_version.to_owned();
    slot
}

fn h100_with_memory(memory_mib: u32, count: u16) -> GpuSlotClass {
    let mut slot = h100_whole(count);
    slot.class.memory_mib = memory_mib;
    slot
}

fn assert_exact_class_pair(
    free_pairs: [(u16, u16); 2],
    slot_a: impl Fn(u16) -> GpuSlotClass,
    slot_b: impl Fn(u16) -> GpuSlotClass,
    base_seq: u64,
) {
    let v10 = BinaryVersion::new(10).unwrap();
    for (w1_free, w2_free) in free_pairs {
        let w1 = gpu_worker_ledger(1, Some("nvidia-h100"), w1_free, 32_768, false);
        let w2 = gpu_worker_ledger(2, Some("nvidia-h100"), w2_free, 32_768, false);
        let s1 = slot_a(w1_free);
        let s2 = slot_b(w2_free);

        let mut index = WorkerHardwareIndex::new();
        index.insert(
            1,
            gpu_worker_meta(
                v10,
                1,
                Some("nvidia-h100"),
                w1_free,
                vec![s1.clone()],
                false,
            ),
        );
        index.insert(
            2,
            gpu_worker_meta(
                v10,
                1,
                Some("nvidia-h100"),
                w2_free,
                vec![s2.clone()],
                false,
            ),
        );

        let chain = HookChain::new(
            vec![Arc::new(GpuAffinityScarcityHook::new(
                Arc::new(index),
                false,
            ))],
            Arc::new(BuiltinPlacementFallback::default()),
            Arc::new(PlacementHardGuardrail),
        );

        let req_b = gpu_constraints(Some("nvidia-h100"), 2, Some(s2.class.clone()));
        let req_a = gpu_constraints(Some("nvidia-h100"), 2, Some(s1.class.clone()));
        let req_b_no_kind = gpu_constraints(None, 2, Some(s2.class.clone()));
        let req_kind = gpu_constraints(Some("nvidia-h100"), 2, None);

        for workers in [vec![w1.clone(), w2.clone()], vec![w2.clone(), w1.clone()]] {
            let out_b = chain.evaluate(
                &burst_ctx(JobId::new(1, base_seq), req_b.clone(), workers.clone()),
                0,
            );
            assert_eq!(out_b.action, Some(2));
            assert_eq!(out_b.matched_hook_index, Some(0));

            let out_a = chain.evaluate(
                &burst_ctx(JobId::new(1, base_seq + 1), req_a.clone(), workers.clone()),
                0,
            );
            assert_eq!(out_a.action, Some(1));

            let out_no_kind = chain.evaluate(
                &burst_ctx(
                    JobId::new(1, base_seq + 2),
                    req_b_no_kind.clone(),
                    workers.clone(),
                ),
                0,
            );
            assert_eq!(out_no_kind.action, Some(2));

            let expected_tightest = if w1_free < w2_free { 1 } else { 2 };
            let out_kind = chain.evaluate(
                &burst_ctx(JobId::new(1, base_seq + 3), req_kind.clone(), workers),
                0,
            );
            assert_eq!(out_kind.action, Some(expected_tightest));
        }
    }
}

#[test]
fn gpu_hook_exact_class_picks_matching_worker_for_driver_memory_and_mig() {
    assert_exact_class_pair(
        [(2, 8), (8, 2)],
        |n| h100_with_driver("570.124.06", n),
        |n| h100_with_driver("580.105.08", n),
        1,
    );
    assert_exact_class_pair(
        [(2, 6), (6, 2)],
        |n| h100_with_memory(40_960, n),
        |n| h100_with_memory(81_920, n),
        10,
    );
    assert_exact_class_pair([(2, 6), (6, 2)], h100_whole, h100_mig_1g10gb, 20);
}

#[test]
fn gpu_hook_exact_class_rejects_unadvertised_short_count_and_legacy_workers() {
    let v10 = BinaryVersion::new(10).unwrap();

    // Worker 1: legacy worker (no advertised gpu_classes, matching gpu_kind, 4 free GPUs).
    let w_legacy = gpu_worker_ledger(1, Some("nvidia-h100"), 4, 32_768, false);
    // Worker 2: 4 total/free GPUs, but only 1 slot of target class + 3 slots of another class.
    let w_short = gpu_worker_ledger(2, Some("nvidia-h100"), 4, 32_768, false);
    // Worker 3: 8 free GPUs of a different driver class.
    let w_other = gpu_worker_ledger(3, Some("nvidia-h100"), 8, 32_768, false);
    // Worker 4: legacy worker whose profile says H100 while index meta says L4.
    let w_meta_mismatch = gpu_worker_ledger(4, Some("nvidia-h100"), 4, 32_768, false);

    let target_class = h100_with_driver("580.105.08", 1).class;
    let other_slot = h100_with_driver("570.124.06", 3);

    let mut index = WorkerHardwareIndex::new();
    index.insert(
        1,
        gpu_worker_meta(v10, 1, Some("nvidia-h100"), 4, Vec::new(), false),
    );
    index.insert(
        2,
        gpu_worker_meta(
            v10,
            1,
            Some("nvidia-h100"),
            4,
            vec![h100_with_driver("580.105.08", 1), other_slot],
            false,
        ),
    );
    index.insert(
        3,
        gpu_worker_meta(
            v10,
            1,
            Some("nvidia-h100"),
            8,
            vec![h100_with_driver("570.124.06", 8)],
            false,
        ),
    );
    index.insert(
        4,
        gpu_worker_meta(v10, 1, Some("nvidia-l4"), 4, Vec::new(), false),
    );

    let hook = Arc::new(GpuAffinityScarcityHook::new(Arc::new(index), false));
    let chain = HookChain::new(
        vec![hook.clone()],
        Arc::new(BuiltinPlacementFallback::default()),
        Arc::new(PlacementHardGuardrail),
    );

    // 1. No worker advertises the requested exact class at all -> Action(None), no fallback.
    let mut unseen_class = target_class.clone();
    unseen_class.driver_version = "590.00.00".into();
    let req_unseen = gpu_constraints(Some("nvidia-h100"), 1, Some(unseen_class));
    let ctx_unseen = burst_ctx(
        JobId::new(1, 30),
        req_unseen,
        vec![w_legacy.clone(), w_short.clone(), w_other.clone()],
    );
    assert_eq!(hook.evaluate(&ctx_unseen), HookVerdict::Action(None));
    let out_unseen = chain.evaluate(&ctx_unseen, 0);
    assert_eq!(out_unseen.action, None);
    assert_eq!(out_unseen.matched_hook_index, Some(0));
    assert!(!out_unseen.used_terminal_fallback);

    // 2. Worker 2 has 4 total GPUs (1 of exact class + 3 of another) -> not a candidate for count=2.
    let req_2 = gpu_constraints(Some("nvidia-h100"), 2, Some(target_class.clone()));
    let out_short = chain.evaluate(
        &burst_ctx(JobId::new(1, 31), req_2, vec![w_short.clone()]),
        0,
    );
    assert_eq!(out_short.action, None);
    assert_eq!(out_short.matched_hook_index, Some(0));
    // Same worker IS a candidate when count=1.
    let req_1 = gpu_constraints(Some("nvidia-h100"), 1, Some(target_class.clone()));
    let out_1 = chain.evaluate(
        &burst_ctx(JobId::new(1, 32), req_1.clone(), vec![w_short]),
        0,
    );
    assert_eq!(out_1.action, Some(2));

    // 3. Legacy worker (empty gpu_classes, matching gpu_kind) is rejected when exact class is set,
    //    and remains a candidate when exact class is unset.
    let out_legacy_exact = chain.evaluate(
        &burst_ctx(JobId::new(1, 33), req_1, vec![w_legacy.clone()]),
        0,
    );
    assert_eq!(out_legacy_exact.action, None);
    assert_eq!(out_legacy_exact.matched_hook_index, Some(0));

    let req_kind_only = gpu_constraints(Some("nvidia-h100"), 2, None);
    let out_legacy_kind = chain.evaluate(
        &burst_ctx(JobId::new(1, 34), req_kind_only.clone(), vec![w_legacy]),
        0,
    );
    assert_eq!(out_legacy_kind.action, Some(1));
    assert_eq!(out_legacy_kind.matched_hook_index, Some(0));

    // Legacy worker whose index meta disagrees on gpu_kind is rejected on the kind-only path.
    let out_meta_mismatch = chain.evaluate(
        &burst_ctx(JobId::new(1, 35), req_kind_only, vec![w_meta_mismatch]),
        0,
    );
    assert_eq!(out_meta_mismatch.action, None);
    assert_eq!(out_meta_mismatch.matched_hook_index, Some(0));
}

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
