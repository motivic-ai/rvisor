use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::JobState;
use rvisor_infra_scheduler::{
    BatchPlacementRequest, RefusalKind, SchedulerConfig, SchedulerServer, SpawnBuildError,
    UnsupportedJobKind, build_spawn_item,
};
use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, CreateFlags, CreateMode, ExitReason,
    ExitRecord, ExitReport, HashAlgorithm, HostArch, HostProbe, JobKind, JobTier, JoinRequest,
    PlacementEpoch, PreemptionOutcome, RECORD_VERSION, ReadyOutcome, SpawnAdmitReply, SpawnMode,
    SpawnReadyEvent, SpawnSource, WorkerMessage,
};

use crate::harness::{
    default_probe, join_worker, make_create, now_unix_ms, read_frame, send_frame, try_read_frame,
    wait_for_worker_count,
};

#[test]
fn places_image_build_with_spec_records_exit_result_and_refuses_invalid_builds() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut w_stream, w_join) = join_worker(
        sched.local_addr(),
        "build-worker-1",
        default_probe(HostArch::X86_64, false),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));

    let now = now_unix_ms();

    // 1. Valid JobKind::ImageBuild create record -> placed with SpawnSource::ImageBuild { spec }.
    let spec_digest = [0x42; 32];
    let mut build_req = make_create([0xF1; 16], JobTier::OnDemand, now + 60_000);
    build_req.kind = JobKind::ImageBuild;
    build_req.spec_digest = spec_digest;
    build_req.manifest_digest = [0u8; 32];
    let build_job = shared_log
        .append_create(None, build_req, now)
        .expect("append ImageBuild create")
        .job_id;

    let build_item = match read_frame(&mut w_stream) {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.lease_term, w_join.lease_term);
            assert_eq!(batch.items.len(), 1);
            batch.items[0].clone()
        }
        other => panic!("expected SpawnBatch for build_job, got {other:?}"),
    };
    assert_eq!(build_item.job_id, build_job);
    assert_eq!(
        build_item.source,
        SpawnSource::ImageBuild {
            spec: BlobId::new(build_req.blob_tag, spec_digest),
        }
    );
    assert_eq!(build_item.mode, SpawnMode::Clone);
    assert!(sched.refused_job_reason(build_job).is_none());

    // Admit and mark Ready -> Running.
    send_frame(
        &mut w_stream,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: build_item.request_id,
            job_id: build_item.job_id,
            attempt: build_item.attempt,
            decision: AdmitDecision::Admitted,
        }),
        10,
    );
    send_frame(
        &mut w_stream,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: build_item.request_id,
            job_id: build_item.job_id,
            attempt: build_item.attempt,
            epoch: build_item.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///tmp/image-build.sock".into(),
            },
        }),
        11,
    );
    let ready = shared_log.wait_ready(build_job, 3_000);
    assert!(ready.ready);
    assert_eq!(ready.state, JobState::Running);

    // Worker capacity reflects the active ImageBuild job (1000m CPU, 512 MiB RAM).
    let workers = sched.workers();
    assert_eq!(workers.len(), 1);
    assert_eq!(workers[0].active_jobs, 1);
    assert_eq!(workers[0].free_cpu_millis, 3000);
    assert_eq!(workers[0].free_memory_mib, 8192 - 512);

    // 2. ExitReport with non-zero receipt BlobId is persisted via append_exit_with_result
    //    and visible via query_job.
    let receipt_id = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0x77; 32],
    );
    send_frame(
        &mut w_stream,
        &WorkerMessage::ExitReport(ExitReport {
            lease_term: w_join.lease_term,
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id: build_item.job_id,
                reason: ExitReason::Exited,
                worker_id: w_join.worker_id,
                epoch: build_item.epoch,
                attempt: build_item.attempt,
                exit_code: 0,
                exited_at_unix_ms: now + 100,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            result: receipt_id,
        }),
        13,
    );
    assert_eq!(
        read_frame(&mut w_stream),
        WorkerMessage::ExitAck {
            job_id: build_item.job_id,
            attempt: build_item.attempt,
            epoch: build_item.epoch,
        }
    );
    let queried = shared_log.query_job(build_job);
    assert_eq!(queried.state, JobState::Exited);
    assert_eq!(queried.result, Some(receipt_id));
    assert_eq!(sched.total_reservations(), 0);
    let workers_after = sched.workers();
    assert_eq!(workers_after[0].active_jobs, 0);
    assert_eq!(workers_after[0].free_cpu_millis, 4000);
    assert_eq!(workers_after[0].free_memory_mib, 8192);

    // 3. A Moved exit for an ImageBuild job is recorded as Failed (-1, no result),
    //    acknowledged, and frees the job's capacity so a queued job that did not fit can place.
    let mut moved_build_req = build_req;
    moved_build_req.request_id = [0xF6; 16];
    moved_build_req.cpu_millis = 3500;
    moved_build_req.memory_mib = 6144;
    let moved_build_job = shared_log
        .append_create(None, moved_build_req, now)
        .expect("append moved ImageBuild create")
        .job_id;

    let moved_build_item = match read_frame(&mut w_stream) {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.items.len(), 1);
            batch.items[0].clone()
        }
        other => panic!("expected SpawnBatch for moved_build_job, got {other:?}"),
    };
    assert_eq!(moved_build_item.job_id, moved_build_job);
    send_frame(
        &mut w_stream,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: moved_build_item.request_id,
            job_id: moved_build_item.job_id,
            attempt: moved_build_item.attempt,
            decision: AdmitDecision::Admitted,
        }),
        14,
    );
    send_frame(
        &mut w_stream,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: moved_build_item.request_id,
            job_id: moved_build_item.job_id,
            attempt: moved_build_item.attempt,
            epoch: moved_build_item.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///tmp/image-build-moved.sock".into(),
            },
        }),
        15,
    );
    let moved_ready = shared_log.wait_ready(moved_build_job, 3_000);
    assert!(moved_ready.ready);
    assert_eq!(moved_ready.state, JobState::Running);

    // A 1000m job does not fit while moved_build_job holds 3500m of the 4000m worker.
    let waiting_job = shared_log
        .append_create(
            None,
            make_create([0xF7; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("append waiting job")
        .job_id;
    assert!(
        try_read_frame(&mut w_stream, Duration::from_millis(120)).is_none(),
        "waiting job must not fit while moved_build_job holds 3500m CPU"
    );

    send_frame(
        &mut w_stream,
        &WorkerMessage::ExitReport(ExitReport {
            lease_term: w_join.lease_term,
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id: moved_build_item.job_id,
                reason: ExitReason::Moved,
                worker_id: w_join.worker_id,
                epoch: moved_build_item.epoch,
                attempt: moved_build_item.attempt,
                exit_code: 0,
                exited_at_unix_ms: now + 150,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            result: receipt_id,
        }),
        16,
    );

    // Expect both ExitAck for moved_build_job and SpawnBatch for waiting_job (in either order).
    let mut got_ack = false;
    let mut waiting_item = None;
    for _ in 0..2 {
        match read_frame(&mut w_stream) {
            WorkerMessage::ExitAck {
                job_id,
                attempt,
                epoch,
            } => {
                assert_eq!(job_id, moved_build_item.job_id);
                assert_eq!(attempt, moved_build_item.attempt);
                assert_eq!(epoch, moved_build_item.epoch);
                got_ack = true;
            }
            WorkerMessage::SpawnBatch(batch) => {
                assert_eq!(batch.items.len(), 1);
                assert_eq!(batch.items[0].job_id, waiting_job);
                waiting_item = Some(batch.items[0].clone());
            }
            other => panic!("unexpected frame after Moved ImageBuild exit: {other:?}"),
        }
    }
    assert!(got_ack, "worker must receive ExitAck for Moved ImageBuild");
    let waiting_item = waiting_item.expect("waiting job must place once capacity is freed");

    let moved_status = shared_log.query_job(moved_build_job);
    assert_eq!(moved_status.state, JobState::Exited);
    let moved_exit = moved_status.exit.expect("moved exit record present");
    assert_eq!(moved_exit.reason, ExitReason::Failed);
    assert_eq!(moved_exit.exit_code, -1);
    assert_eq!(moved_status.result, None);

    // Finish waiting_job cleanly so capacity returns to full before the remaining checks.
    send_frame(
        &mut w_stream,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: waiting_item.request_id,
            job_id: waiting_item.job_id,
            attempt: waiting_item.attempt,
            decision: AdmitDecision::Admitted,
        }),
        17,
    );
    send_frame(
        &mut w_stream,
        &WorkerMessage::ExitReport(ExitReport {
            lease_term: w_join.lease_term,
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id: waiting_item.job_id,
                reason: ExitReason::Exited,
                worker_id: w_join.worker_id,
                epoch: waiting_item.epoch,
                attempt: waiting_item.attempt,
                exit_code: 0,
                exited_at_unix_ms: now + 200,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            result: BlobId::ZERO,
        }),
        18,
    );
    assert_eq!(
        read_frame(&mut w_stream),
        WorkerMessage::ExitAck {
            job_id: waiting_item.job_id,
            attempt: waiting_item.attempt,
            epoch: waiting_item.epoch,
        }
    );
    assert_eq!(sched.total_reservations(), 0);

    // 4. Invalid ImageBuild records (missing spec digest, manifest digest) are refused and
    //    never placed, without blocking a subsequent Sandbox.
    let mut no_spec_req = build_req;
    no_spec_req.request_id = [0xF2; 16];
    no_spec_req.spec_digest = [0u8; 32];
    let no_spec_job = shared_log
        .append_create(None, no_spec_req, now)
        .expect("append missing-spec ImageBuild")
        .job_id;

    let mut resume_req = build_req;
    resume_req.request_id = [0xF3; 16];
    resume_req.job_id = build_job;
    resume_req.flags = CreateFlags::new(
        CreateMode::Resume,
        JobTier::OnDemand,
        PreemptionOutcome::Terminate,
        false,
    );
    // A build is never stopped, so the log itself refuses to resume one.
    assert!(matches!(
        shared_log.append_create(None, resume_req, now),
        Err(rvisor_infra_log::LogError::ResumePreconditionFailed { job_id, .. }) if job_id == build_job
    ));

    let mut manifest_req = build_req;
    manifest_req.request_id = [0xF4; 16];
    manifest_req.manifest_digest = [0x99; 32];
    let manifest_job = shared_log
        .append_create(None, manifest_req, now)
        .expect("append manifest ImageBuild")
        .job_id;

    let sandbox_job = shared_log
        .append_create(
            None,
            make_create([0xF5; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("append Sandbox")
        .job_id;

    match read_frame(&mut w_stream) {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.items.len(), 1);
            assert_eq!(
                batch.items[0].job_id, sandbox_job,
                "only the valid Sandbox must be dispatched"
            );
        }
        other => panic!("expected SpawnBatch for sandbox_job, got {other:?}"),
    }
    assert!(
        try_read_frame(&mut w_stream, Duration::from_millis(120)).is_none(),
        "invalid ImageBuild jobs must NEVER be sent in a SpawnBatch"
    );

    for (job, req, expected_err) in [
        (
            no_spec_job,
            no_spec_req,
            SpawnBuildError::ImageBuildMissingSpec,
        ),
        (
            manifest_job,
            manifest_req,
            SpawnBuildError::ImageBuildManifestNotAllowed,
        ),
    ] {
        assert!(
            shared_log.placement(job).is_none(),
            "invalid ImageBuild {job:?} must never be placed"
        );
        assert_eq!(
            sched.refused_job_reason(job),
            Some(RefusalKind::InvalidJobRequest(expected_err))
        );
        assert_eq!(
            build_spawn_item(job, &req, Attempt(1), PlacementEpoch(1)),
            Err(expected_err)
        );
    }
}

#[test]
fn refuses_workflow_job_kind_by_name_without_spawning_or_blocking_sandboxes() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();
    let (mut w_stream, _w_join) = join_worker(
        sched.local_addr(),
        "compute-guard-worker-1",
        default_probe(HostArch::X86_64, false),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));
    let now = now_unix_ms();

    let mut refused = Vec::new();
    for (i, kind) in [JobKind::Workflow].into_iter().enumerate() {
        let mut req = make_create([0xE1 + i as u8; 16], JobTier::OnDemand, now + 60_000);
        req.kind = kind;
        let job = shared_log
            .append_create(None, req, now)
            .expect("append unsupported create")
            .job_id;
        refused.push((kind, job, req));
    }
    let sandbox_job = shared_log
        .append_create(
            None,
            make_create([0xE9; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("append Sandbox create")
        .job_id;

    match read_frame(&mut w_stream) {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.items.len(), 1);
            assert_eq!(batch.items[0].job_id, sandbox_job);
        }
        other => panic!("expected SpawnBatch for sandbox_job, got {other:?}"),
    }
    assert!(try_read_frame(&mut w_stream, Duration::from_millis(120)).is_none());
    assert_eq!(sched.unsupported_kind_refusals(), 1);
    for (kind, job, req) in refused {
        assert!(shared_log.placement(job).is_none());
        let refusal = sched.refused_job_reason(job).expect("refused by name");
        assert_eq!(refusal, RefusalKind::UnsupportedJobKind(kind));
        let name = format!("JobKind::{kind:?}");
        assert!(
            refusal.to_string().contains(&name),
            "{refusal} must name {name}"
        );
        let batch_res = sched.place_batch(&[BatchPlacementRequest::new(job, req)]);
        assert_eq!(batch_res.decisions[0].worker_id, None);
        assert_eq!(
            build_spawn_item(job, &req, Attempt(1), PlacementEpoch(1)),
            Err(SpawnBuildError::UnsupportedJobKind(
                UnsupportedJobKind::new(kind)
            ))
        );
    }
}

#[test]
fn vivid_function_is_refused_without_blocking_sandboxes() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();
    let (mut w_stream, _w_join) = join_worker(
        sched.local_addr(),
        "runtime-guard-worker-1",
        default_probe(HostArch::X86_64, false),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));
    let now = now_unix_ms();

    let mut vivid_req = make_create([0xD1; 16], JobTier::OnDemand, now + 60_000);
    vivid_req.kind = JobKind::Function;
    vivid_req.runtime = rvisor_protocol::JobRuntime::Vivid;
    let vivid_job = shared_log
        .append_create(None, vivid_req, now)
        .expect("append vivid create")
        .job_id;
    let sandbox_job = shared_log
        .append_create(
            None,
            make_create([0xD9; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("append Sandbox create")
        .job_id;

    match read_frame(&mut w_stream) {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.items.len(), 1);
            assert_eq!(batch.items[0].job_id, sandbox_job);
        }
        other => panic!("expected SpawnBatch for sandbox_job, got {other:?}"),
    }
    assert!(try_read_frame(&mut w_stream, Duration::from_millis(120)).is_none());
    assert_eq!(sched.unsupported_kind_refusals(), 0);
    assert!(shared_log.placement(vivid_job).is_none());
    let expected = SpawnBuildError::UnsupportedRuntime(rvisor_protocol::JobRuntime::Vivid);
    let refusal = sched
        .refused_job_reason(vivid_job)
        .expect("refused by name");
    assert_eq!(refusal, RefusalKind::InvalidJobRequest(expected));
    assert!(refusal.to_string().contains("`vivid`"), "{refusal}");
    let batch_res = sched.place_batch(&[BatchPlacementRequest::new(vivid_job, vivid_req)]);
    assert_eq!(batch_res.decisions[0].worker_id, None);
    assert_eq!(
        build_spawn_item(vivid_job, &vivid_req, Attempt(1), PlacementEpoch(1)),
        Err(expected)
    );
}

#[test]
fn vivid_cold_start_checks_the_session_when_membership_advertises_more() {
    place_vivid_with_disagreeing_session(false);
}

#[test]
fn vivid_restore_checks_the_session_when_membership_advertises_more() {
    place_vivid_with_disagreeing_session(true);
}

fn place_vivid_with_disagreeing_session(restore: bool) {
    use rvisor_infra_log::raft::{ClusterConfig, RaftConfig, WalDurability};
    use rvisor_infra_membership::{MembershipConfig, MembershipNode};
    use rvisor_infra_scheduler::MembershipBridgeConfig;

    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0")).unwrap();
    let probe = HostProbe {
        has_kvm: true,
        vivid: restore,
        ..default_probe(HostArch::X86_64, false)
    };
    let (mut direct, joined) = join_worker(sched.local_addr(), "worker", probe.clone());
    wait_for_worker_count(&sched, 1, Duration::from_secs(2));
    let capable = HostProbe {
        vivid: true,
        vivid_partial_restore: true,
        ..probe
    };
    let bound = MembershipNode::bind_ephemeral().unwrap();
    let cfg = RaftConfig::new(
        1,
        ClusterConfig::voters_only(vec![(1, bound.addr)]),
        WalDurability::InMemory,
        None,
    );
    let node =
        Arc::new(MembershipNode::spawn(MembershipConfig::default(), cfg, Some(bound)).unwrap());
    let deadline = Instant::now() + Duration::from_secs(5);
    while !node.is_leader() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    let rec = node
        .join(JoinRequest {
            identity: "worker".into(),
            listen_addr: sched.local_addr().to_string(),
            tunnel_addr: String::new(),
            min_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
            max_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
            probe: capable.clone(),
        })
        .unwrap()
        .record;
    assert_eq!(
        (rec.worker_id, rec.lease_term),
        (joined.worker_id, joined.lease_term)
    );
    sched
        .attach_membership_bridge(MembershipBridgeConfig::in_process(node))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while sched.membership_bridge_stats().unwrap().snapshots_synced == 0
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(sched.membership_bridge_stats().unwrap().snapshots_synced > 0);

    let now = now_unix_ms();
    let mut req = make_create([3; 16], JobTier::Spot, now + 60_000);
    req.runtime = rvisor_protocol::JobRuntime::Vivid;
    req.affinity_hint.worker_id = joined.worker_id;
    if restore {
        req.manifest_digest = [1; 32];
    }
    let log = sched.shared_log().unwrap();
    let id = log.append_create(None, req, now).unwrap().job_id;
    assert_eq!(
        sched
            .place_batch(&[BatchPlacementRequest::new(id, req)])
            .decisions[0]
            .worker_id,
        Some(joined.worker_id)
    );
    assert_eq!(
        try_read_frame(&mut direct, Duration::from_millis(200)),
        None
    );
    assert!(log.placement(id).is_none());

    let (mut other, other_join) = join_worker(sched.local_addr(), "capable", capable);
    let WorkerMessage::SpawnBatch(batch) = read_frame(&mut other) else {
        panic!("expected spawn on capable session")
    };
    let item = batch.items[0].clone();
    assert_eq!((item.job_id, item.runtime), (id, req.runtime));
    assert_eq!(matches!(item.source, SpawnSource::Manifest { .. }), restore);
    assert_eq!(log.placement(id).unwrap().worker_id, other_join.worker_id);
}

#[test]
fn vivid_sandbox_waits_for_capable_worker_and_cannot_report_a_checkpointed_move() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0")).unwrap();
    let log = sched.shared_log().unwrap();
    let probe = default_probe(HostArch::X86_64, false);
    let (_plain, plain) = join_worker(sched.local_addr(), "plain", probe.clone());
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));
    let now = now_unix_ms();
    let mut req = make_create([0xd8; 16], JobTier::Spot, now + 60_000);
    req.runtime = rvisor_protocol::JobRuntime::Vivid;
    req.affinity_hint.worker_id = plain.worker_id;
    let id = log.append_create(None, req, now).unwrap().job_id;
    assert_eq!(
        sched
            .place_batch(&[BatchPlacementRequest::new(id, req)])
            .decisions[0]
            .worker_id,
        None
    );
    let (mut worker, join) = join_worker(
        sched.local_addr(),
        "vivid",
        HostProbe {
            has_kvm: true,
            vivid: true,
            vivid_partial_restore: true,
            ..probe
        },
    );
    let WorkerMessage::SpawnBatch(batch) = read_frame(&mut worker) else {
        panic!("expected spawn");
    };
    let item = batch.items[0].clone();
    assert_eq!(item.job_id, id);
    assert_eq!(item.runtime, req.runtime);
    let manifest = BlobId::new(req.blob_tag, [42; 32]);
    send_frame(
        &mut worker,
        &WorkerMessage::ExitReport(ExitReport {
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id: id,
                worker_id: join.worker_id,
                epoch: item.epoch,
                attempt: item.attempt,
                exit_code: 0,
                reason: ExitReason::Moved,
                exited_at_unix_ms: now + 1,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            lease_term: join.lease_term,
            result: manifest,
        }),
        50,
    );
    assert_eq!(
        read_frame(&mut worker),
        WorkerMessage::ExitAck {
            job_id: id,
            attempt: item.attempt,
            epoch: item.epoch
        }
    );
    let status = log.query_job(id);
    let exit = status.exit.unwrap();
    assert_eq!((exit.reason, exit.exit_code), (ExitReason::Failed, -1));
    assert_eq!(status.last_snapshot, None);
    assert!(!log.manifest_owned(req.tenant_id, &manifest.digest));
}

#[test]
fn places_function_job_as_cold_boot_with_spec_and_tenant() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();
    let (mut w_stream, w_join) = join_worker(
        sched.local_addr(),
        "function-worker-1",
        default_probe(HostArch::X86_64, false),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));
    let now = now_unix_ms();

    let spec_digest = [0xAB; 32];
    let mut fn_req = make_create([0xEA; 16], JobTier::Spot, now + 60_000);
    fn_req.kind = JobKind::Function;
    fn_req.tenant_id = 4242;
    fn_req.spec_digest = spec_digest;
    fn_req.manifest_digest = [0u8; 32];
    let fn_job = shared_log
        .append_create(None, fn_req, now)
        .expect("append Function create")
        .job_id;

    let spawn_item = match read_frame(&mut w_stream) {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.lease_term, w_join.lease_term);
            assert_eq!(batch.items.len(), 1);
            batch.items[0].clone()
        }
        other => panic!("expected SpawnBatch for function job, got {other:?}"),
    };
    assert_eq!(spawn_item.job_id, fn_job);
    assert_eq!(spawn_item.tenant_id, 4242);
    assert_eq!(
        spawn_item.source,
        rvisor_protocol::SpawnSource::ColdBoot {
            spec: rvisor_protocol::BlobId::new(fn_req.blob_tag, spec_digest),
        }
    );
    assert!(sched.refused_job_reason(fn_job).is_none());
    assert_eq!(sched.unsupported_kind_refusals(), 0);
}
