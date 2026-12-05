use super::*;
use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, HashAlgorithm, JobTier, PreemptionOutcome,
    RECORD_VERSION,
};
use std::io::ErrorKind;

fn sample_create_request(kind: JobKind) -> JobCreateRequest {
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind,
        runtime: rvisor_protocol::JobRuntime::Warden,
        shape_class: 1,
        tenant_id: 42,
        request_id: [0x11; 16],
        manifest_digest: [0u8; 32],
        spec_digest: [0x22; 32],
        cpu_millis: 500,
        memory_mib: 256,
        deadline_unix_ms: 9_000_000_000_000,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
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
fn vivid_spawn_preserves_runtime_mode_and_snapshot_source() {
    let mut req = JobCreateRequest {
        runtime: JobRuntime::Vivid,
        ..sample_create_request(JobKind::Sandbox)
    };
    let spec = BlobId::new(req.blob_tag, req.spec_digest);
    let build = |req: &JobCreateRequest| {
        build_spawn_item(JobId::new(0, 8), req, Attempt(1), PlacementEpoch(1))
    };
    for (mode, expected_mode) in [
        (CreateMode::Create, SpawnMode::Clone),
        (CreateMode::Resume, SpawnMode::Resume),
    ] {
        req.flags = CreateFlags::new(mode, JobTier::OnDemand, PreemptionOutcome::Terminate, false);
        for digest in [[0; 32], [0x98; 32]] {
            req.manifest_digest = digest;
            let item = build(&req).unwrap();
            assert_eq!(item.runtime, JobRuntime::Vivid);
            assert_eq!(item.mode, expected_mode);
            assert_eq!(
                item.source,
                if digest == [0; 32] {
                    SpawnSource::ColdBoot { spec }
                } else {
                    SpawnSource::Manifest {
                        manifest: BlobId::new(req.blob_tag, digest),
                        spec,
                    }
                }
            );
        }
    }
    for kind in [JobKind::Function, JobKind::ImageBuild] {
        assert_eq!(
            build(&JobCreateRequest { kind, ..req }),
            Err(SpawnBuildError::UnsupportedRuntime(JobRuntime::Vivid))
        );
    }
}

#[test]
fn build_spawn_item_carries_the_create_requests_tenant() {
    let req = JobCreateRequest {
        tenant_id: 0x7E57,
        ..sample_create_request(JobKind::Sandbox)
    };
    let item = build_spawn_item(JobId::new(0, 1), &req, Attempt(1), PlacementEpoch(1))
        .expect("sandbox spawn item");
    assert_eq!(item.tenant_id, 0x7E57);
}

#[test]
fn validate_schedulable_kind_and_build_spawn_item_admit_image_build_and_refuse_invalid() {
    assert_eq!(validate_schedulable_kind(JobKind::Sandbox), Ok(()));
    assert_eq!(validate_schedulable_kind(JobKind::Function), Ok(()));
    assert_eq!(validate_schedulable_kind(JobKind::ImageBuild), Ok(()));

    let mut sandbox_req = sample_create_request(JobKind::Sandbox);
    sandbox_req.environment_id = 42;
    sandbox_req.mesh_ids = [1u64 << 63 | 10, 1u64 << 63 | 20, 0, 0];
    let item = build_spawn_item(
        JobId::new(0, 1),
        &sandbox_req,
        Attempt(1),
        PlacementEpoch(1),
    )
    .expect("JobKind::Sandbox should build SpawnItem");
    assert_eq!(item.job_id, JobId::new(0, 1));
    assert_eq!(item.runtime, JobRuntime::Warden);
    assert_eq!(item.environment_id, 42);
    assert_eq!(item.mesh_ids, [1u64 << 63 | 10, 1u64 << 63 | 20, 0, 0]);

    let fn_req = JobCreateRequest {
        tenant_id: 99,
        spec_digest: [0x55; 32],
        ..sample_create_request(JobKind::Function)
    };
    let fn_item = build_spawn_item(JobId::new(0, 4), &fn_req, Attempt(1), PlacementEpoch(1))
        .expect("JobKind::Function should build SpawnItem");
    assert_eq!(fn_item.job_id, JobId::new(0, 4));
    assert_eq!(fn_item.tenant_id, 99);
    assert_eq!(
        fn_item.source,
        SpawnSource::ColdBoot {
            spec: BlobId::new(fn_req.blob_tag, [0x55; 32]),
        }
    );

    // Valid fresh ImageBuild with spec_digest produces SpawnSource::ImageBuild + Clone.
    let build_req = sample_create_request(JobKind::ImageBuild);
    let build_item = build_spawn_item(JobId::new(0, 2), &build_req, Attempt(1), PlacementEpoch(1))
        .expect("valid JobKind::ImageBuild should build SpawnItem");
    assert_eq!(
        build_item.source,
        SpawnSource::ImageBuild {
            spec: BlobId::new(build_req.blob_tag, build_req.spec_digest),
        }
    );
    assert_eq!(build_item.mode, SpawnMode::Clone);
    assert_eq!(build_item.runtime, build_req.runtime);

    // Missing spec_digest fails closed with a named error.
    let missing_spec = JobCreateRequest {
        spec_digest: [0u8; 32],
        ..build_req
    };
    let err = build_spawn_item(
        JobId::new(0, 5),
        &missing_spec,
        Attempt(1),
        PlacementEpoch(1),
    )
    .unwrap_err();
    assert_eq!(err, SpawnBuildError::ImageBuildMissingSpec);
    assert!(err.to_string().contains("spec_digest"));

    // Resume mode fails closed with a named error.
    let resume_build = JobCreateRequest {
        flags: CreateFlags::new(
            CreateMode::Resume,
            JobTier::OnDemand,
            PreemptionOutcome::Terminate,
            false,
        ),
        ..build_req
    };
    let err = build_spawn_item(
        JobId::new(0, 6),
        &resume_build,
        Attempt(1),
        PlacementEpoch(1),
    )
    .unwrap_err();
    assert_eq!(
        err,
        SpawnBuildError::ImageBuildNonFreshMode(CreateMode::Resume)
    );
    assert!(err.to_string().contains("Resume"));

    // Non-zero manifest_digest fails closed with a named error.
    let manifest_build = JobCreateRequest {
        manifest_digest: [0x99; 32],
        ..build_req
    };
    let err = build_spawn_item(
        JobId::new(0, 7),
        &manifest_build,
        Attempt(1),
        PlacementEpoch(1),
    )
    .unwrap_err();
    assert_eq!(err, SpawnBuildError::ImageBuildManifestNotAllowed);
    assert!(err.to_string().contains("manifest_digest"));

    let vivid_req = JobCreateRequest {
        runtime: JobRuntime::Vivid,
        ..sample_create_request(JobKind::Function)
    };
    let err =
        build_spawn_item(JobId::new(0, 8), &vivid_req, Attempt(1), PlacementEpoch(1)).unwrap_err();
    assert_eq!(err, SpawnBuildError::UnsupportedRuntime(JobRuntime::Vivid));
    assert!(err.to_string().contains("`vivid`"));
    assert_eq!(
        RefusalKind::from_spawn_error(err),
        RefusalKind::InvalidJobRequest(err)
    );

    let wf_err = validate_schedulable_kind(JobKind::Workflow).unwrap_err();
    assert_eq!(wf_err.kind_name(), "JobKind::Workflow");
    assert!(wf_err.to_string().contains("JobKind::Workflow"));
    let wf_req = sample_create_request(JobKind::Workflow);
    assert_eq!(
        build_spawn_item(JobId::new(0, 3), &wf_req, Attempt(1), PlacementEpoch(1)),
        Err(SpawnBuildError::UnsupportedJobKind(
            UnsupportedJobKind::new(JobKind::Workflow)
        ))
    );
}

#[test]
fn scheduler_state_refused_jobs_history_is_bounded_and_deduplicates() {
    let mut state = SchedulerState::new(0, LeaderTerm(1), Diagnostics::channel().0);
    let reason = RefusalKind::UnsupportedJobKind(JobKind::Workflow);

    // First refusal recorded; duplicate at same or lower log_index deduplicated.
    assert!(state.record_refused_job(JobId::new(0, 1), 10, reason));
    assert!(!state.record_refused_job(JobId::new(0, 1), 10, reason));
    assert!(!state.record_refused_job(JobId::new(0, 1), 9, reason));
    assert!(state.jobs.is_empty());

    // Fill past MAX_REFUSED_JOBS_HISTORY and confirm bounded map + FIFO eviction.
    let extra = 32usize;
    for seq in 2..=(MAX_REFUSED_JOBS_HISTORY + extra) as u64 {
        assert!(state.record_refused_job(JobId::new(0, seq), seq + 10, reason));
    }
    assert!(state.jobs.is_empty());
    assert_eq!(state.refused_jobs.len(), MAX_REFUSED_JOBS_HISTORY);
    assert_eq!(state.refused_job_order.len(), MAX_REFUSED_JOBS_HISTORY);
    // Oldest entries (1..=extra) evicted; newest retained.
    assert!(!state.refused_jobs.contains_key(&JobId::new(0, 1)));
    assert!(
        !state
            .refused_jobs
            .contains_key(&JobId::new(0, extra as u64))
    );
    assert_eq!(
        state
            .refused_jobs
            .get(&JobId::new(0, (MAX_REFUSED_JOBS_HISTORY + extra) as u64))
            .copied(),
        Some(((MAX_REFUSED_JOBS_HISTORY + extra) as u64 + 10, reason))
    );
}

#[test]
fn scheduler_config_debug_redacts_tunnel_key_and_rejects_all_zeros() {
    let mut cfg = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    cfg.tunnel_key = Some([0xab; 32]);
    let rendered = format!("{cfg:?}");
    assert!(
        rendered.contains("tunnel_key: Some(\"<redacted>\")"),
        "{rendered}"
    );
    assert!(!rendered.contains("171"), "{rendered}");
    assert!(!rendered.contains("ab"), "{rendered}");
    assert!(cfg.validate().is_ok());

    cfg.tunnel_key = Some([0u8; 32]);
    let err = cfg.validate().expect_err("all-zero tunnel_key must fail");
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
}

fn test_probe() -> HostProbe {
    HostProbe {
        arch: rvisor_protocol::HostArch::Arm64,
        total_cpu_millis: 4000,
        total_memory_mib: 4096,
        reclaimable: false,
        reclaim_notice_ms: 0,
        gpu_count: 0,
        has_kvm: false,
        vivid: false,
        vivid_partial_restore: false,
        kernel_major: 6,
        kernel_minor: 10,
        page_size_bytes: 4096,
        user_va_bits: 48,
        cpu_feature_fingerprint: [0x22; 32],
        warden_build_digest: [0x11; 32],
        gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
        gpu_classes: Vec::new(),
        vivid_machine_view_digest: [0; 32],
        vivid_cpu_tags: Vec::new(),
    }
}

fn test_shared(state: SchedulerState, log: LogHandle) -> SchedulerShared {
    let plugin_host =
        PluginHost::with_builtin_spread(PluginHostConfig::default()).expect("plugin host");
    SchedulerShared {
        diagnostics: state.diagnostics.clone(),
        stall_started: None,
        #[cfg(test)]
        before_session_decode: None,
        #[cfg(test)]
        cancel_wait_deadline: None,
        #[cfg(test)]
        pipeline_event: None,
        #[cfg(test)]
        fail_finisher_start: false,
        serial_exits: AtomicBool::new(false),
        lease_duration_ms: 60_000,
        fence_margin_ms: 5_000,
        telemetry_interval_ms: 1_000,
        max_connections: 16,
        session_backlog_bytes: SESSION_BACKLOG_TOTAL_BYTES / DEFAULT_MAX_CONNECTIONS,
        tunnel_key: [0x55; 32],
        log,
        plugin_host,
        placement_hook_chain: None,
        hook_chain_evals: AtomicU64::new(0),
        admission_policy: None,
        worker_catalog: None,
        billing: None,
        job_activity_sink: Mutex::new(None),
        state: Mutex::new(state),
        placement_cv: Condvar::new(),
        commit_cv: Condvar::new(),
        lease_cv: Condvar::new(),
        stop: AtomicBool::new(false),
        next_worker_id: AtomicU64::new(2),
        next_lease_term: AtomicU64::new(2),
        next_corr_id: AtomicU64::new(1),
        next_sock_id: AtomicU64::new(1),
        unsupported_kind_refusals: AtomicU64::new(0),
        membership_shard_count: AtomicU16::new(1),
        open_sockets: Mutex::new(HashMap::new()),
        active_connections: Arc::new((Mutex::new(0usize), Condvar::new())),
    }
}

mod renewal_stall;

#[test]
fn execute_dispatches_rolls_back_missing_tail_results() {
    use rvisor_protocol::PROTOCOL_VERSION;

    let run_case = |max_results: usize| {
        let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let mut job_ids = Vec::new();
        for i in 1u8..=3 {
            let req = JobCreateRequest {
                request_id: [i; 16],
                cpu_millis: 500,
                memory_mib: 256,
                ..sample_create_request(JobKind::Sandbox)
            };
            let outcome = log
                .append_create(Some(LeaderTerm(1)), req, 100)
                .expect("append_create");
            job_ids.push((outcome.job_id, outcome.log_index, req));
        }

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral loopback");
        let addr = listener.local_addr().expect("local_addr");
        let client = TcpStream::connect(addr).expect("connect loopback");
        let (_server, _) = listener.accept().expect("accept loopback");
        let (outbound, writer_handle) =
            WorkerOutbound::spawn(client, PROTOCOL_VERSION).expect("spawn outbound");

        let worker_id: WorkerId = 1;
        let lease_term = LeaseTerm(1);
        let now = Instant::now();
        let lease_expires_at = now + Duration::from_secs(60);
        let probe = test_probe();

        let mut state = SchedulerState::new(0, LeaderTerm(1), Diagnostics::channel().0);
        let row = WorkerRow::from_probe(
            worker_id,
            lease_term,
            DEFAULT_JOIN_SHAPE_CLASS,
            WorkerLocality::default(),
            &probe,
        );
        state
            .worker_table
            .upsert(row, WorkerHostMeta::from_probe(&probe, lease_expires_at));
        state.reservations.advance_lease_term(worker_id, lease_term);
        state.extend_session_lease(worker_id, lease_term, lease_expires_at);
        state.workers.insert(
            worker_id,
            WorkerEntry {
                worker_id,
                identity: "w1".into(),
                spiffe_uri: String::new(),
                listen_addr: addr.to_string(),
                tunnel_addr: String::new(),
                probe,
                shape_class: DEFAULT_JOIN_SHAPE_CLASS,
                locality: WorkerLocality::default(),
                lease_term,
                lease_expires_at,
                lease_reap_signaled: false,
                draining: false,
                last_renew_frame_seq: 0,
                outbound: Arc::clone(&outbound),
            },
        );

        for &(job_id, create_log_index, request) in &job_ids {
            state.jobs.insert(
                job_id,
                TrackedJob {
                    create_log_index,
                    request,
                    next_attempt: 1,
                    next_epoch: PlacementEpoch(1),
                    excluded_workers: HashMap::new(),
                    all_excluded_since: None,
                    last_committed_placement: None,
                    phase: JobPhase::Pending,
                    queued: false,
                    exiting: false,
                    retry_after: None,
                    consecutive_failures: 0,
                    active_placement: None,
                    batch_promote_at: None,
                    gpu_exact_class: None,
                    vivid_snapshot_view: None,
                },
            );
            state.enqueue_pending_back(job_id);
        }

        let shared = test_shared(state, LogHandle::short_placement_batch(log, max_results));

        let (dispatches, _, _) = {
            let mut guard = shared.lock_state();
            guard.prepare_dispatches(
                &shared.plugin_host,
                None,
                &shared.hook_chain_evals,
                &shared.unsupported_kind_refusals,
                1,
                now,
            )
        };
        assert_eq!(dispatches.len(), 3);
        let ordered_ids: Vec<JobId> = dispatches.iter().map(|d| d.job_id).collect();

        // Pre-check: all 3 dispatches reserved capacity and are committing.
        {
            let guard = shared.lock_state();
            assert_eq!(
                guard
                    .reservations
                    .apply_to_capacity(worker_id, 4000, 4096, 0),
                (2500, 3328, 3)
            );
            for &jid in &ordered_ids {
                let active = guard.jobs[&jid].active_placement.as_ref().unwrap();
                assert!(active.committing);
            }
        }

        shared.execute_dispatches(dispatches);

        {
            let guard = shared.lock_state();
            let committed = max_results.min(ordered_ids.len());
            let expected_cpu = 4000 - (committed as u32) * 500;
            let expected_mem = 4096 - (committed as u32) * 256;
            assert_eq!(
                guard
                    .reservations
                    .apply_to_capacity(worker_id, 4000, 4096, 0),
                (expected_cpu, expected_mem, committed as u32),
                "missing results must release reserved worker capacity (max_results={max_results})"
            );

            for (idx, &jid) in ordered_ids.iter().enumerate() {
                let job = &guard.jobs[&jid];
                if idx < committed {
                    assert_eq!(job.phase, JobPhase::Placed);
                    let active = job
                        .active_placement
                        .as_ref()
                        .expect("committed job keeps active placement");
                    assert!(!active.committing);
                } else {
                    assert_eq!(job.phase, JobPhase::Pending);
                    assert!(
                        job.active_placement.is_none(),
                        "rolled-back job {jid:?} must not remain committing"
                    );
                    assert!(job.queued);
                    assert_eq!(job.consecutive_failures, 1);
                    assert!(job.retry_after.is_some());
                }
            }
        }

        outbound.shutdown();
        writer_handle.join().expect("join outbound writer");
    };

    // Empty result vector (0 of 3) and truncated result vector (1 of 3).
    run_case(0);
    run_case(1);
}

#[test]
fn validate_tunnel_addr_rejects_unusable_addresses_naming_field() {
    for good in ["", "127.0.0.1:45000", "10.0.0.7:45000", "[fd00::7]:45000"] {
        assert!(
            rvisor_infra_membership::validate_tunnel_addr(good).is_ok(),
            "expected {good:?} to be valid"
        );
    }
    for bad in [
        "not-an-addr",
        "worker.internal:45000",
        "10.0.0.7",
        "0.0.0.0:45000",
        "[::]:45000",
        "[::ffff:0.0.0.0]:45000",
        "10.0.0.7:0",
        "[fd00::7]:0",
    ] {
        let err = rvisor_infra_membership::validate_tunnel_addr(bad)
            .expect_err("unusable tunnel_addr must be refused");
        assert!(
            err.contains("tunnel_addr"),
            "error for {bad:?} must name tunnel_addr, got {err:?}"
        );
    }
}

#[test]
fn untracked_image_build_exit_report_preserves_receipt_embedded() {
    use rvisor_protocol::{
        BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, ExitReport, FrameHeader, HashAlgorithm,
        HostArch, JoinRequest, PROTOCOL_VERSION,
    };
    use std::io::{Read as _, Write as _};

    let read_msg = |stream: &mut TcpStream| -> WorkerMessage {
        let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
        stream.read_exact(&mut hdr_buf).expect("read header");
        let hdr = FrameHeader::decode(&hdr_buf).expect("decode header");
        let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
        full.extend_from_slice(&hdr_buf);
        let mut payload = vec![0u8; hdr.payload_len as usize];
        stream.read_exact(&mut payload).expect("read payload");
        full.extend_from_slice(&payload);
        WorkerMessage::decode_frame(&full)
            .expect("decode WorkerMessage")
            .1
    };

    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start embedded scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let mut worker = TcpStream::connect(sched.local_addr()).expect("connect worker");
    worker
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    worker
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    let join_req = JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: "embedded-untracked-build".to_string(),
        listen_addr: "127.0.0.1:0".to_string(),
        probe: HostProbe {
            arch: HostArch::Arm64,
            total_cpu_millis: 4000,
            total_memory_mib: 4096,
            reclaimable: false,
            reclaim_notice_ms: 0,
            gpu_count: 0,
            has_kvm: false,
            vivid: false,
            vivid_partial_restore: false,
            kernel_major: 6,
            kernel_minor: 10,
            page_size_bytes: 4096,
            user_va_bits: 48,
            cpu_feature_fingerprint: [0x22; 32],
            warden_build_digest: [0x11; 32],
            gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
            gpu_classes: Vec::new(),
            vivid_machine_view_digest: [0; 32],
            vivid_cpu_tags: Vec::new(),
        },
        tunnel_addr: String::new(),
    };
    worker
        .write_all(
            &WorkerMessage::JoinRequest(join_req)
                .encode_frame(1)
                .expect("encode join"),
        )
        .expect("write join");
    let join = match read_msg(&mut worker) {
        WorkerMessage::JoinResponse(r) => r,
        other => panic!("expected JoinResponse, got {other:?}"),
    };

    let now = unix_now_ms();
    let req = JobCreateRequest {
        request_id: [0xC8; 16],
        deadline_unix_ms: now + 60_000,
        manifest_digest: [0u8; 32],
        spec_digest: [0x42; 32],
        ..sample_create_request(JobKind::ImageBuild)
    };
    let job_id = shared_log
        .append_create(None, req, now)
        .expect("create image build")
        .job_id;

    let item = match read_msg(&mut worker) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    assert_eq!(item.job_id, job_id);

    // Simulate the scheduler no longer tracking the live job in its table.
    assert!(sched.shared.lock_state().jobs.remove(&job_id).is_some());

    let receipt = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0xC8; 32],
    );
    worker
        .write_all(
            &WorkerMessage::ExitReport(ExitReport {
                record: ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id,
                    worker_id: join.worker_id,
                    epoch: item.epoch,
                    attempt: item.attempt,
                    exit_code: 0,
                    reason: ExitReason::Exited,
                    exited_at_unix_ms: now + 100,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
                lease_term: join.lease_term,
                result: receipt,
            })
            .encode_frame(2)
            .expect("encode exit report"),
        )
        .expect("write exit report");

    assert_eq!(
        read_msg(&mut worker),
        WorkerMessage::ExitAck {
            job_id,
            attempt: item.attempt,
            epoch: item.epoch,
        }
    );

    let q = shared_log.query_job(job_id);
    assert_eq!(q.state, rvisor_infra_log::JobState::Exited);
    assert_eq!(
        q.result,
        Some(receipt),
        "embedded untracked image-build exit must preserve its receipt"
    );

    drop(worker);
    drop(sched);
}

#[test]
fn telemetry_ingests_monotonic_job_activity_and_notifies_sink() {
    use rvisor_protocol::{
        FrameHeader, HostArch, HostProbe, JobActivitySample, JoinRequest, PROTOCOL_VERSION,
        TelemetryBatch,
    };
    use std::io::{Read as _, Write as _};

    let read_msg = |stream: &mut TcpStream| -> WorkerMessage {
        let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
        stream.read_exact(&mut hdr_buf).expect("read header");
        let hdr = FrameHeader::decode(&hdr_buf).expect("decode header");
        let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
        full.extend_from_slice(&hdr_buf);
        let mut payload = vec![0u8; hdr.payload_len as usize];
        stream.read_exact(&mut payload).expect("read payload");
        full.extend_from_slice(&payload);
        WorkerMessage::decode_frame(&full)
            .expect("decode WorkerMessage")
            .1
    };

    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start embedded scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let observed = Arc::new(Mutex::new(Vec::<JobActivitySample>::new()));
    let obs_clone = Arc::clone(&observed);
    sched.set_job_activity_sink(Some(Arc::new(move |samples| {
        obs_clone.lock().unwrap().extend_from_slice(samples);
    })));

    let mut worker = TcpStream::connect(sched.local_addr()).expect("connect worker");
    worker
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    worker
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("write timeout");

    let join_req = JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: "worker-act-1".to_string(),
        listen_addr: "127.0.0.1:0".to_string(),
        probe: HostProbe {
            arch: HostArch::Arm64,
            total_cpu_millis: 4_000,
            total_memory_mib: 8_192,
            reclaimable: false,
            reclaim_notice_ms: 0,
            gpu_count: 0,
            has_kvm: false,
            vivid: false,
            vivid_partial_restore: false,
            kernel_major: 6,
            kernel_minor: 10,
            page_size_bytes: 4096,
            user_va_bits: 48,
            cpu_feature_fingerprint: [0x22; 32],
            warden_build_digest: [0x11; 32],
            gpu_classes: Vec::new(),
            gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
            vivid_machine_view_digest: [0; 32],
            vivid_cpu_tags: Vec::new(),
        },
        tunnel_addr: String::new(),
    };
    worker
        .write_all(
            &WorkerMessage::JoinRequest(join_req)
                .encode_frame(1)
                .expect("encode join"),
        )
        .expect("write join");
    let join = match read_msg(&mut worker) {
        WorkerMessage::JoinResponse(r) => r,
        other => panic!("expected JoinResponse, got {other:?}"),
    };

    let now = unix_now_ms();
    let req = JobCreateRequest {
        request_id: [0xA7; 16],
        deadline_unix_ms: now + 60_000,
        manifest_digest: [0u8; 32],
        spec_digest: [0x42; 32],
        ..sample_create_request(JobKind::Sandbox)
    };
    let job_id = shared_log
        .append_create(None, req, now)
        .expect("create job")
        .job_id;

    let item = match read_msg(&mut worker) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    assert_eq!(item.job_id, job_id);

    // Send TelemetryBatch with authoritative dataplane activity for `job_id` + an unknown job.
    let unknown_job = JobId::new(0, 999_999);
    worker
        .write_all(
            &WorkerMessage::TelemetryBatch(TelemetryBatch {
                worker_id: join.worker_id,
                lease_term: join.lease_term,
                region_id: 0,
                az_id: 0,
                vpc_id: 0,
                free_cpu_millis: 3_500,
                free_memory_mib: 7_936,
                active_jobs: 1,
                pending_exits: 0,
                draining: false,
                drain_deadline_ms: 0,
                reclaim_notice_received: false,
                reclaim_deadline_ms: 0,
                exposure_bytes: 0,
                drain_rate_bps: 0,
                watermarks: Vec::new(),
                job_activity: vec![
                    JobActivitySample {
                        job_id,
                        last_active_ms: now + 5_000,
                    },
                    JobActivitySample {
                        job_id: unknown_job,
                        last_active_ms: now + 9_000,
                    },
                ],
            })
            .encode_frame(10)
            .expect("encode telemetry"),
        )
        .expect("write telemetry");

    let deadline = Instant::now() + Duration::from_secs(3);
    while sched.job_last_active_ms(job_id) != Some(now + 5_000) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(sched.job_last_active_ms(job_id), Some(now + 5_000));
    assert_eq!(sched.job_last_active_ms(unknown_job), None);
    assert_eq!(
        sched.snapshot_job_activity(),
        vec![JobActivitySample {
            job_id,
            last_active_ms: now + 5_000,
        }]
    );
    assert_eq!(
        *observed.lock().unwrap(),
        vec![JobActivitySample {
            job_id,
            last_active_ms: now + 5_000,
        }]
    );

    drop(worker);
    drop(sched);
}

#[test]
fn image_build_malformed_exit_result_downgrades_to_failed_and_acks() {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    use rvisor_protocol::{
        BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, ExitReport, FrameHeader, HashAlgorithm,
        HostArch, HostProbe, JoinRequest, PROTOCOL_VERSION, RECORD_VERSION, WorkerMessage,
    };

    let read_msg = |stream: &mut TcpStream| -> WorkerMessage {
        let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
        stream.read_exact(&mut hdr_buf).expect("read header");
        let hdr = FrameHeader::decode(&hdr_buf).expect("decode header");
        let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
        full.extend_from_slice(&hdr_buf);
        let mut payload = vec![0u8; hdr.payload_len as usize];
        stream.read_exact(&mut payload).expect("read payload");
        full.extend_from_slice(&payload);
        WorkerMessage::decode_frame(&full)
            .expect("decode WorkerMessage")
            .1
    };

    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start embedded scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let mut worker = TcpStream::connect(sched.local_addr()).expect("connect worker");
    worker
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    worker
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    let join_req = JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: "malformed-build-result-worker".to_string(),
        listen_addr: "127.0.0.1:0".to_string(),
        probe: HostProbe {
            arch: HostArch::Arm64,
            total_cpu_millis: 4000,
            total_memory_mib: 4096,
            reclaimable: false,
            reclaim_notice_ms: 0,
            gpu_count: 0,
            has_kvm: false,
            vivid: false,
            vivid_partial_restore: false,
            kernel_major: 6,
            kernel_minor: 10,
            page_size_bytes: 4096,
            user_va_bits: 48,
            cpu_feature_fingerprint: [0x22; 32],
            warden_build_digest: [0x11; 32],
            gpu_classes: Vec::new(),
            gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
            vivid_machine_view_digest: [0; 32],
            vivid_cpu_tags: Vec::new(),
        },
        tunnel_addr: String::new(),
    };
    worker
        .write_all(
            &WorkerMessage::JoinRequest(join_req)
                .encode_frame(1)
                .expect("encode join"),
        )
        .expect("write join");
    let join = match read_msg(&mut worker) {
        WorkerMessage::JoinResponse(r) => r,
        other => panic!("expected JoinResponse, got {other:?}"),
    };

    let now = unix_now_ms();
    let req = JobCreateRequest {
        request_id: [0xD9; 16],
        deadline_unix_ms: now + 60_000,
        manifest_digest: [0u8; 32],
        spec_digest: [0x43; 32],
        ..sample_create_request(JobKind::ImageBuild)
    };
    let job_id = shared_log
        .append_create(None, req, now)
        .expect("create image build")
        .job_id;

    let item = match read_msg(&mut worker) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    assert_eq!(item.job_id, job_id);

    // Malformed result: BlobClass::Data instead of BlobClass::Index (rejected by log).
    let malformed_result = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
        [0xD9; 32],
    );
    worker
        .write_all(
            &WorkerMessage::ExitReport(ExitReport {
                record: ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id,
                    worker_id: join.worker_id,
                    epoch: item.epoch,
                    attempt: item.attempt,
                    exit_code: 0,
                    reason: ExitReason::Exited,
                    exited_at_unix_ms: now + 100,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
                lease_term: join.lease_term,
                result: malformed_result,
            })
            .encode_frame(2)
            .expect("encode exit report"),
        )
        .expect("write exit report");

    assert_eq!(
        read_msg(&mut worker),
        WorkerMessage::ExitAck {
            job_id,
            attempt: item.attempt,
            epoch: item.epoch,
        },
        "malformed ImageBuild exit result must still be acked after downgrade"
    );

    let q = shared_log.query_job(job_id);
    assert_eq!(q.state, rvisor_infra_log::JobState::Exited);
    let exit = q.exit.expect("exit record committed");
    assert_eq!(exit.reason, ExitReason::Failed);
    assert_eq!(exit.exit_code, -1);
    assert_eq!(q.result, None);

    drop(worker);
    drop(sched);
}

#[test]
fn vivid_snapshot_restore_places_only_on_matching_cpu_tag_worker_and_sets_spawn_tag() {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    use rvisor_protocol::{
        FrameHeader, HostArch, HostProbe, JoinRequest, PROTOCOL_VERSION, WorkerMessage,
    };

    let read_msg = |stream: &mut TcpStream| -> WorkerMessage {
        let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
        stream.read_exact(&mut hdr_buf).expect("read header");
        let hdr = FrameHeader::decode(&hdr_buf).expect("decode header");
        let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
        full.extend_from_slice(&hdr_buf);
        let mut payload = vec![0u8; hdr.payload_len as usize];
        stream.read_exact(&mut payload).expect("read payload");
        full.extend_from_slice(&payload);
        WorkerMessage::decode_frame(&full)
            .expect("decode WorkerMessage")
            .1
    };

    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start embedded scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let connect_vivid_worker = |identity: &str, tags: Vec<String>, view: [u8; 32]| {
        let mut s = TcpStream::connect(sched.local_addr()).expect("connect worker");
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
        let join_req = JoinRequest {
            min_protocol_version: PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
            identity: identity.to_owned(),
            listen_addr: "127.0.0.1:0".to_owned(),
            tunnel_addr: String::new(),
            probe: HostProbe {
                arch: HostArch::X86_64,
                total_cpu_millis: 4000,
                total_memory_mib: 8192,
                reclaimable: false,
                reclaim_notice_ms: 0,
                gpu_count: 0,
                has_kvm: true,
                vivid: true,
                vivid_partial_restore: true,
                kernel_major: 6,
                kernel_minor: 12,
                page_size_bytes: 4096,
                user_va_bits: 47,
                cpu_feature_fingerprint: [0x22; 32],
                warden_build_digest: [0x11; 32],
                gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
                gpu_classes: Vec::new(),
                vivid_machine_view_digest: view,
                vivid_cpu_tags: tags,
            },
        };
        s.write_all(
            &WorkerMessage::JoinRequest(join_req)
                .encode_frame(1)
                .unwrap(),
        )
        .unwrap();
        let join = match read_msg(&mut s) {
            WorkerMessage::JoinResponse(r) => r,
            other => panic!("expected JoinResponse, got {other:?}"),
        };
        (s, join)
    };

    let (mut w_zen, _join_zen) =
        connect_vivid_worker("vivid-zen4", vec!["amd-zen4".into()], [0xAA; 32]);
    let (mut w_spr, join_spr) = connect_vivid_worker(
        "vivid-spr",
        vec!["intel-ice-lake".into(), "intel-sapphire-rapids".into()],
        [0xBB; 32],
    );

    let manifest_digest = [0x77; 32];
    shared_log
        .record_snapshot_vivid_view(
            manifest_digest,
            rvisor_infra_log::VividSnapshotView {
                cpu_tag: Some("intel-sapphire-rapids".to_owned()),
                machine_view_digest: [0xBB; 32],
            },
        )
        .expect("record vivid snapshot view");

    let now = unix_now_ms();
    let req = JobCreateRequest {
        request_id: [0xE1; 16],
        deadline_unix_ms: now + 60_000,
        manifest_digest,
        spec_digest: [0; 32],
        cpu_millis: 1000,
        memory_mib: 512,
        tenant_id: 7,
        runtime: JobRuntime::Vivid,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Terminate,
            false,
        ),
        ..sample_create_request(JobKind::Sandbox)
    };
    let job_id = shared_log
        .append_create(None, req, now)
        .expect("append vivid restore create")
        .job_id;

    // Must land on w_spr (advertising intel-sapphire-rapids) with SpawnItem.vivid_cpu_tag set.
    let batch = match read_msg(&mut w_spr) {
        WorkerMessage::SpawnBatch(b) => b,
        other => panic!("expected SpawnBatch on matching vivid-spr worker, got {other:?}"),
    };
    assert_eq!(batch.items.len(), 1);
    let item = &batch.items[0];
    assert_eq!(item.job_id, job_id);
    assert_eq!(item.runtime, JobRuntime::Vivid);
    assert_eq!(item.vivid_cpu_tag.as_deref(), Some("intel-sapphire-rapids"));
    assert!(matches!(
        item.source,
        SpawnSource::Manifest { manifest, .. } if manifest.digest == manifest_digest
    ));

    // Confirm w_zen did not receive the batch.
    w_zen
        .set_read_timeout(Some(Duration::from_millis(80)))
        .unwrap();
    let mut probe_buf = [0u8; 4];
    assert!(
        w_zen.read(&mut probe_buf).is_err(),
        "mismatched Vivid cpu_tag worker must not receive the restore batch"
    );
    assert!(join_spr.worker_id > 0);
    drop(w_zen);
    drop(w_spr);
    drop(sched);
}
