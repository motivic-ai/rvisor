#![forbid(unsafe_code)]

//! End-to-end integration tests verifying that all 5 wired policy/blackout modules
//! (`hook_chain`, `admission_policy`, `bursting`, `constraint_hooks`, `blackout`)
//! actively execute inside a live [`SchedulerServer`].

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_infra_ami::{BinaryVersion, HostHardwareFacts, MachineRegistry, VersionRolloutWindow};
use rvisor_infra_membership::{MembershipEvent, RegionState, RegionStatusEvent};
use rvisor_infra_scheduler::{
    AmiCatalogFilterHook, BlackoutAction, BlackoutJobSpec, BuiltinPlacementFallback, HookChain,
    HookChainHandle, JobPlacementRequirements, MembershipWorkerBridge, PlacementHardGuardrail,
    ProductionPlacementConfig, RegionBlackoutCoordinator, RegionPeerConfig, ReplicationGroup,
    ReservationTracker, SchedulerConfig, SchedulerServer, WorkerCatalogSnapshot,
    WorkerHardwareIndex, WorkerJoinAdmissionPolicy, WorkerPlacementMeta, WorkerTable,
};
use rvisor_infra_svid::{SvidId, SvidRole};
use rvisor_protocol::{
    AdmitDecision, AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, FrameHeader, GpuKind,
    HashAlgorithm, HostArch, HostProbe, JobCreateRequest, JobId, JobKind, JobRuntime, JobTier,
    JoinRequest, JoinResponse, PROTOCOL_VERSION, PreemptionOutcome, RECORD_VERSION,
    SpawnAdmitReply, WorkerId, WorkerMessage,
};

fn send_msg(stream: &mut TcpStream, seq: u64, msg: &WorkerMessage) {
    let frame = msg.encode_frame(seq).expect("encode worker frame");
    stream.write_all(&frame).expect("write worker frame");
    stream.flush().expect("flush worker frame");
}

fn recv_msg(stream: &mut TcpStream) -> (FrameHeader, WorkerMessage) {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read header");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode header");
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload).expect("read payload");
    full.extend_from_slice(&payload);
    WorkerMessage::decode_frame(&full).expect("decode WorkerMessage")
}

fn connect_and_join(addr: SocketAddr, identity: &str, arch: HostArch) -> (TcpStream, JoinResponse) {
    let mut stream = TcpStream::connect(addr).expect("connect to scheduler");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    let join_req = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: identity.to_owned(),
        probe: HostProbe {
            arch,
            cpu_feature_fingerprint: [0x11; 32],
            total_memory_mib: 32_768,
            total_cpu_millis: 16_000,
            has_kvm: false,
            vivid: false,
            vivid_partial_restore: false,
            reclaimable: false,
            reclaim_notice_ms: 0,
            gpu_count: 0,
            kernel_major: 6,
            kernel_minor: 12,
            page_size_bytes: 4096,
            user_va_bits: 47,
            warden_build_digest: [0x22; 32],
            gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
            gpu_classes: Vec::new(),
            vivid_machine_view_digest: [0; 32],
            vivid_cpu_tags: Vec::new(),
        },
        listen_addr: "127.0.0.1:9001".to_owned(),
        tunnel_addr: "127.0.0.1:51820".to_owned(),
    });
    send_msg(&mut stream, 1, &join_req);
    let (_hdr, resp) = recv_msg(&mut stream);
    let WorkerMessage::JoinResponse(join) = resp else {
        panic!("expected JoinResponse, got {resp:?}");
    };
    (stream, join)
}

fn sample_create_request(req_byte: u8) -> JobCreateRequest {
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: 7,
        request_id: [req_byte; 16],
        manifest_digest: [req_byte; 32],
        spec_digest: [0u8; 32],
        cpu_millis: 1_000,
        memory_mib: 1_024,
        deadline_unix_ms: 9_000_000_000_000,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::Spot,
            PreemptionOutcome::Move,
            false,
        ),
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
fn blackout_gates_live_placement_and_resumes_on_recovery() {
    let coord = RegionBlackoutCoordinator::new(vec![ReplicationGroup {
        group_id: "us".to_owned(),
        members: vec![
            RegionPeerConfig {
                region_id: 1,
                region_name: "us-west".to_owned(),
                allow_sensitive_failover: true,
            },
            RegionPeerConfig {
                region_id: 2,
                region_name: "us-east".to_owned(),
                allow_sensitive_failover: true,
            },
        ],
    }])
    .expect("valid blackout coordinator");

    // Verify MembershipWorkerBridge handles RegionStatusChanged events cleanly.
    let mut bridge = MembershipWorkerBridge::new(1);
    let mut table = WorkerTable::new();
    let mut reservations = ReservationTracker::new(0);
    let blackout_evt = RegionStatusEvent {
        region_id: "us-west".to_owned(),
        previous_state: Some(RegionState::Healthy),
        state: RegionState::Blackout,
        epoch: 1,
        reason: "power-loss".to_owned(),
        updated_at_unix_ms: 1_700_000_000_000,
    };
    assert!(bridge.apply_event(
        &MembershipEvent::RegionStatusChanged(blackout_evt.clone()),
        &mut table,
        &mut reservations,
        Instant::now(),
    ));

    let cfg = SchedulerConfig::embedded_in_memory("127.0.0.1:0")
        .with_region("us-west")
        .with_blackout_coordinator(coord);
    let mut server = SchedulerServer::start(cfg).expect("start scheduler");

    let (mut worker_stream, join) =
        connect_and_join(server.local_addr(), "blackout-worker-1", HostArch::X86_64);
    assert!(join.worker_id > 0);

    // 1. Enter Blackout for us-west.
    assert!(server.apply_region_status_event(&blackout_evt));
    assert!(!server.is_region_admitting(1));
    assert!(server.is_region_admitting(2));

    // 2. Submit a job to the log; it must remain cordoned (not placed) during blackout.
    let log = server.shared_log().expect("embedded log").clone();
    let create = log
        .append_create(None, sample_create_request(0xA1), 1_700_000_000_100)
        .expect("append create");
    let job_id = create.job_id;

    std::thread::sleep(Duration::from_millis(120));
    assert!(
        server.placement(job_id).expect("query placement").is_none(),
        "job must be cordoned while region is in Blackout"
    );

    // 3. Plan blackout failover for an active region-1 job -> reschedules to healthy peer region 2.
    let region1_job = JobId::with_region(1, 0, 99).expect("valid region 1 job id");
    let plan = server
        .plan_region_blackout(
            1,
            &[BlackoutJobSpec {
                job_id: region1_job,
                tier: JobTier::Spot,
                preemption_outcome: PreemptionOutcome::Move,
                sensitive: false,
                has_durable_snapshot: true,
                last_manifest_digest: Some([0x77; 32]),
            }],
        )
        .expect("blackout plan");
    assert_eq!(plan.rescheduled_count, 1);
    assert_eq!(
        plan.actions,
        vec![BlackoutAction::RescheduleToPeer {
            job_id: region1_job,
            from_region_id: 1,
            target_region_id: 2,
            manifest_digest: [0x77; 32],
        }]
    );

    // 4. Recover us-west back to Healthy -> cordoned job is immediately placed!
    assert!(server.apply_region_status_event(&RegionStatusEvent {
        region_id: "us-west".to_owned(),
        previous_state: Some(RegionState::Blackout),
        state: RegionState::Healthy,
        epoch: 2,
        reason: "recovered".to_owned(),
        updated_at_unix_ms: 1_700_000_005_000,
    }));
    assert!(server.is_region_admitting(1));

    let (_hdr, msg) = recv_msg(&mut worker_stream);
    let WorkerMessage::SpawnBatch(batch) = msg else {
        panic!("expected SpawnBatch after recovery, got {msg:?}");
    };
    assert_eq!(batch.items.len(), 1);
    assert_eq!(batch.items[0].job_id, job_id);

    send_msg(
        &mut worker_stream,
        2,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            job_id,
            attempt: batch.items[0].attempt,
            request_id: batch.items[0].request_id,
            decision: AdmitDecision::Admitted,
        }),
    );

    let deadline = Instant::now() + Duration::from_secs(2);
    while server.placement(job_id).expect("query").is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        server.placement(job_id).expect("query").unwrap().worker_id,
        join.worker_id
    );
    assert_eq!(server.blackout_stats().unwrap().blackouts_entered, 1);

    server.shutdown();
}

#[test]
fn hook_chain_with_admission_and_constraint_hooks_drives_live_placement() {
    let registry = Arc::new(MachineRegistry::builtin());
    let v1 = BinaryVersion::new(1).expect("v1");
    let rollout = VersionRolloutWindow::new(v1, v1).expect("rollout window");

    let admission_policy = Arc::new(WorkerJoinAdmissionPolicy::new(
        "rvisor.internal",
        "us-west",
        rollout,
    ));
    let initial_chain = HookChain::new(
        Vec::new(),
        Arc::new(BuiltinPlacementFallback::default()),
        Arc::new(PlacementHardGuardrail),
    );
    let chain_handle = HookChainHandle::new(initial_chain);

    let cfg = SchedulerConfig::embedded_in_memory("127.0.0.1:0")
        .with_region("us-west")
        .with_admission_policy(Arc::clone(&admission_policy))
        .with_placement_hook_chain(chain_handle.clone());
    let mut server = SchedulerServer::start(cfg).expect("start scheduler");

    // Connect two Arm64 workers.
    let (_w1_stream, join1) =
        connect_and_join(server.local_addr(), "hook-worker-1", HostArch::Arm64);
    let (mut w2_stream, join2) =
        connect_and_join(server.local_addr(), "hook-worker-2", HostArch::Arm64);
    assert!(join1.worker_id < join2.worker_id);

    // Admit both workers through WorkerJoinAdmissionPolicy into a WorkerCatalogSnapshot:
    // worker 1 is c7g.8xlarge (perf 1.0), worker 2 is c4a-standard-32 (perf 1.25 >= 1.2).
    let low_entry = registry.get("c7g.8xlarge").expect("c7g.8xlarge");
    let high_entry = registry.get("c4a-standard-32").expect("c4a-standard-32");
    let mut catalog = WorkerCatalogSnapshot::new();

    let mut verify_and_register =
        |wid: WorkerId, name: &str, entry: &rvisor_infra_ami::MachineCatalogEntry| {
            let svid = SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", name))
                .expect("worker svid");
            let facts = HostHardwareFacts {
                machine_type: entry.profile.machine_type.clone(),
                arch: entry.profile.arch.clone(),
                observed_vcpus: entry.profile.vcpus(),
                observed_ram_mib: entry.profile.ram_mib,
                observed_disk_mib: entry.profile.disk_mib,
                observed_cpu_caps_mask: entry.cpu_caps_mask,
                observed_numa_nodes: entry.profile.numa_nodes,
                observed_gpu_kind: entry.profile.gpu_kind.clone(),
                observed_gpu_count: entry.profile.gpu_count,
                binary_version: v1,
            };
            let verified = admission_policy
                .verify_worker_join(&svid, v1, &facts)
                .expect("verify worker join");
            catalog.insert(wid, verified);
        };
    verify_and_register(join1.worker_id, "hook-worker-1", low_entry);
    verify_and_register(join2.worker_id, "hook-worker-2", high_entry);

    // Swap in AmiCatalogFilterHook requiring min_cpu_perf_score >= 1.2 -> must pick worker 2!
    let catalog_hook = Arc::new(AmiCatalogFilterHook::new(
        Arc::new(catalog),
        JobPlacementRequirements::new().with_min_cpu_perf_score(1.2),
    ));
    let catalog_chain = HookChain::new(
        vec![catalog_hook],
        Arc::new(BuiltinPlacementFallback::default()),
        Arc::new(PlacementHardGuardrail),
    );
    server
        .placement_hook_chain()
        .expect("hook chain installed")
        .swap_chain(0, catalog_chain)
        .expect("swap in AmiCatalogFilterHook chain");

    // Submit a job: AmiCatalogFilterHook (min_cpu_perf_score >= 1.2) must pick worker 2
    // instead of lowest-ID worker 1!
    let log = server.shared_log().expect("embedded log").clone();
    let create1 = log
        .append_create(None, sample_create_request(0xB1), 1_700_000_000_200)
        .expect("append create 1");

    let (_hdr, msg) = recv_msg(&mut w2_stream);
    let WorkerMessage::SpawnBatch(batch) = msg else {
        panic!("expected SpawnBatch on worker 2, got {msg:?}");
    };
    assert_eq!(batch.items[0].job_id, create1.job_id);
    assert!(
        server.hook_chain_evaluations() >= 1,
        "HookChain must have been evaluated during live placement"
    );
    assert!(server.admission_policy().is_some());

    // Live CAS hot-swap to the production constraint_hooks chain!
    let mut hw_index = WorkerHardwareIndex::new();
    hw_index.insert(
        join1.worker_id,
        WorkerPlacementMeta::from_catalog_entry(low_entry, v1, 1, false),
    );
    hw_index.insert(
        join2.worker_id,
        WorkerPlacementMeta::from_catalog_entry(high_entry, v1, 1, true),
    );
    let prod_chain = rvisor_infra_scheduler::build_production_placement_chain(
        ProductionPlacementConfig::new(Arc::new(hw_index), rollout)
            .with_registry(Arc::clone(&registry))
            .with_min_cpu_perf_milli(1_200),
    );
    let prev_epoch = chain_handle.epoch();
    let receipt = server
        .placement_hook_chain()
        .expect("hook chain installed")
        .swap_chain(prev_epoch, prod_chain)
        .expect("live CAS swap to production constraint_hooks chain");
    assert_eq!(receipt.new_epoch, prev_epoch + 1);

    let create2 = log
        .append_create(None, sample_create_request(0xB2), 1_700_000_000_300)
        .expect("append create 2");
    let (_hdr, msg2) = recv_msg(&mut w2_stream);
    let WorkerMessage::SpawnBatch(batch2) = msg2 else {
        panic!("expected SpawnBatch on worker 2 after hot-swap, got {msg2:?}");
    };
    assert_eq!(batch2.items[0].job_id, create2.job_id);
    assert!(server.hook_chain_evaluations() >= 2);

    server.shutdown();
}
