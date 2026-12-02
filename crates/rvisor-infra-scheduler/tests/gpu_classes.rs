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
use std::time::{Duration, Instant};

use rvisor_infra_membership::{Locality as MembershipLocality, WorkerRecord, WorkerStatus};
use rvisor_infra_scheduler::wire::read_worker_frame_after_magic;
use rvisor_infra_scheduler::{
    DEFAULT_JOIN_SHAPE_CLASS, GpuClassRequirement, MembershipWorkerBridge, PlacementCandidate,
    ReservationTracker, SchedulerConfig, SchedulerServer, WorkerTable,
    select_worker_with_gpu_requirement,
};
use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, FRAME_MAGIC, GpuClass,
    GpuRequirement, GpuSlotClass, HashAlgorithm, HostArch, HostProbe, JOIN_GPU_CLASSES_VERSION,
    JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, JoinRequest, LeaseTerm,
    MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION, PreemptionOutcome, RECORD_VERSION,
    WorkerMessage,
};

fn make_gpu_probe(gpu_count: u16, gpu_classes: Vec<GpuSlotClass>) -> HostProbe {
    HostProbe {
        arch: HostArch::X86_64,
        cpu_feature_fingerprint: [0x42; 32],
        total_memory_mib: 65_536,
        total_cpu_millis: 16_000,
        has_kvm: true,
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
