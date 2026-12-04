#![forbid(unsafe_code)]

//! Comprehensive integration tests for M5 Packages C3 & C4 (`rvisor-infra-scheduler`):
//! - The generated built-in filter stages (`page_size`, `va_width`, `draining`,
//!   `shape_class`, `job_tier`, `capacity`, `vivid`) + mixed-tier `OnDemand` non-visibility
//! - Per-shard watermark reservation reconciliation under out-of-order telemetry
//! - Sticky restore affinity cascade (`worker -> VPC -> AZ -> region`, M5 Demo 5) + region pin + seeded tie-breaking
//! - Live atomic `pack` <-> `spread` plugin swap on `SchedulerServer` and under concurrent load
//! - Parallel shadow mode agreement/diff metrics & hostile-shadow isolation
//! - Deterministic batch recording, binary serialization, offline replay, and decision-trace schema
//! - Hostile Wasm plugin containment (infinite loop `OutOfFuel`, OOM `StoreLimits`, filter bypass, capacity over-commit)

#[path = "../stage_codegen.rs"]
mod stage_codegen;

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_scheduler::{
    AffinityTier, BUILTIN_STAGES, BatchDecisionTrace, BatchPlacementRequest, BuiltinPolicy,
    CompiledPlugin, DEFAULT_FUEL_BUDGET, FallbackReason, FilterReject, MAX_PLUGIN_MEMORY_BYTES,
    PluginError, PluginHost, PluginHostConfig, PluginInstance, RecordedBatch, ReservationTracker,
    SchedulerConfig, SchedulerServer, ShardWatermark, TelemetryReconcileOutcome, WorkerHostMeta,
    WorkerLocality, WorkerRow, WorkerTable, WorkerTelemetryBatch, build_hostile_bypass_wasm,
    build_infinite_loop_wasm, build_oom_plugin_wasm, build_pack_plugin_wasm,
    build_spread_plugin_wasm, builtin_pack_plugin, builtin_spread_plugin, compare_replay,
    place_batch_native, replay_batch_with_plugin,
};
use rvisor_protocol::{
    AdmitDecision, AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, FrameHeader,
    HashAlgorithm, HostArch, HostProbe, JobCreateRequest, JobId, JobKind, JobTier, JoinRequest,
    JoinResponse, LeaseTerm, PreemptionOutcome, RECORD_VERSION, RequestId, SpawnAdmitReply,
    WorkerMessage,
};

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1_000, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn make_request(seq: u64, tier: JobTier, cpu: u32, mem: u32, shape_class: u32) -> JobCreateRequest {
    let mut req_id = [0u8; 16];
    req_id[0..8].copy_from_slice(&seq.to_le_bytes());
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: rvisor_protocol::JobRuntime::Rvisor,
        shape_class,
        tenant_id: 7,
        request_id: req_id,
        manifest_digest: [0u8; 32],
        spec_digest: [0x5A; 32],
        cpu_millis: cpu,
        memory_mib: mem,
        deadline_unix_ms: now_unix_ms() + 120_000,
        flags: CreateFlags::new(CreateMode::Create, tier, PreemptionOutcome::Move, false),
        policy_id: 1,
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

#[allow(clippy::too_many_arguments)]
fn make_worker_row(
    worker_id: u64,
    shape_class: u32,
    region_id: u16,
    az_id: u32,
    vpc_id: u32,
    reclaimable: bool,
    free_cpu: u32,
    free_mem: u32,
) -> WorkerRow {
    WorkerRow {
        worker_id,
        lease_term: 1,
        last_telemetry_ms: 100,
        shape_class,
        az_id,
        vpc_id,
        reclaim_notice_ms: if reclaimable { 120_000 } else { 0 },
        free_cpu_millis: free_cpu,
        free_memory_mib: free_mem,
        total_cpu_millis: 4000,
        total_memory_mib: 8192,
        active_jobs: 0,
        region_id,
        reclaimable: u8::from(reclaimable),
        draining: 0,
    }
}

fn send_frame(stream: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    stream
        .write_all(&msg.encode_frame(corr).expect("encode frame"))
        .expect("write frame");
}

fn read_frame(stream: &mut TcpStream) -> WorkerMessage {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read hdr");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode hdr");
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload).expect("read payload");
    full.extend_from_slice(&payload);
    WorkerMessage::decode_frame(&full)
        .expect("decode WorkerMessage")
        .1
}

fn join_mock_worker(
    sched_addr: SocketAddr,
    identity: &str,
    reclaimable: bool,
    total_cpu: u32,
    total_mem: u32,
) -> (TcpStream, JoinResponse) {
    let mut stream = TcpStream::connect(sched_addr).expect("connect scheduler");
    let _ = stream.set_nodelay(true);
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    send_frame(
        &mut stream,
        &WorkerMessage::JoinRequest(JoinRequest {
            min_protocol_version: rvisor_protocol::MIN_SUPPORTED_PROTOCOL_VERSION,
            max_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
            identity: identity.into(),
            listen_addr: "127.0.0.1:0".into(),
            tunnel_addr: String::new(),
            probe: HostProbe {
                arch: HostArch::X86_64,
                cpu_feature_fingerprint: [0x11; 32],
                total_memory_mib: total_mem,
                total_cpu_millis: total_cpu,
                has_kvm: true,
                vivid: false,
                vivid_partial_restore: false,
                reclaimable,
                reclaim_notice_ms: if reclaimable { 60_000 } else { 0 },
                gpu_count: 0,
                kernel_major: 6,
                kernel_minor: 18,
                page_size_bytes: 4096,
                user_va_bits: 47,
                warden_build_digest: [0x22; 32],
                gpu_classes: Vec::new(),
            },
        }),
        1,
    );
    match read_frame(&mut stream) {
        WorkerMessage::JoinResponse(resp) => (stream, resp),
        other => panic!("expected JoinResponse, got {other:?}"),
    }
}

fn wait_for_workers(sched: &SchedulerServer, expected: usize) {
    let dl = Instant::now() + Duration::from_secs(2);
    while Instant::now() < dl {
        if sched.worker_count() == expected {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(sched.worker_count(), expected);
}

#[test]
fn c3_all_builtin_stages_and_mixed_tier_isolation() {
    // Verify Repo Rule 6 generated stage table ordering & uniqueness.
    let names: Vec<&str> = BUILTIN_STAGES.iter().map(|s| s.name).collect();
    assert_eq!(
        names,
        vec![
            "page_size",
            "va_width",
            "draining",
            "shape_class",
            "job_tier",
            "capacity",
            "vivid",
            "gpu",
        ]
    );

    let now = Instant::now();
    let valid_exp = now + Duration::from_secs(60);
    let mut table = WorkerTable::with_capacity(8);

    // 1. Fails page_size (16 KiB)
    let mut bad_page = WorkerHostMeta::compliant(HostArch::Arm64, valid_exp);
    bad_page.page_size_bytes = 16_384;
    table.upsert(
        make_worker_row(1, 2, 1, 10, 100, false, 4000, 8192),
        bad_page,
    );

    // 2. Fails va_width (arm64 39-bit)
    let mut bad_va = WorkerHostMeta::compliant(HostArch::Arm64, valid_exp);
    bad_va.user_va_bits = 39;
    table.upsert(make_worker_row(2, 2, 1, 10, 100, false, 4000, 8192), bad_va);

    // 3. Fails draining
    let mut draining_row = make_worker_row(3, 2, 1, 10, 100, false, 4000, 8192);
    draining_row.draining = 1;
    table.upsert(
        draining_row,
        WorkerHostMeta::compliant(HostArch::X86_64, valid_exp),
    );

    // 4. Fails shape_class (worker has shape 9, request asks for shape 2)
    table.upsert(
        make_worker_row(4, 9, 1, 10, 100, false, 4000, 8192),
        WorkerHostMeta::compliant(HostArch::X86_64, valid_exp),
    );

    // 5. Reclaimable (rejected for OnDemand, eligible & preferred for Spot)
    table.upsert(
        make_worker_row(5, 2, 1, 10, 100, true, 4000, 8192),
        WorkerHostMeta::compliant(HostArch::X86_64, valid_exp),
    );

    // 6. Insufficient capacity after unreflected reservation (free=1000, reserved=600 -> eff=400 < 500)
    table.upsert(
        make_worker_row(6, 2, 1, 10, 100, false, 1000, 8192),
        WorkerHostMeta::compliant(HostArch::X86_64, valid_exp),
    );

    // 7. Only fully eligible non-reclaimable worker for shape_class 2
    table.upsert(
        make_worker_row(7, 2, 1, 10, 100, false, 2000, 4096),
        WorkerHostMeta::compliant(HostArch::X86_64, valid_exp),
    );
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();

    let mut reservations = ReservationTracker::new(0);
    reservations.record(6, JobId::new(0, 99), 600, 512);

    let host = PluginHost::with_builtin_spread(PluginHostConfig::default()).expect("init host");

    // Mixed batch: OnDemand (shape 2) + Spot (shape 2) + wildcard shape_class=0 OnDemand!
    let reqs = vec![
        BatchPlacementRequest::new(
            JobId::new(0, 1),
            make_request(1, JobTier::OnDemand, 500, 512, 2),
        ),
        BatchPlacementRequest::new(
            JobId::new(0, 2),
            make_request(2, JobTier::Spot, 500, 512, 2),
        ),
        BatchPlacementRequest::new(
            JobId::new(0, 3),
            make_request(3, JobTier::OnDemand, 500, 512, 0),
        )
        .with_excluded(vec![7]),
    ];

    let res = host.place_batch(&table, &reservations, &reqs, 0, now);
    assert_eq!(
        res.decisions[0].worker_id,
        Some(7),
        "OnDemand shape 2 must pick worker 7"
    );
    assert_eq!(
        res.decisions[1].worker_id,
        Some(5),
        "Spot shape 2 must prefer reclaimable worker 5"
    );
    assert_eq!(
        res.decisions[2].worker_id,
        Some(4),
        "Wildcard shape_class=0 OnDemand with worker 7 excluded must match shape-9 steady worker 4"
    );
    assert_eq!(res.trace.fallback_count, 0);

    // When worker 7 is excluded for OnDemand shape 2, NO worker is eligible -> trace must break
    // down EVERY built-in stage rejection accurately!
    let unplaceable = vec![
        BatchPlacementRequest::new(
            JobId::new(0, 10),
            make_request(10, JobTier::OnDemand, 500, 512, 2),
        )
        .with_excluded(vec![7]),
    ];
    let res2 = host.place_batch(&table, &reservations, &unplaceable, 0, now);
    assert_eq!(res2.decisions[0].worker_id, None);
    let rej = res2.trace.requests[0].stage_rejections;
    assert_eq!(rej.page_size, 1);
    assert_eq!(rej.va_width, 1);
    assert_eq!(rej.draining, 1);
    assert_eq!(rej.shape_class, 1);
    assert_eq!(rej.job_tier, 1);
    assert_eq!(rej.capacity, 1);
    assert_eq!(rej.excluded, 1);
}

#[test]
fn c3_out_of_order_telemetry_watermarks_end_to_end() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    // Join one worker with 4000 mCPU, 8192 MiB.
    let (mut w_stream, w_join) =
        join_mock_worker(sched.local_addr(), "wm-worker", false, 4000, 8192);
    wait_for_workers(&sched, 1);

    let now = now_unix_ms();
    // Place Job 1 (1500 mCPU) and Job 2 (1500 mCPU) -> 3000 reserved, 1000 effective free.
    let mut r1 = make_request(1, JobTier::OnDemand, 1500, 2048, 1);
    r1.request_id = [0x11; 16];
    let mut r2 = make_request(2, JobTier::OnDemand, 1500, 2048, 1);
    r2.request_id = [0x22; 16];
    shared_log.append_create(None, r1, now).expect("create 1");
    shared_log.append_create(None, r2, now).expect("create 2");

    let mut spawned = 0usize;
    while spawned < 2 {
        match read_frame(&mut w_stream) {
            WorkerMessage::SpawnBatch(b) => {
                for item in b.items {
                    send_frame(
                        &mut w_stream,
                        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                            request_id: item.request_id,
                            job_id: item.job_id,
                            attempt: item.attempt,
                            decision: AdmitDecision::Admitted,
                        }),
                        10 + spawned as u64,
                    );
                    spawned += 1;
                }
            }
            other => panic!("expected SpawnBatch, got {other:?}"),
        }
    }
    assert_eq!(sched.workers()[0].free_cpu_millis, 1000);
    assert_eq!(sched.workers()[0].active_jobs, 2);

    // Exercise live metadata update on SchedulerServer's columnar WorkerTable.
    assert!(sched.set_worker_metadata(
        w_join.worker_id,
        1,
        WorkerLocality {
            region_id: 1,
            az_id: 10,
            vpc_id: 100,
        },
    ));
    let rows = sched.worker_table_rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].vpc_id, 100);
    assert_eq!(rows[0].az_id, 10);
    assert_eq!(rows[0].region_id, 1);

    // Submit Job 3 requesting 1500 mCPU -> must stay pending (only 1000 effective free).
    let mut r3 = make_request(3, JobTier::OnDemand, 1500, 2048, 1);
    r3.request_id = [0x33; 16];
    let j3 = shared_log
        .append_create(None, r3, now)
        .expect("create 3")
        .job_id;
    thread::sleep(Duration::from_millis(60));
    assert!(
        shared_log.placement(j3).is_none(),
        "Job 3 must not over-place"
    );

    // 1. Stale telemetry sampled BEFORE Job 1 & Job 2 (watermark = 0, free_cpu = 4000):
    //    MUST NOT drop reservations! Effective free remains 4000 - 3000 = 1000 mCPU.
    let out0 = sched.apply_telemetry(WorkerTelemetryBatch {
        worker_id: w_join.worker_id,
        lease_term: w_join.lease_term,
        telemetry_seq: 1,
        observed_at_ms: 1000,
        free_cpu_millis: 4000,
        free_memory_mib: 8192,
        active_jobs: 0,
        draining: false,
        reclaim_notice_ms: 0,
        shard_watermarks: vec![ShardWatermark {
            shard_id: 0,
            last_applied_sequence: 0,
        }],
    });
    assert_eq!(
        out0,
        TelemetryReconcileOutcome::Applied {
            dropped_reservations: 0,
            remaining_reservations: 2,
            effective_watermark: 0,
        }
    );
    assert_eq!(sched.workers()[0].free_cpu_millis, 1000);
    assert!(shared_log.placement(j3).is_none());

    // 2. Telemetry batch #3 reflects Job 1 only (watermark = 1, free_cpu = 2500):
    //    Drops Job 1 reservation, KEEPS Job 2 reservation -> effective free = 2500 - 1500 = 1000!
    let out1 = sched.apply_telemetry(WorkerTelemetryBatch {
        worker_id: w_join.worker_id,
        lease_term: w_join.lease_term,
        telemetry_seq: 3,
        observed_at_ms: 2000,
        free_cpu_millis: 2500,
        free_memory_mib: 6144,
        active_jobs: 1,
        draining: false,
        reclaim_notice_ms: 0,
        shard_watermarks: vec![ShardWatermark {
            shard_id: 0,
            last_applied_sequence: 1,
        }],
    });
    assert_eq!(
        out1,
        TelemetryReconcileOutcome::Applied {
            dropped_reservations: 1,
            remaining_reservations: 1,
            effective_watermark: 1,
        }
    );
    assert_eq!(sched.workers()[0].free_cpu_millis, 1000);
    assert!(shared_log.placement(j3).is_none());

    // 3. Out-of-order delayed telemetry #2 arrives late -> IGNORED (no regression!).
    let out_stale_seq = sched.apply_telemetry(WorkerTelemetryBatch {
        worker_id: w_join.worker_id,
        lease_term: w_join.lease_term,
        telemetry_seq: 2,
        observed_at_ms: 1500,
        free_cpu_millis: 4000,
        free_memory_mib: 8192,
        active_jobs: 0,
        draining: false,
        reclaim_notice_ms: 0,
        shard_watermarks: vec![ShardWatermark {
            shard_id: 0,
            last_applied_sequence: 0,
        }],
    });
    assert_eq!(
        out_stale_seq,
        TelemetryReconcileOutcome::IgnoredStaleTelemetrySeq
    );
    assert_eq!(sched.workers()[0].free_cpu_millis, 1000);

    // 4. Stale lease term batch -> IGNORED.
    let out_stale_lease = sched.apply_telemetry(WorkerTelemetryBatch {
        worker_id: w_join.worker_id,
        lease_term: LeaseTerm(w_join.lease_term.0.saturating_sub(1)),
        telemetry_seq: 99,
        observed_at_ms: 9999,
        free_cpu_millis: 4000,
        free_memory_mib: 8192,
        active_jobs: 0,
        draining: false,
        reclaim_notice_ms: 0,
        shard_watermarks: vec![ShardWatermark {
            shard_id: 0,
            last_applied_sequence: 99,
        }],
    });
    assert_eq!(
        out_stale_lease,
        TelemetryReconcileOutcome::IgnoredStaleLease
    );

    // 5. Fresh telemetry #4 reflects seq <= 2 AND Job 1 freed capacity (free_cpu = 2500):
    //    Drops Job 2 reservation -> effective free = 2500 mCPU -> Job 3 places immediately!
    let out2 = sched.apply_telemetry(WorkerTelemetryBatch {
        worker_id: w_join.worker_id,
        lease_term: w_join.lease_term,
        telemetry_seq: 4,
        observed_at_ms: 3000,
        free_cpu_millis: 2500,
        free_memory_mib: 6144,
        active_jobs: 1,
        draining: false,
        reclaim_notice_ms: 0,
        shard_watermarks: vec![ShardWatermark {
            shard_id: 0,
            last_applied_sequence: 2,
        }],
    });
    assert_eq!(
        out2,
        TelemetryReconcileOutcome::Applied {
            dropped_reservations: 1,
            remaining_reservations: 0,
            effective_watermark: 2,
        }
    );

    match read_frame(&mut w_stream) {
        WorkerMessage::SpawnBatch(b) => {
            assert_eq!(b.items.len(), 1);
            assert_eq!(b.items[0].job_id, j3);
        }
        other => panic!("expected Job 3 SpawnBatch after watermark freed headroom, got {other:?}"),
    }
}

#[test]
fn c3_sticky_restore_affinity_worker_vpc_az_region_and_seeded_ties() {
    let now = Instant::now();
    let exp = now + Duration::from_secs(60);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);

    let mut table = WorkerTable::with_capacity(5);
    // W1: (region=1, az=100, vpc=10) - remembered restore home
    table.upsert(make_worker_row(1, 1, 1, 100, 10, false, 4000, 8192), meta);
    // W2: (region=1, az=200, vpc=10) - cross-AZ, same VPC (must outrank same-AZ different-VPC!)
    table.upsert(make_worker_row(2, 1, 1, 200, 10, false, 4000, 8192), meta);
    // W3: (region=1, az=100, vpc=20) - same AZ, different VPC
    table.upsert(make_worker_row(3, 1, 1, 100, 20, false, 4000, 8192), meta);
    // W4: (region=1, az=200, vpc=30) - same region, different AZ
    table.upsert(make_worker_row(4, 1, 1, 200, 30, false, 4000, 8192), meta);
    // W5: (region=2, az=300, vpc=40) - other region
    table.upsert(make_worker_row(5, 1, 2, 300, 40, false, 4000, 8192), meta);
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();

    let reservations = ReservationTracker::new(0);
    let host = PluginHost::with_builtin_spread(PluginHostConfig::default()).expect("host");

    let mut restore_req = make_request(1, JobTier::OnDemand, 500, 512, 1);
    restore_req.flags = CreateFlags::new(
        CreateMode::Resume,
        JobTier::OnDemand,
        PreemptionOutcome::Move,
        false,
    );
    restore_req.job_id = JobId::new(0, 77);
    // Only specify remembered worker_id = 1; scheduler must infer (vpc=10, az=100, region=1)
    // even after W1 disconnects!
    restore_req.affinity_hint = AffinityHint {
        worker_id: 1,
        az_id: 0,
        region_id: 0,
        flags: 0,
    };

    // 1. W1 online -> lands on W1 (Worker affinity)
    let r1 = host.place_batch(
        &table,
        &reservations,
        &[BatchPlacementRequest::new(JobId::new(0, 77), restore_req)],
        0,
        now,
    );
    assert_eq!(r1.decisions[0].worker_id, Some(1));
    assert_eq!(r1.decisions[0].affinity_tier, AffinityTier::Worker);

    // 2. W1 removed/offline (locality still remembered!) -> falls back to W2 (VPC affinity)
    table.remove(1);
    table.sync_soa_bytes();
    let r2 = host.place_batch(
        &table,
        &reservations,
        &[BatchPlacementRequest::new(JobId::new(0, 77), restore_req)],
        0,
        now,
    );
    assert_eq!(r2.decisions[0].worker_id, Some(2));
    assert_eq!(r2.decisions[0].affinity_tier, AffinityTier::Vpc);

    // 3. W2 draining -> falls back to W3 (AZ affinity)
    table.set_draining(2, true);
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();
    let r3 = host.place_batch(
        &table,
        &reservations,
        &[BatchPlacementRequest::new(JobId::new(0, 77), restore_req)],
        0,
        now,
    );
    assert_eq!(r3.decisions[0].worker_id, Some(3));
    assert_eq!(r3.decisions[0].affinity_tier, AffinityTier::Az);

    // 4. W3 excluded -> falls back to W4 (Region affinity)
    let r4 = host.place_batch(
        &table,
        &reservations,
        &[BatchPlacementRequest::new(JobId::new(0, 77), restore_req).with_excluded(vec![3])],
        0,
        now,
    );
    assert_eq!(r4.decisions[0].worker_id, Some(4));
    assert_eq!(r4.decisions[0].affinity_tier, AffinityTier::Region);

    // 5. W4 also draining: unpinned falls back to W5 (Region 2), pinned returns None!
    table.set_draining(4, true);
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();
    let r5 = host.place_batch(
        &table,
        &reservations,
        &[BatchPlacementRequest::new(JobId::new(0, 77), restore_req).with_excluded(vec![3])],
        0,
        now,
    );
    assert_eq!(r5.decisions[0].worker_id, Some(5));
    assert_eq!(r5.decisions[0].affinity_tier, AffinityTier::None);

    let mut pinned_req = restore_req;
    pinned_req.flags = CreateFlags::new(
        CreateMode::Resume,
        JobTier::OnDemand,
        PreemptionOutcome::Move,
        true,
    );
    pinned_req.affinity_hint.region_id = 1;
    let r6 = host.place_batch(
        &table,
        &reservations,
        &[BatchPlacementRequest::new(JobId::new(0, 77), pinned_req).with_excluded(vec![3])],
        0,
        now,
    );
    assert_eq!(r6.decisions[0].worker_id, None);
    assert_eq!(r6.trace.requests[0].stage_rejections.region_pinned, 1);

    // 6. Seeded deterministic tie-breaking across identical workers distributes across seeds.
    let mut tie_table = WorkerTable::with_capacity(8);
    for wid in 1..=8u64 {
        tie_table.upsert(make_worker_row(wid, 1, 1, 10, 100, false, 4000, 8192), meta);
    }
    tie_table.sync_soa_bytes();
    let req = vec![BatchPlacementRequest::new(
        JobId::new(0, 1),
        make_request(1, JobTier::OnDemand, 500, 512, 1),
    )];
    let mut distinct_choices = std::collections::HashSet::new();
    for seed in 1..=32u64 {
        let a = host.place_batch(&tie_table, &reservations, &req, seed, now);
        let b = host.place_batch(&tie_table, &reservations, &req, seed, now);
        assert_eq!(
            a.decisions[0].worker_id, b.decisions[0].worker_id,
            "same seed must be 100% deterministic"
        );
        distinct_choices.insert(a.decisions[0].worker_id.unwrap());
    }
    assert!(
        distinct_choices.len() >= 4,
        "different seeds should spread ties across workers, got only {distinct_choices:?}"
    );
}

#[test]
fn c4_live_atomic_swap_pack_spread_on_server_and_concurrent_threads() {
    // Part A: Live SchedulerServer swap (`spread` -> `pack` -> `spread`) with zero downtime.
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut w1, w1_join) = join_mock_worker(sched.local_addr(), "swap-w1", false, 4000, 8192);
    let (mut w2, w2_join) = join_mock_worker(sched.local_addr(), "swap-w2", false, 4000, 8192);
    wait_for_workers(&sched, 2);
    assert!(w1_join.worker_id < w2_join.worker_id);

    let now = now_unix_ms();
    // Default plugin is `spread`. Job 1 lands on W1 (lowest worker_id tie-break).
    let mut req1 = make_request(1, JobTier::OnDemand, 1000, 1024, 1);
    req1.request_id = [0xA1; 16];
    let j1 = shared_log.append_create(None, req1, now).unwrap().job_id;
    let item1 = match read_frame(&mut w1) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("expected job 1 on W1, got {other:?}"),
    };
    assert_eq!(item1.job_id, j1);

    // Swap live to `pack`: Job 2 must pack onto partially loaded W1 (3000/4000 free) instead of empty W2!
    let v_pack = sched.swap_builtin_pack().expect("swap to pack");
    assert_eq!(sched.active_plugin_info(), Some(("pack".into(), v_pack)));

    let mut req2 = make_request(2, JobTier::OnDemand, 1000, 1024, 1);
    req2.request_id = [0xA2; 16];
    let j2 = shared_log.append_create(None, req2, now).unwrap().job_id;
    let item2 = match read_frame(&mut w1) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("under pack policy, job 2 must pack onto W1, got {other:?}"),
    };
    assert_eq!(item2.job_id, j2);

    // Swap live back to `spread`: Job 3 must spread onto emptiest W2 (4000/4000 free)!
    let v_spread = sched.swap_builtin_spread().expect("swap back to spread");
    assert!(v_spread > v_pack);
    assert_eq!(
        sched.active_plugin_info(),
        Some(("spread".into(), v_spread))
    );

    let mut req3 = make_request(3, JobTier::OnDemand, 1000, 1024, 1);
    req3.request_id = [0xA3; 16];
    let j3 = shared_log.append_create(None, req3, now).unwrap().job_id;
    let item3 = match read_frame(&mut w2) {
        WorkerMessage::SpawnBatch(b) => b.items[0],
        other => panic!("under spread policy, job 3 must spread onto W2, got {other:?}"),
    };
    assert_eq!(item3.job_id, j3);

    // Part B: Concurrent multi-threaded placement + rapid atomic swaps with zero dropped requests.
    let host = Arc::new(PluginHost::with_builtin_spread(PluginHostConfig::default()).unwrap());
    let now_inst = Instant::now();
    let exp = now_inst + Duration::from_secs(60);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);
    let mut table = WorkerTable::with_capacity(4);
    table.upsert(make_worker_row(1, 1, 1, 1, 1, false, 2000, 4096), meta);
    table.upsert(make_worker_row(2, 1, 1, 1, 1, false, 4000, 8192), meta);
    table.sync_soa_bytes();
    let table = Arc::new(table);
    let reservations = Arc::new(ReservationTracker::new(0));
    let barrier = Arc::new(Barrier::new(5));

    let mut threads = Vec::new();
    for tid in 0..4u64 {
        let h = Arc::clone(&host);
        let t = Arc::clone(&table);
        let r = Arc::clone(&reservations);
        let b = Arc::clone(&barrier);
        threads.push(thread::spawn(move || {
            let reqs = vec![BatchPlacementRequest::new(
                JobId::new(0, tid + 1),
                make_request(tid + 1, JobTier::OnDemand, 500, 512, 1),
            )];
            b.wait();
            for _ in 0..50 {
                let out = h.place_batch(&t, &r, &reqs, 0, now_inst);
                assert!(
                    matches!(out.decisions[0].worker_id, Some(1 | 2)),
                    "zero dropped requests during concurrent live swap"
                );
                assert_eq!(out.trace.fallback_count, 0);
            }
        }));
    }

    let swapper_host = Arc::clone(&host);
    let swapper_barrier = Arc::clone(&barrier);
    let swapper = thread::spawn(move || {
        swapper_barrier.wait();
        for i in 0..20 {
            if i % 2 == 0 {
                swapper_host.swap_builtin_pack().unwrap();
            } else {
                swapper_host.swap_builtin_spread().unwrap();
            }
        }
    });

    for t in threads {
        t.join().unwrap();
    }
    swapper.join().unwrap();
    assert!(host.swap_count() >= 21);
}

#[test]
fn c4_shadow_mode_records_diffs_and_isolates_hostile_shadow_plugin() {
    let now = Instant::now();
    let exp = now + Duration::from_secs(60);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);

    let mut table = WorkerTable::with_capacity(2);
    // W1 partially loaded (2000 free), W2 completely empty (4000 free)
    let mut w1 = make_worker_row(1, 1, 1, 10, 100, false, 2000, 4096);
    w1.active_jobs = 2;
    let w2 = make_worker_row(2, 1, 1, 10, 100, false, 4000, 8192);
    table.upsert(w1, meta);
    table.upsert(w2, meta);
    table.sync_soa_bytes();

    let reservations = ReservationTracker::new(0);
    let host = PluginHost::with_builtin_spread(PluginHostConfig::default()).unwrap();
    host.set_shadow_plugin_bytes("pack-candidate", &build_pack_plugin_wasm())
        .unwrap();

    let reqs = vec![BatchPlacementRequest::new(
        JobId::new(0, 1),
        make_request(1, JobTier::OnDemand, 500, 512, 1),
    )];
    let live_res = host.place_batch(&table, &reservations, &reqs, 0, now);
    // Live is `spread` -> picks empty W2!
    assert_eq!(live_res.decisions[0].worker_id, Some(2));

    host.flush_shadow();
    let metrics = host.shadow_metrics();
    assert_eq!(metrics.batches_evaluated, 1);
    assert_eq!(metrics.total_requests, 1);
    assert_eq!(metrics.disagreed_requests, 1);
    assert_eq!(metrics.shadow_fallbacks, 0);

    let reports = host.take_shadow_reports();
    assert_eq!(reports.len(), 1);
    let rep = &reports[0];
    assert_eq!(rep.live_plugin_name, "spread");
    assert_eq!(rep.shadow_plugin_name, "pack-candidate");
    assert_eq!(rep.diffs.len(), 1);
    assert_eq!(rep.diffs[0].live_worker_id, Some(2));
    assert_eq!(rep.diffs[0].shadow_worker_id, Some(1));
    assert!(rep.shadow_fuel_consumed > 0);
    assert_eq!(rep.agreement_rate(), 0.0);

    // Hostile infinite-loop shadow plugin must trap cleanly without affecting live placements!
    host.set_fuel_budget(100_000);
    host.set_shadow_plugin_bytes("hostile-shadow", &build_infinite_loop_wasm())
        .unwrap();
    let live_res2 = host.place_batch(&table, &reservations, &reqs, 0, now);
    assert_eq!(live_res2.decisions[0].worker_id, Some(2));
    assert_eq!(live_res2.trace.fallback_count, 0);

    host.flush_shadow();
    let metrics2 = host.shadow_metrics();
    assert_eq!(metrics2.batches_evaluated, 2);
    assert_eq!(metrics2.shadow_fallbacks, 1);
    let reports2 = host.take_shadow_reports();
    assert_eq!(
        reports2[0].shadow_trace.batch_fallback_reason,
        FallbackReason::OutOfFuel
    );
}

#[test]
fn c4_deterministic_batch_recording_replay_and_trace_schema() {
    let now = Instant::now();
    let exp = now + Duration::from_secs(60);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);

    let mut table = WorkerTable::with_capacity(6);
    for wid in 1..=6u64 {
        let mut row = make_worker_row(
            wid,
            1,
            1,
            10 + (wid % 2) as u32,
            100 + (wid % 3) as u32,
            wid % 3 == 0,
            4000 - (wid as u32 * 400),
            8192 - (wid as u32 * 512),
        );
        row.active_jobs = wid as u32;
        table.upsert(row, meta);
    }
    table.sync_soa_bytes();

    let mut reservations = ReservationTracker::new(2);
    reservations.record(1, JobId::new(2, 50), 500, 512);

    let cfg = PluginHostConfig {
        recording_enabled: true,
        trace_enabled: true,
        ..Default::default()
    };
    let host = PluginHost::with_builtin_spread(cfg).unwrap();
    let reqs = vec![
        BatchPlacementRequest::new(
            JobId::new(2, 1),
            make_request(1, JobTier::OnDemand, 500, 512, 1),
        ),
        BatchPlacementRequest::new(
            JobId::new(2, 2),
            make_request(2, JobTier::Spot, 500, 512, 1),
        ),
        BatchPlacementRequest::new(
            JobId::new(2, 3),
            make_request(3, JobTier::OnDemand, 500, 512, 1),
        )
        .with_excluded(vec![1]),
    ];

    let live = host.place_batch(&table, &reservations, &reqs, 0x1234_5678, now);
    let recorded_list = host.take_recorded_batches();
    assert_eq!(recorded_list.len(), 1);

    // Binary serialize + deserialize RecordedBatch losslessly.
    let encoded = recorded_list[0].encode();
    let decoded = RecordedBatch::decode(&encoded).expect("decode RecordedBatch");
    assert_eq!(decoded, recorded_list[0]);

    // Replay offline with spread -> bit-for-bit identical to live!
    let replay_spread = replay_batch_with_plugin(
        &decoded,
        builtin_spread_plugin(),
        PluginHostConfig::default(),
    )
    .expect("replay spread");
    assert_eq!(replay_spread.decisions, live.decisions);

    // Compare spread vs pack offline on the exact same recorded batch!
    let cmp = compare_replay(
        &decoded,
        builtin_spread_plugin(),
        builtin_pack_plugin(),
        PluginHostConfig::default(),
    )
    .expect("compare replay");
    assert_eq!(cmp.total_requests, 3);
    assert!(
        cmp.disagreed_count >= 1,
        "pack and spread must differ on unevenly loaded fleet"
    );

    // Verify decision-trace binary + JSON schema serialization.
    let tr_bytes = live.trace.encode();
    let tr_decoded = BatchDecisionTrace::decode(&tr_bytes).expect("decode trace");
    assert_eq!(tr_decoded, live.trace);
    let json = live.trace.to_json();
    assert!(json.contains("\"schema_version\":2"));
    assert!(json.contains("\"plugin_name\":\"spread\""));
    assert!(json.contains("\"fuel_consumed\":"));
    assert!(json.contains("\"copy_latency_ns\":"));
    assert!(json.contains("\"plugin_latency_ns\":"));
    assert!(json.contains("\"validate_latency_ns\":"));
    assert!(json.contains("\"fallback_reason\":\"none\""));
}

#[test]
fn c4_hostile_plugins_cannot_overcommit_capacity_or_bypass_any_stage() {
    let now = Instant::now();
    let exp = now + Duration::from_secs(60);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);

    let mut table = WorkerTable::with_capacity(3);
    // W1 (idx 0): capacity for ONLY 1 job (1000 mCPU, 1024 MiB)
    table.upsert(make_worker_row(10, 1, 1, 1, 1, false, 1000, 1024), meta);
    // W2 (idx 1): capacity for 2 jobs (2000 mCPU, 2048 MiB)
    table.upsert(make_worker_row(20, 1, 1, 1, 1, false, 2000, 2048), meta);
    // W3 (idx 2): draining worker
    let mut w3 = make_worker_row(30, 1, 1, 1, 1, false, 4000, 8192);
    w3.draining = 1;
    table.upsert(w3, meta);
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();

    let reservations = ReservationTracker::new(0);
    let host = PluginHost::with_builtin_spread(PluginHostConfig {
        fuel_budget: DEFAULT_FUEL_BUDGET,
        ..Default::default()
    })
    .unwrap();

    // 1. Hostile plugin tries to cram ALL 4 requests onto W1 (idx 0, worker_id 10),
    //    which only has capacity for 1! Host MUST accept req 0 on W1, reject reqs 1..3
    //    with InsufficientCapacity, re-place reqs 1 & 2 onto W2, and leave req 3 Unplaced!
    host.swap_plugin_bytes("evil_overcommit", &build_hostile_bypass_wasm(0, 10))
        .unwrap();
    let reqs: Vec<BatchPlacementRequest> = (1..=4)
        .map(|i| {
            BatchPlacementRequest::new(
                JobId::new(0, i),
                make_request(i, JobTier::OnDemand, 1000, 1024, 1),
            )
        })
        .collect();
    let res = host.place_batch(&table, &reservations, &reqs, 0, now);
    assert_eq!(res.decisions[0].worker_id, Some(10));
    assert_eq!(res.decisions[0].fallback_reason, FallbackReason::None);
    assert_eq!(res.decisions[1].worker_id, Some(20));
    assert_eq!(
        res.decisions[1].fallback_reason,
        FallbackReason::HostValidationRejected(FilterReject::InsufficientCapacity)
    );
    assert_eq!(res.decisions[2].worker_id, Some(20));
    assert_eq!(
        res.decisions[2].fallback_reason,
        FallbackReason::HostValidationRejected(FilterReject::InsufficientCapacity)
    );
    assert_eq!(
        res.decisions[3].worker_id, None,
        "must never invent capacity"
    );
    assert_eq!(
        res.decisions[3].fallback_reason,
        FallbackReason::HostValidationRejected(FilterReject::InsufficientCapacity)
    );
    assert_eq!(res.trace.fallback_count, 3);

    // 2. Hostile plugin tries to place onto draining W3 (idx 2, worker_id 30) -> rejected!
    host.swap_plugin_bytes("evil_drain", &build_hostile_bypass_wasm(2, 30))
        .unwrap();
    let single = vec![BatchPlacementRequest::new(
        JobId::new(0, 99),
        make_request(99, JobTier::OnDemand, 500, 512, 1),
    )];
    let res_drain = host.place_batch(&table, &reservations, &single, 0, now);
    assert_eq!(
        res_drain.decisions[0].fallback_reason,
        FallbackReason::HostValidationRejected(FilterReject::Draining)
    );
    assert!(matches!(res_drain.decisions[0].worker_id, Some(10 | 20)));

    // 3. Hostile plugin returning bogus out-of-range worker_idx -> InvalidPluginOutput + fallback!
    host.swap_plugin_bytes("evil_oob", &build_hostile_bypass_wasm(999, 999))
        .unwrap();
    let res_oob = host.place_batch(&table, &reservations, &single, 0, now);
    assert_eq!(
        res_oob.decisions[0].fallback_reason,
        FallbackReason::InvalidPluginOutput
    );
    assert!(matches!(res_oob.decisions[0].worker_id, Some(10 | 20)));

    // 4. Infinite loop + OOM trap recovery: after trapping, swapping back to spread works cleanly!
    host.set_fuel_budget(200_000);
    host.swap_plugin_bytes("evil_loop", &build_infinite_loop_wasm())
        .unwrap();
    let res_loop = host.place_batch(&table, &reservations, &single, 0, now);
    assert_eq!(
        res_loop.decisions[0].fallback_reason,
        FallbackReason::OutOfFuel
    );
    assert!(res_loop.decisions[0].worker_id.is_some());

    host.swap_plugin_bytes("evil_oom", &build_oom_plugin_wasm())
        .unwrap();
    let res_oom = host.place_batch(&table, &reservations, &single, 0, now);
    assert_eq!(
        res_oom.decisions[0].fallback_reason,
        FallbackReason::MemoryLimitExceeded
    );
    assert!(res_oom.decisions[0].worker_id.is_some());

    host.set_fuel_budget(DEFAULT_FUEL_BUDGET);
    host.swap_plugin_bytes("spread-clean", &build_spread_plugin_wasm())
        .unwrap();
    let res_ok = host.place_batch(&table, &reservations, &single, 0, now);
    let native_ref = place_batch_native(
        &table,
        &reservations,
        &single,
        0,
        1,
        now,
        BuiltinPolicy::Spread,
        0,
        true,
        FallbackReason::None,
    );
    assert_eq!(
        res_ok.decisions[0].worker_id,
        native_ref.decisions[0].worker_id
    );
    assert_eq!(res_ok.decisions[0].fallback_reason, FallbackReason::None);
}

#[test]
fn c3_rule6_codegen_rejects_duplicate_stage_id_and_priority_at_compile_time() {
    struct TempDir(PathBuf);
    impl TempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    let compile_case = |prefix: &str, files: &[(&str, &str)]| {
        let tmp = TempDir::new(prefix);
        let stages_dir = tmp.0.join("stages");
        fs::create_dir_all(&stages_dir).unwrap();
        for &(name, body) in files {
            fs::write(stages_dir.join(name), body).unwrap();
        }
        let modules = stage_codegen::collect_stage_modules(&stages_dir);
        let generated = stage_codegen::generate_stages_code(&stages_dir, &modules);
        fs::write(tmp.0.join("stages_generated.rs"), generated).unwrap();

        let root_src = r#"#![forbid(unsafe_code)]
pub mod stages {
    pub struct StageContext;
    pub enum FilterReject {}
    #[derive(Copy, Clone)]
    pub struct StageSpec {
        pub id: u16,
        pub priority: u16,
        pub name: &'static str,
        pub check: fn(&StageContext) -> Result<(), FilterReject>,
    }
    include!("stages_generated.rs");
}
"#;
        let root_path = tmp.0.join("root.rs");
        let out_path = tmp.0.join("libtest_stages.rlib");
        fs::write(&root_path, root_src).unwrap();

        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        Command::new(rustc)
            .args(["--edition=2024", "--crate-type=lib"])
            .arg(&root_path)
            .arg("-o")
            .arg(&out_path)
            .output()
            .expect("invoke rustc")
    };

    // 1. Valid distinct IDs and priorities compile cleanly.
    let ok = compile_case(
        "rvisor-stages-ok",
        &[
            (
                "alpha.rs",
                "use crate::stages::{FilterReject, StageContext};\n\
                 pub const STAGE_ID: u16 = 1;\n\
                 pub const PRIORITY: u16 = 20;\n\
                 pub const STAGE_NAME: &str = \"alpha\";\n\
                 pub fn check(_: &StageContext) -> Result<(), FilterReject> { Ok(()) }\n",
            ),
            (
                "beta.rs",
                "use crate::stages::{FilterReject, StageContext};\n\
                 pub const STAGE_ID: u16 = 2;\n\
                 pub const PRIORITY: u16 = 10;\n\
                 pub const STAGE_NAME: &str = \"beta\";\n\
                 pub fn check(_: &StageContext) -> Result<(), FilterReject> { Ok(()) }\n",
            ),
        ],
    );
    assert!(
        ok.status.success(),
        "valid distinct stages must compile: {}",
        String::from_utf8_lossy(&ok.stderr)
    );

    // 2. Duplicate STAGE_ID must fail compilation!
    let dup_id = compile_case(
        "rvisor-stages-dup-id",
        &[
            (
                "alpha.rs",
                "use crate::stages::{FilterReject, StageContext};\n\
                 pub const STAGE_ID: u16 = 7;\n\
                 pub const PRIORITY: u16 = 10;\n\
                 pub const STAGE_NAME: &str = \"alpha\";\n\
                 pub fn check(_: &StageContext) -> Result<(), FilterReject> { Ok(()) }\n",
            ),
            (
                "beta.rs",
                "use crate::stages::{FilterReject, StageContext};\n\
                 pub const STAGE_ID: u16 = 7;\n\
                 pub const PRIORITY: u16 = 20;\n\
                 pub const STAGE_NAME: &str = \"beta\";\n\
                 pub fn check(_: &StageContext) -> Result<(), FilterReject> { Ok(()) }\n",
            ),
        ],
    );
    assert!(
        !dup_id.status.success(),
        "duplicate STAGE_ID must fail compile"
    );
    let stderr_id = String::from_utf8_lossy(&dup_id.stderr);
    assert!(
        stderr_id.contains("duplicate built-in stage STAGE_ID"),
        "expected duplicate STAGE_ID diagnostic, got:\n{stderr_id}"
    );

    // 3. Duplicate PRIORITY must fail compilation!
    let dup_prio = compile_case(
        "rvisor-stages-dup-prio",
        &[
            (
                "alpha.rs",
                "use crate::stages::{FilterReject, StageContext};\n\
                 pub const STAGE_ID: u16 = 1;\n\
                 pub const PRIORITY: u16 = 50;\n\
                 pub const STAGE_NAME: &str = \"alpha\";\n\
                 pub fn check(_: &StageContext) -> Result<(), FilterReject> { Ok(()) }\n",
            ),
            (
                "beta.rs",
                "use crate::stages::{FilterReject, StageContext};\n\
                 pub const STAGE_ID: u16 = 2;\n\
                 pub const PRIORITY: u16 = 50;\n\
                 pub const STAGE_NAME: &str = \"beta\";\n\
                 pub fn check(_: &StageContext) -> Result<(), FilterReject> { Ok(()) }\n",
            ),
        ],
    );
    assert!(
        !dup_prio.status.success(),
        "duplicate PRIORITY must fail compile"
    );
    let stderr_prio = String::from_utf8_lossy(&dup_prio.stderr);
    assert!(
        stderr_prio.contains("duplicate built-in stage PRIORITY"),
        "expected duplicate PRIORITY diagnostic, got:\n{stderr_prio}"
    );
}

#[test]
fn c3_worker_row_is_fixed_64_bytes() {
    let _: RequestId = [0u8; 16];
    assert_eq!(core::mem::size_of::<WorkerRow>(), 64);
    assert_eq!(core::mem::align_of::<WorkerRow>(), 8);
}

// =========================================================================
// Minimal pure-Rust Wasm binary builders for adversarial isolation tests
// =========================================================================

fn push_uleb(out: &mut Vec<u8>, mut val: u32) {
    loop {
        let mut byte = (val & 0x7F) as u8;
        val >>= 7;
        if val != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if val == 0 {
            break;
        }
    }
}

fn push_sleb(out: &mut Vec<u8>, mut val: i32) {
    loop {
        let mut byte = (val & 0x7F) as u8;
        val >>= 7;
        let done = (val == 0 && (byte & 0x40) == 0) || (val == -1 && (byte & 0x40) != 0);
        if !done {
            byte |= 0x80;
        }
        out.push(byte);
        if done {
            break;
        }
    }
}

fn push_wasm_sec(module: &mut Vec<u8>, id: u8, payload: &[u8]) {
    module.push(id);
    push_uleb(module, payload.len() as u32);
    module.extend_from_slice(payload);
}

fn push_wasm_name(out: &mut Vec<u8>, s: &str) {
    push_uleb(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

fn assemble_test_wasm(
    table_sec: Option<&[u8]>,
    mem_sec: &[u8],
    global_sec: Option<&[u8]>,
    local_groups: &[(u32, u8)],
    body: &[u8],
) -> Vec<u8> {
    let mut m = Vec::new();
    m.extend_from_slice(b"\0asm\x01\x00\x00\x00");
    // Type 0: (i32, i32, i32, i32, i64, i32, i32) -> (i32)
    push_wasm_sec(
        &mut m,
        1,
        &[
            1, 0x60, 7, 0x7F, 0x7F, 0x7F, 0x7F, 0x7E, 0x7F, 0x7F, 1, 0x7F,
        ],
    );
    // Func 0 -> type 0
    push_wasm_sec(&mut m, 3, &[1, 0]);
    if let Some(t) = table_sec {
        push_wasm_sec(&mut m, 4, t);
    }
    push_wasm_sec(&mut m, 5, mem_sec);
    if let Some(g) = global_sec {
        push_wasm_sec(&mut m, 6, g);
    }
    let mut exp = Vec::new();
    push_uleb(&mut exp, 2);
    push_wasm_name(&mut exp, "memory");
    exp.push(0x02);
    push_uleb(&mut exp, 0);
    push_wasm_name(&mut exp, "place");
    exp.push(0x00);
    push_uleb(&mut exp, 0);
    push_wasm_sec(&mut m, 7, &exp);

    let mut fn_body = Vec::new();
    push_uleb(&mut fn_body, local_groups.len() as u32);
    for &(cnt, ty) in local_groups {
        push_uleb(&mut fn_body, cnt);
        fn_body.push(ty);
    }
    fn_body.extend_from_slice(body);
    fn_body.push(0x0B);
    let mut code = Vec::new();
    push_uleb(&mut code, 1);
    push_uleb(&mut code, fn_body.len() as u32);
    code.extend_from_slice(&fn_body);
    push_wasm_sec(&mut m, 10, &code);
    m
}

/// Adversarial module declaring TWO linear memories (testing `wasm_multi_memory(false)` and
/// `ResourceLimiter::memories()` forwarding).
fn build_multi_memory_wasm() -> Vec<u8> {
    // 2 memories: mem0 (min=1), mem1 (min=1)
    let mem_sec = [2, 0x00, 1, 0x00, 1];
    assemble_test_wasm(None, &mem_sec, None, &[], &[0x41, 0x00])
}

/// Adversarial module declaring an oversized table (`initial_elems > 1024`).
fn build_oversized_table_init_wasm(initial_elems: u32) -> Vec<u8> {
    let mut table_sec = vec![1, 0x70, 0x00]; // 1 funcref table, min only
    push_uleb(&mut table_sec, initial_elems);
    let mem_sec = [1, 0x00, 2];
    assemble_test_wasm(Some(&table_sec), &mem_sec, None, &[], &[0x41, 0x00])
}

/// Adversarial module with a small initial table (1 elem) that attempts `table.grow(delta)`
/// at runtime and returns `Ok(0)` without trapping!
fn build_table_grow_oom_wasm(delta_elems: i32) -> Vec<u8> {
    let table_sec = [1, 0x70, 0x00, 1]; // 1 funcref table, min=1
    let mem_sec = [1, 0x00, 2];
    let mut body = Vec::new();
    body.extend_from_slice(&[0xD0, 0x70]); // ref.null funcref
    body.push(0x41); // i32.const delta_elems
    push_sleb(&mut body, delta_elems);
    body.extend_from_slice(&[0xFC, 0x0F, 0x00]); // table.grow 0
    body.push(0x1A); // drop
    body.extend_from_slice(&[0x41, 0x00]); // i32.const 0 (returns Ok(0) without trapping)
    assemble_test_wasm(Some(&table_sec), &mem_sec, None, &[], &body)
}

/// Emit instructions that write `out[0] = { worker_idx: local wi, status: 1, worker_id: wid[wi] }`
/// and return `1`. Assumes `local 5` is `$out`, `local 7` holds `wi`, `local 8` is i32 scratch,
/// and `local 9` is i64 scratch.
fn emit_write_out0_from_local_wi(body: &mut Vec<u8>) {
    // local 7 = local 7 % worker_count (at PlaceHeader + 4 = 0x1004)
    body.extend_from_slice(&[0x20, 7]); // local.get 7
    body.push(0x41);
    push_sleb(body, 0x1004);
    body.extend_from_slice(&[0x28, 2, 0]); // i32.load align=2 offset=0
    body.push(0x70); // i32.rem_u
    body.extend_from_slice(&[0x21, 7]); // local.set 7

    // local 9 (i64) = i64.load(col_wid + wi * 8), where col_wid is at PlaceHeader + 72 = 0x1048
    body.push(0x41);
    push_sleb(body, 0x1048);
    body.extend_from_slice(&[0x28, 2, 0]); // col_wid
    body.extend_from_slice(&[0x20, 7]); // wi
    body.extend_from_slice(&[0x41, 3, 0x74, 0x6A]); // << 3, i32.add
    body.extend_from_slice(&[0x29, 3, 0]); // i64.load align=3 offset=0
    body.extend_from_slice(&[0x21, 9]); // local.set 9

    // out[0].worker_idx = wi
    body.extend_from_slice(&[0x20, 5, 0x20, 7, 0x36, 2, 0]);
    // out[0].status = 1
    body.extend_from_slice(&[0x20, 5, 0x41, 1, 0x36, 2, 4]);
    // out[0].worker_id = wid
    body.extend_from_slice(&[0x20, 5, 0x20, 9, 0x37, 3, 8]);
    // return 1
    body.extend_from_slice(&[0x41, 1]);
}

/// Stateful module storing counters in `mem[0]` (`0..PLACE_HEADER_OFFSET`) and in tail memory
/// (`tail_offset` beyond `layout.end_off`). If either region leaks across calls, `wi` increments.
fn build_stateful_memory_poison_wasm(tail_offset: i32) -> Vec<u8> {
    let mem_sec = [1, 0x00, 2]; // 2 pages = 128 KiB
    let mut body = Vec::new();

    // local 7 = i32.load(0); i32.store(0, local 7 + 1)
    body.extend_from_slice(&[0x41, 0, 0x28, 2, 0, 0x21, 7]);
    body.extend_from_slice(&[0x41, 0, 0x20, 7, 0x41, 1, 0x6A, 0x36, 2, 0]);

    // local 8 = i32.load(tail_offset); i32.store(tail_offset, local 8 + 1)
    body.push(0x41);
    push_sleb(&mut body, tail_offset);
    body.extend_from_slice(&[0x28, 2, 0, 0x21, 8]);
    body.push(0x41);
    push_sleb(&mut body, tail_offset);
    body.extend_from_slice(&[0x20, 8, 0x41, 1, 0x6A, 0x36, 2, 0]);

    // local 7 = local 7 + local 8
    body.extend_from_slice(&[0x20, 7, 0x20, 8, 0x6A, 0x21, 7]);
    emit_write_out0_from_local_wi(&mut body);

    assemble_test_wasm(None, &mem_sec, None, &[(2, 0x7F), (1, 0x7E)], &body)
}

/// Stateful module storing a counter in `(global (mut i32) (i32.const 0))`.
fn build_stateful_mutable_global_wasm() -> Vec<u8> {
    let mem_sec = [1, 0x00, 2];
    // Global section: 1 global, i32 (0x7F), mut (0x01), i32.const 0 (0x41 0x00), end (0x0B)
    let global_sec = [1, 0x7F, 0x01, 0x41, 0x00, 0x0B];
    let mut body = Vec::new();
    // local 7 = global.get 0; global.set 0 (local 7 + 1)
    body.extend_from_slice(&[0x23, 0, 0x21, 7]);
    body.extend_from_slice(&[0x20, 7, 0x41, 1, 0x6A, 0x24, 0]);
    emit_write_out0_from_local_wi(&mut body);

    assemble_test_wasm(
        None,
        &mem_sec,
        Some(&global_sec),
        &[(2, 0x7F), (1, 0x7E)],
        &body,
    )
}

#[test]
fn c4_multi_memory_table_limits_and_fail_closed_fuel() {
    let now = Instant::now();
    let exp = now + Duration::from_secs(60);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);

    let mut table = WorkerTable::with_capacity(2);
    table.upsert(make_worker_row(1, 1, 1, 10, 100, false, 4000, 8192), meta);
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();
    let reservations = ReservationTracker::new(0);
    let reqs = vec![BatchPlacementRequest::new(
        JobId::new(0, 1),
        make_request(1, JobTier::OnDemand, 500, 512, 1),
    )];

    // 1. Multi-memory Wasm module rejected at compile time by `wasm_multi_memory(false)`.
    let multi_mem = build_multi_memory_wasm();
    assert!(
        matches!(
            CompiledPlugin::compile("multi_mem", &multi_mem),
            Err(PluginError::CompileFailed(_))
        ),
        "shared engine must reject multi-memory modules"
    );

    // 2. Even on a custom engine with `wasm_multi_memory(true)`, forwarded
    //    `ResourceLimiter::memories()` (limit=1) rejects multi-memory instantiation!
    {
        let mut cfg = wasmtime::Config::new();
        cfg.consume_fuel(true);
        cfg.wasm_multi_memory(true);
        let engine = wasmtime::Engine::new(&cfg).expect("custom engine");
        let compiled = CompiledPlugin::compile_on_engine(engine, "multi_mem_custom", 1, &multi_mem)
            .expect("compiles on multi-memory engine");
        assert!(
            matches!(
                PluginInstance::instantiate(compiled, MAX_PLUGIN_MEMORY_BYTES, false),
                Err(PluginError::InstantiateFailed(_))
            ),
            "forwarded ResourceLimiter::memories() must reject 2-memory module"
        );
    }

    // 3. Oversized initial table (> 1024 elements) rejected at instantiation by `.table_elements(1024)`.
    let big_table = build_oversized_table_init_wasm(2048);
    let big_compiled = CompiledPlugin::compile("big_table", &big_table).expect("valid wasm");
    assert!(
        matches!(
            PluginInstance::instantiate(big_compiled, MAX_PLUGIN_MEMORY_BYTES, false),
            Err(PluginError::InstantiateFailed(_))
        ),
        "oversized table must fail instantiation under StoreLimits table_elements(1024)"
    );

    // 4. Runtime `table.grow(2048)` that returns `Ok(0)` without trapping is STILL caught via
    //    `table_growing` setting `memory_limit_denied = true` and falls back cleanly!
    let grow_table = build_table_grow_oom_wasm(2048);
    let host = PluginHost::with_compiled(
        PluginHostConfig::default(),
        CompiledPlugin::compile("table_grow_oom", &grow_table).expect("compile table_grow"),
    )
    .expect("instantiate small initial table");
    let res = host.place_batch(&table, &reservations, &reqs, 0, now);
    assert_eq!(
        res.trace.batch_fallback_reason,
        FallbackReason::MemoryLimitExceeded
    );
    assert_eq!(res.decisions[0].worker_id, Some(1));

    // 5. Fail-closed fuel metering: engine with `consume_fuel(false)` must fail instantiation!
    {
        let mut cfg = wasmtime::Config::new();
        cfg.consume_fuel(false);
        let no_fuel_engine = wasmtime::Engine::new(&cfg).expect("no-fuel engine");
        let compiled = CompiledPlugin::compile_on_engine(
            no_fuel_engine,
            "pack_no_fuel",
            1,
            &build_pack_plugin_wasm(),
        )
        .expect("compile");
        assert!(
            matches!(
                PluginInstance::instantiate(compiled, MAX_PLUGIN_MEMORY_BYTES, false),
                Err(PluginError::EngineInit(_))
            ),
            "PluginInstance::instantiate must fail closed when engine lacks fuel metering"
        );
    }
}

#[test]
fn c4_pure_function_isolation_blocks_cross_call_memory_and_global_poisoning() {
    let now = Instant::now();
    let exp = now + Duration::from_secs(60);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);

    let mut table = WorkerTable::with_capacity(3);
    table.upsert(make_worker_row(10, 1, 1, 10, 100, false, 4000, 8192), meta);
    table.upsert(make_worker_row(20, 1, 1, 10, 100, false, 4000, 8192), meta);
    table.upsert(make_worker_row(30, 1, 1, 10, 100, false, 4000, 8192), meta);
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();
    let reservations = ReservationTracker::new(0);
    let reqs = vec![BatchPlacementRequest::new(
        JobId::new(0, 1),
        make_request(1, JobTier::OnDemand, 500, 512, 1),
    )];

    // 1. Linear-memory poisoning in BOTH `0..PLACE_HEADER_OFFSET` (`mem[0]`) and tail past `end_off`
    //    (`0x1F000`, inside 2-page 128 KiB memory) must be zeroed between calls!
    let mem_poison =
        CompiledPlugin::compile("stateful_mem", &build_stateful_memory_poison_wasm(0x1F000))
            .expect("compile stateful_mem");
    assert!(!mem_poison.has_mutable_state());
    let host_mem =
        PluginHost::with_compiled(PluginHostConfig::default(), mem_poison).expect("host");
    for call in 0..5 {
        let res = host_mem.place_batch(&table, &reservations, &reqs, 0, now);
        assert_eq!(
            res.decisions[0].worker_id,
            Some(10),
            "call {call} leaked cross-call linear-memory state!"
        );
        assert_eq!(res.decisions[0].fallback_reason, FallbackReason::None);
    }

    // 2. Mutable Wasm global poisoning must be detected (`has_mutable_state() == true`) and
    //    reset cleanly across calls so pure-function isolation still holds!
    let global_poison =
        CompiledPlugin::compile("stateful_global", &build_stateful_mutable_global_wasm())
            .expect("compile stateful_global");
    assert!(
        global_poison.has_mutable_state(),
        "module with mutable global must be flagged as stateful"
    );
    let host_glob =
        PluginHost::with_compiled(PluginHostConfig::default(), global_poison).expect("host");
    for call in 0..5 {
        let res = host_glob.place_batch(&table, &reservations, &reqs, 0, now);
        assert_eq!(
            res.decisions[0].worker_id,
            Some(10),
            "call {call} leaked cross-call mutable global state!"
        );
        assert_eq!(res.decisions[0].fallback_reason, FallbackReason::None);
    }

    // 3. Hostile module returning `Ok(_)` with an invalid/draining worker triggers post-validation
    //    rejection AND resets the reused instance cleanly.
    table.set_draining(10, true);
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();
    let bypass = CompiledPlugin::compile("bypass_drain", &build_hostile_bypass_wasm(0, 10))
        .expect("compile");
    let host_bypass = PluginHost::with_compiled(PluginHostConfig::default(), bypass).expect("host");
    let res_b = host_bypass.place_batch(&table, &reservations, &reqs, 0, now);
    assert_eq!(res_b.trace.fallback_count, 1);
    assert_eq!(
        res_b.decisions[0].fallback_reason,
        FallbackReason::HostValidationRejected(FilterReject::Draining)
    );
    assert!(matches!(res_b.decisions[0].worker_id, Some(20 | 30)));
}

#[test]
fn c3_worker_rejoin_resets_telemetry_seq_and_eligibility_dirty_uncordon() {
    // Part A: Live SchedulerServer worker rejoin resets `telemetry_seq` under higher LeaseTerm.
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");

    let (w_stream1, join1) =
        join_mock_worker(sched.local_addr(), "rejoin-telem-worker", false, 4000, 8192);
    wait_for_workers(&sched, 1);
    assert_eq!(join1.lease_term, LeaseTerm(1));

    // Telemetry seq=50 accepted under LeaseTerm(1).
    let b1 = WorkerTelemetryBatch {
        worker_id: join1.worker_id,
        lease_term: join1.lease_term,
        telemetry_seq: 50,
        observed_at_ms: 1000,
        free_cpu_millis: 4000,
        free_memory_mib: 8192,
        active_jobs: 0,
        draining: false,
        reclaim_notice_ms: 0,
        shard_watermarks: Vec::new(),
    };
    assert!(matches!(
        sched.apply_telemetry(b1.clone()),
        TelemetryReconcileOutcome::Applied { .. }
    ));
    // Duplicate seq=50 rejected.
    assert_eq!(
        sched.apply_telemetry(b1.clone()),
        TelemetryReconcileOutcome::IgnoredStaleTelemetrySeq
    );
    // Mismatched future lease_term=2 rejected while active lease is 1.
    assert_eq!(
        sched.apply_telemetry(WorkerTelemetryBatch {
            lease_term: LeaseTerm(2),
            telemetry_seq: 1,
            ..b1.clone()
        }),
        TelemetryReconcileOutcome::IgnoredStaleLease
    );

    // Worker rejoins with same identity -> strictly newer LeaseTerm(2).
    let (_w_stream2, join2) =
        join_mock_worker(sched.local_addr(), "rejoin-telem-worker", false, 4000, 8192);
    assert_eq!(join2.worker_id, join1.worker_id);
    assert!(join2.lease_term > join1.lease_term);
    // Wait until the server commits the superseding JoinRequest into WorkerTable.
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if sched
            .worker_table_rows()
            .iter()
            .any(|r| r.worker_id == join2.worker_id && r.lease_term == join2.lease_term.0)
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    drop(w_stream1);

    // Fresh worker process restarts telemetry_seq at 1 under LeaseTerm(2) -> MUST NOT be blackholed!
    let b2 = WorkerTelemetryBatch {
        worker_id: join2.worker_id,
        lease_term: join2.lease_term,
        telemetry_seq: 1,
        observed_at_ms: 2000,
        free_cpu_millis: 3500,
        free_memory_mib: 7168,
        active_jobs: 1,
        draining: false,
        reclaim_notice_ms: 0,
        shard_watermarks: Vec::new(),
    };
    assert!(matches!(
        sched.apply_telemetry(b2),
        TelemetryReconcileOutcome::Applied { .. }
    ));
    assert_eq!(sched.workers()[0].free_cpu_millis, 3500);

    // Part B: `eligibility_dirty` ensures uncordon / lease renewal / telemetry uncordon followed
    // by `sync_soa_bytes()` (WITHOUT `refresh_host_eligibility`) never leaves Wasm blind!
    let now = Instant::now();
    let exp = now + Duration::from_secs(60);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);
    let mut table = WorkerTable::with_capacity(1);
    table.upsert(make_worker_row(1, 1, 1, 10, 100, false, 4000, 8192), meta);
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();

    let host = PluginHost::with_builtin_pack(PluginHostConfig::default()).expect("host");
    let reservations = ReservationTracker::new(0);
    let reqs = vec![BatchPlacementRequest::new(
        JobId::new(0, 1),
        make_request(1, JobTier::OnDemand, 500, 512, 1),
    )];

    // 1. Drain -> refresh -> sync -> unplaceable; uncordon -> sync ONLY -> immediately placeable!
    table.set_draining(1, true);
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();
    assert_eq!(
        host.place_batch(&table, &reservations, &reqs, 0, now)
            .decisions[0]
            .worker_id,
        None
    );
    table.set_draining(1, false);
    table.sync_soa_bytes(); // Intentionally skip refresh_host_eligibility!
    assert_eq!(
        host.place_batch(&table, &reservations, &reqs, 0, now)
            .decisions[0]
            .worker_id,
        Some(1)
    );

    // 2. Expire lease -> refresh -> sync -> unplaceable; renew lease -> sync ONLY -> immediately placeable!
    table.set_lease_expires_at(1, now);
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();
    assert_eq!(
        host.place_batch(&table, &reservations, &reqs, 0, now)
            .decisions[0]
            .worker_id,
        None
    );
    table.set_lease_expires_at(1, now + Duration::from_secs(60));
    table.sync_soa_bytes();
    assert_eq!(
        host.place_batch(&table, &reservations, &reqs, 0, now)
            .decisions[0]
            .worker_id,
        Some(1)
    );

    // 3. Telemetry drain -> refresh -> sync -> unplaceable; telemetry uncordon -> sync ONLY -> placeable!
    table.apply_telemetry_snapshot(1, 100, 4000, 8192, 0, true, 0);
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();
    assert_eq!(
        host.place_batch(&table, &reservations, &reqs, 0, now)
            .decisions[0]
            .worker_id,
        None
    );
    table.apply_telemetry_snapshot(1, 200, 4000, 8192, 0, false, 0);
    table.sync_soa_bytes();
    assert_eq!(
        host.place_batch(&table, &reservations, &reqs, 0, now)
            .decisions[0]
            .worker_id,
        Some(1)
    );
}

#[test]
fn c3_c4_region_pinned_parity_authoritative_affinity_and_mixed_tier_parity() {
    let now = Instant::now();
    let exp = now + Duration::from_secs(60);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);

    // 1. `region_pinned == true` with `affinity_hint.region_id == 0` and remembered offline worker
    //    in region 1: Native, Wasm, AND host post-validation must ALL reject region-2 worker!
    let mut pin_table = WorkerTable::with_capacity(2);
    pin_table.remember_locality(
        1,
        WorkerLocality {
            region_id: 1,
            az_id: 100,
            vpc_id: 10,
        },
    );
    pin_table.upsert(make_worker_row(2, 1, 2, 200, 20, false, 4000, 8192), meta);
    pin_table.refresh_host_eligibility(now);
    pin_table.sync_soa_bytes();

    let mut pinned_req = make_request(1, JobTier::OnDemand, 500, 512, 1);
    pinned_req.flags = CreateFlags::new(
        CreateMode::Resume,
        JobTier::OnDemand,
        PreemptionOutcome::Move,
        true, // region_pinned = true
    );
    pinned_req.affinity_hint = AffinityHint {
        worker_id: 1,
        az_id: 0,
        region_id: 0, // must resolve to region 1 from remembered worker 1!
        flags: 0,
    };
    let pin_batch = vec![BatchPlacementRequest::new(JobId::new(0, 1), pinned_req)];
    let empty_res = ReservationTracker::new(0);

    let nat_pin = place_batch_native(
        &pin_table,
        &empty_res,
        &pin_batch,
        0,
        1,
        now,
        BuiltinPolicy::Spread,
        0,
        true,
        FallbackReason::None,
    );
    let wasm_host = PluginHost::with_builtin_spread(PluginHostConfig::default()).expect("host");
    let wasm_pin = wasm_host.place_batch(&pin_table, &empty_res, &pin_batch, 0, now);
    assert_eq!(nat_pin.decisions[0].worker_id, None);
    assert_eq!(wasm_pin.decisions[0].worker_id, None);
    assert_eq!(nat_pin.trace.requests[0].stage_rejections.region_pinned, 1);
    assert_eq!(wasm_pin.trace.requests[0].stage_rejections.region_pinned, 1);

    // Hostile bypass plugin attempting to place pinned job onto region-2 worker 2 must be rejected
    // by host post-validation with `RegionPinnedMismatch`!
    let hostile_pin = PluginHost::with_compiled(
        PluginHostConfig::default(),
        CompiledPlugin::compile("bypass_pin", &build_hostile_bypass_wasm(0, 2)).expect("compile"),
    )
    .expect("host");
    let hostile_pin_res = hostile_pin.place_batch(&pin_table, &empty_res, &pin_batch, 0, now);
    assert_eq!(hostile_pin_res.decisions[0].worker_id, None);
    assert_eq!(
        hostile_pin_res.decisions[0].fallback_reason,
        FallbackReason::HostValidationRejected(FilterReject::RegionPinnedMismatch)
    );

    // 2. Authoritative `PlacementDecision.affinity_tier` when `trace_enabled == false`.
    let mut aff_table = WorkerTable::with_capacity(2);
    aff_table.upsert(make_worker_row(1, 1, 1, 100, 10, false, 4000, 8192), meta);
    aff_table.upsert(make_worker_row(2, 1, 1, 200, 10, false, 4000, 8192), meta);
    aff_table.refresh_host_eligibility(now);
    aff_table.sync_soa_bytes();
    let no_trace_host = PluginHost::with_builtin_spread(PluginHostConfig {
        trace_enabled: false,
        ..Default::default()
    })
    .expect("host");
    let mut aff_req = make_request(2, JobTier::OnDemand, 500, 512, 1);
    aff_req.affinity_hint = AffinityHint {
        worker_id: 1,
        az_id: 0,
        region_id: 0,
        flags: 0,
    };
    let aff_res = no_trace_host.place_batch(
        &aff_table,
        &empty_res,
        &[BatchPlacementRequest::new(JobId::new(0, 2), aff_req)],
        0,
        now,
    );
    assert_eq!(aff_res.decisions[0].worker_id, Some(1));
    assert_eq!(aff_res.decisions[0].affinity_tier, AffinityTier::Worker);
    assert!(aff_res.trace.requests.is_empty());

    // 3. Mixed-tier (`Spot` + `OnDemand`) bucket ordering matches bit-for-bit between Native
    //    and Wasm (`pack` & `spread`) under both `sample_k = 0` and `sample_k = 32`.
    let mut mix_table = WorkerTable::with_capacity(8);
    for i in 0..8u64 {
        let wid = i + 1;
        let reclaimable = i % 2 == 0;
        mix_table.upsert(
            make_worker_row(wid, 1, 1, 10, 100, reclaimable, 2000, 4096),
            meta,
        );
    }
    mix_table.refresh_host_eligibility(now);
    mix_table.sync_soa_bytes();
    let mix_reqs = vec![
        BatchPlacementRequest::new(
            JobId::new(0, 1),
            make_request(1, JobTier::Spot, 1500, 2048, 1),
        ),
        BatchPlacementRequest::new(
            JobId::new(0, 2),
            make_request(2, JobTier::OnDemand, 1500, 2048, 1),
        ),
        BatchPlacementRequest::new(
            JobId::new(0, 3),
            make_request(3, JobTier::Spot, 1500, 2048, 1),
        ),
        BatchPlacementRequest::new(
            JobId::new(0, 4),
            make_request(4, JobTier::OnDemand, 1500, 2048, 1),
        ),
        BatchPlacementRequest::new(
            JobId::new(0, 5),
            make_request(5, JobTier::Spot, 1500, 2048, 1),
        ),
        BatchPlacementRequest::new(
            JobId::new(0, 6),
            make_request(6, JobTier::OnDemand, 1500, 2048, 1),
        ),
    ];
    for sample_k in [0u32, 4] {
        for (policy, compiled) in [
            (BuiltinPolicy::Pack, builtin_pack_plugin()),
            (BuiltinPolicy::Spread, builtin_spread_plugin()),
        ] {
            let host = PluginHost::with_compiled(
                PluginHostConfig {
                    sample_k,
                    fallback_policy: policy,
                    trace_enabled: true,
                    ..Default::default()
                },
                compiled.clone(),
            )
            .expect("host");
            let w_res = host.place_batch(&mix_table, &empty_res, &mix_reqs, 0xCAFE_BABE, now);
            let n_res = place_batch_native(
                &mix_table,
                &empty_res,
                &mix_reqs,
                0xCAFE_BABE,
                1,
                now,
                policy,
                sample_k,
                true,
                FallbackReason::None,
            );
            assert_eq!(
                w_res.decisions, n_res.decisions,
                "mixed-tier Native vs Wasm mismatch for {policy:?}, sample_k={sample_k}"
            );
        }
    }

    // 4. Sampled unplaced batch with tracing enabled does NOT amplify into a full O(W) host scan.
    let mut big_unplaceable = WorkerTable::with_capacity(500);
    for i in 0..500u64 {
        big_unplaceable.upsert(make_worker_row(i + 1, 1, 1, 10, 100, false, 500, 512), meta);
    }
    big_unplaceable.refresh_host_eligibility(now);
    big_unplaceable.sync_soa_bytes();
    let sampled_host = PluginHost::with_builtin_pack(PluginHostConfig {
        sample_k: 32,
        trace_enabled: true,
        ..Default::default()
    })
    .expect("host");
    let huge_req = vec![BatchPlacementRequest::new(
        JobId::new(0, 99),
        make_request(99, JobTier::OnDemand, 99_000, 99_000, 1),
    )];
    let unplaced_res = sampled_host.place_batch(&big_unplaceable, &empty_res, &huge_req, 7, now);
    assert_eq!(unplaced_res.decisions[0].worker_id, None);
    assert!(
        unplaced_res.trace.requests[0].candidates_evaluated <= 33,
        "sampled unplaced trace must not scan all 500 workers (got {})",
        unplaced_res.trace.requests[0].candidates_evaluated
    );
}
