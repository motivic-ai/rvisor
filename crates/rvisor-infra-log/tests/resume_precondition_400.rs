#![forbid(unsafe_code)]

use std::time::Duration;

use rvisor_infra_log::rpc::ControlMessage;
use rvisor_infra_log::{
    CreateOutcome, ExitOutcome, JobState, LogClient, LogError, LogServer, ReadyReport,
    SHARD_SM_VERSION_V1, SHARD_SM_VERSION_V2, ShardLog, SharedShardLog,
};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, Digest, ExitReason,
    ExitRecord, HashAlgorithm, JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, LeaderTerm,
    PlacementEpoch, PlacementKind, PlacementRecord, PreemptionOutcome, RECORD_VERSION, RequestId,
    ShardId,
};

fn create_req(req_id: RequestId, manifest: Digest) -> JobCreateRequest {
    JobCreateRequest {
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: 1,
        request_id: req_id,
        manifest_digest: manifest,
        spec_digest: [0x11; 32],
        cpu_millis: 1000,
        memory_mib: 512,
        deadline_unix_ms: 100_000,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Stop,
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

fn resume_req(
    job_id: JobId,
    req_id: RequestId,
    manifest: Digest,
    expected_incarnation: u64,
    require_stopped: bool,
) -> JobCreateRequest {
    JobCreateRequest {
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: 1,
        request_id: req_id,
        manifest_digest: manifest,
        spec_digest: [0x11; 32],
        cpu_millis: 1000,
        memory_mib: 512,
        deadline_unix_ms: 100_000,
        flags: CreateFlags::new(
            CreateMode::Resume,
            JobTier::OnDemand,
            PreemptionOutcome::Stop,
            false,
        )
        .with_resume_require_stopped(require_stopped),
        policy_id: 0,
        affinity_hint: AffinityHint::default(),
        job_id,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    }
}

fn place_and_stop(
    log: &mut ShardLog,
    term: LeaderTerm,
    job_id: JobId,
    epoch: u64,
    manifest: Digest,
) {
    let placement = PlacementRecord {
        record_version: RECORD_VERSION,
        kind: PlacementKind::Assigned,
        job_id,
        worker_id: 7,
        attempt: Attempt(1),
        epoch: PlacementEpoch(epoch),
        network_id: 0,
        egress_block: 0,
        placed_at_unix_ms: 0,
    };
    log.append_placement(term, placement).unwrap();
    let incarnation = log.job(job_id).unwrap().incarnation;
    log.record_manifest_owner(term, job_id, manifest, incarnation)
        .unwrap();
    let stop_exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        worker_id: 7,
        attempt: Attempt(1),
        epoch: PlacementEpoch(epoch),
        exit_code: 0,
        reason: ExitReason::Moved,
        exited_at_unix_ms: 2_000 + epoch,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(matches!(
        log.append_exit(term, stop_exit).unwrap(),
        ExitOutcome::Recorded { .. }
    ));
}

#[test]
fn delayed_resume_after_cancel_is_rejected_without_reviving_job() {
    let shard: ShardId = 0;
    let term = LeaderTerm(1);
    let mut log = ShardLog::in_memory(shard, term);
    let m1 = [0xA1; 32];

    let created = log
        .append_create(term, create_req([0x01; 16], [0u8; 32]), 1_000)
        .unwrap();
    let job_id = created.job_id;
    place_and_stop(&mut log, term, job_id, 1, m1);

    // Cancel the stopped job (commits terminal Killed exit).
    let cancel = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        worker_id: 7,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        exit_code: 0,
        reason: ExitReason::Killed,
        exited_at_unix_ms: 3_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(matches!(
        log.append_exit(term, cancel).unwrap(),
        ExitOutcome::Recorded { .. }
    ));
    let index_before = log.log_index();

    // Delayed resume prepared while the job was stopped carries require_stopped + expected_incarnation=1.
    let err = log
        .append_create(term, resume_req(job_id, [0x02; 16], m1, 1, true), 4_000)
        .expect_err("delayed resume must not revive a cancelled job");
    assert!(
        matches!(
            err,
            LogError::ResumePreconditionFailed {
                job_id: jid,
                expected_incarnation: 1,
                actual_incarnation: 1,
                last_exit_reason: Some(ExitReason::Killed),
            } if jid == job_id
        ),
        "unexpected error: {err:?}"
    );

    // Job state and log index must be completely untouched.
    assert_eq!(log.log_index(), index_before);
    let entry = log.job(job_id).unwrap();
    assert_eq!(entry.state, JobState::Exited);
    assert_eq!(entry.incarnation, 1);
    assert_eq!(entry.last_exit.unwrap().reason, ExitReason::Killed);
}

#[test]
fn stale_delayed_resume_cannot_roll_back_to_older_snapshot_and_winner_retry_dedups() {
    let shard: ShardId = 0;
    let term = LeaderTerm(1);
    let mut log = ShardLog::in_memory(shard, term);
    let m1 = [0xA1; 32];
    let m2 = [0xB2; 32];

    let job_id = log
        .append_create(term, create_req([0x01; 16], [0u8; 32]), 1_000)
        .unwrap()
        .job_id;
    place_and_stop(&mut log, term, job_id, 1, m1);

    // Winning resume at incarnation 1 -> advances job to incarnation 2.
    let winner_req = resume_req(job_id, [0x10; 16], m1, 1, true);
    let won = log.append_create(term, winner_req, 3_000).unwrap();
    assert!(!won.deduplicated);
    assert_eq!(log.job(job_id).unwrap().incarnation, 2);

    // Idempotent retry of the winning resume MUST still return deduplicated: true even though
    // incarnation is now 2 and the job is live!
    let retry_while_live = log.append_create(term, winner_req, 3_100).unwrap();
    assert_eq!(
        retry_while_live,
        CreateOutcome {
            job_id,
            deduplicated: true,
            log_index: log.log_index(),
        }
    );

    // Job runs at epoch 2 and stops cleanly with newer snapshot M2.
    place_and_stop(&mut log, term, job_id, 2, m2);
    assert_eq!(log.job(job_id).unwrap().last_snapshot, Some(m2));
    assert_eq!(log.job(job_id).unwrap().incarnation, 2);

    // Retry of the winning resume STILL deduplicates after stop at M2.
    let retry_after_stop = log.append_create(term, winner_req, 3_500).unwrap();
    assert!(retry_after_stop.deduplicated);

    // Stale delayed resume carrying expected_incarnation=1 and older manifest M1 is REJECTED.
    let index_before = log.log_index();
    let stale_req = resume_req(job_id, [0x20; 16], m1, 1, true);
    let err = log
        .append_create(term, stale_req, 4_000)
        .expect_err("stale resume must not roll job back to M1");
    assert!(
        matches!(
            err,
            LogError::ResumePreconditionFailed {
                job_id: jid,
                expected_incarnation: 1,
                actual_incarnation: 2,
                last_exit_reason: Some(ExitReason::Moved),
            } if jid == job_id
        ),
        "unexpected error: {err:?}"
    );
    assert_eq!(log.log_index(), index_before);
    let entry = log.job(job_id).unwrap();
    assert_eq!(entry.state, JobState::Exited);
    assert_eq!(entry.incarnation, 2);
    assert_eq!(entry.last_snapshot, Some(m2));

    // A fresh resume with expected_incarnation=2 and M2 succeeds.
    let fresh_req = resume_req(job_id, [0x30; 16], m2, 2, true);
    let ok = log.append_create(term, fresh_req, 4_500).unwrap();
    assert!(!ok.deduplicated);
    assert_eq!(log.job(job_id).unwrap().incarnation, 3);
    assert_eq!(log.job(job_id).unwrap().create_request.manifest_digest, m2);
}

fn exit_record(job_id: JobId, epoch: u64, reason: ExitReason) -> ExitRecord {
    ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        worker_id: 7,
        attempt: Attempt(1),
        epoch: PlacementEpoch(epoch),
        exit_code: 0,
        reason,
        exited_at_unix_ms: 3_000 + epoch,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    }
}

fn place(log: &mut ShardLog, term: LeaderTerm, job_id: JobId, epoch: u64) {
    let placement = PlacementRecord {
        record_version: RECORD_VERSION,
        kind: PlacementKind::Assigned,
        job_id,
        worker_id: 7,
        attempt: Attempt(1),
        epoch: PlacementEpoch(epoch),
        network_id: 0,
        egress_block: 0,
        placed_at_unix_ms: 0,
    };
    log.append_placement(term, placement).unwrap();
}

fn refused_as_not_stopped(
    log: &mut ShardLog,
    term: LeaderTerm,
    request: JobCreateRequest,
    reason: ExitReason,
) {
    let job_id = request.job_id;
    let index_before = log.log_index();
    let incarnation = log.job(job_id).unwrap().incarnation;
    let err = log
        .append_create(term, request, 4_000)
        .expect_err("a job whose last exit is not a stop must not be resumed");
    assert!(
        matches!(
            err,
            LogError::ResumePreconditionFailed {
                job_id: refused,
                expected_incarnation,
                actual_incarnation,
                last_exit_reason: Some(last),
            } if refused == job_id
                && expected_incarnation == request.expected_incarnation
                && actual_incarnation == incarnation
                && last == reason
        ),
        "unexpected error: {err:?}"
    );
    assert_eq!(log.log_index(), index_before);
    let entry = log.job(job_id).unwrap();
    assert_eq!(entry.state, JobState::Exited);
    assert_eq!(entry.incarnation, incarnation);
    assert_eq!(entry.last_exit.unwrap().reason, reason);
}

/// Only a stop is resumed. Any other exit is final for the job's id, whatever the request
/// asks for or leaves out, with or without a manifest, and at either state machine version:
/// a shard of several voters starts at version 1 and stays there until its first stop.
#[test]
fn a_resume_of_a_terminal_job_is_refused_whatever_the_request_says() {
    let term = LeaderTerm(1);
    let m1 = [0xC3; 32];

    for (n, (version, reason)) in [SHARD_SM_VERSION_V1, SHARD_SM_VERSION_V2]
        .into_iter()
        .flat_map(|version| {
            [
                ExitReason::Exited,
                ExitReason::Signaled,
                ExitReason::Killed,
                ExitReason::Failed,
            ]
            .map(|reason| (version, reason))
        })
        .enumerate()
    {
        let mut log = ShardLog::in_memory_with_version(0, term, version);
        let job_id = log
            .append_create(term, create_req([0x01; 16], [0u8; 32]), 1_000)
            .unwrap()
            .job_id;
        place(&mut log, term, job_id, 1);
        if version >= SHARD_SM_VERSION_V2 {
            log.record_manifest_owner(term, job_id, m1, 1).unwrap();
        }
        log.append_exit(term, exit_record(job_id, 1, reason))
            .unwrap();

        let n = n as u8;
        for (i, (manifest, incarnation, flag)) in [
            ([0u8; 32], 0, false),
            (m1, 0, false),
            (m1, 1, false),
            (m1, 1, true),
            ([0u8; 32], 0, true),
        ]
        .into_iter()
        .enumerate()
        {
            let req = resume_req(
                job_id,
                [0x40 + 8 * n + i as u8; 16],
                manifest,
                incarnation,
                flag,
            );
            refused_as_not_stopped(&mut log, term, req, reason);
        }
    }

    // A stopped job that was cancelled is terminal too: this request used to revive it.
    let mut log = ShardLog::in_memory(0, term);
    let job_id = log
        .append_create(term, create_req([0x01; 16], [0u8; 32]), 1_000)
        .unwrap()
        .job_id;
    place_and_stop(&mut log, term, job_id, 1, m1);
    log.append_exit(term, exit_record(job_id, 1, ExitReason::Killed))
        .unwrap();
    refused_as_not_stopped(
        &mut log,
        term,
        resume_req(job_id, [0x02; 16], m1, 0, false),
        ExitReason::Killed,
    );
}

/// A stop is resumed by a request that states no precondition, and a retry of that request
/// keeps its answer after the resumed job has ended for good.
#[test]
fn a_stopped_job_resumes_and_a_retry_of_the_accepted_resume_outlives_a_later_terminal_exit() {
    let term = LeaderTerm(1);
    let mut m1 = [0; 32];
    m1[31] = 0xC3;
    let mut log = ShardLog::in_memory(0, term);
    let job_id = log
        .append_create(term, create_req([0x01; 16], [0u8; 32]), 1_000)
        .unwrap()
        .job_id;
    place_and_stop(&mut log, term, job_id, 1, m1);

    let accepted = resume_req(job_id, [0x02; 16], m1, 0, false);
    let index = log.log_index();
    let stopped = log.job(job_id).unwrap().clone();
    for (incarnation, flag) in [(0, false), (0, true), (1, false), (1, true)] {
        let missing = resume_req(job_id, accepted.request_id, [0; 32], incarnation, flag);
        let err = log.append_create(term, missing, 3_000).unwrap_err();
        assert!(
            matches!(err, LogError::ResumeMissingManifest(id) if id == job_id),
            "{err}"
        );
        assert_eq!(log.log_index(), index);
        assert_eq!(log.job(job_id), Some(&stopped));
    }
    let ok = log.append_create(term, accepted, 3_000).unwrap();
    assert!(!ok.deduplicated);
    assert_eq!(log.job(job_id).unwrap().incarnation, 2);

    place(&mut log, term, job_id, 2);
    log.append_exit(term, exit_record(job_id, 2, ExitReason::Killed))
        .unwrap();

    let index = log.log_index();
    for manifest_digest in [m1, [0; 32]] {
        let retry = JobCreateRequest {
            manifest_digest,
            ..accepted
        };
        assert_eq!(
            log.append_create(term, retry, 3_500).unwrap(),
            CreateOutcome {
                job_id,
                deduplicated: true,
                log_index: index
            }
        );
    }
    assert_eq!(log.job(job_id).unwrap().state, JobState::Exited);
    assert_eq!(log.job(job_id).unwrap().incarnation, 2);

    refused_as_not_stopped(
        &mut log,
        term,
        resume_req(job_id, [0x03; 16], m1, 0, false),
        ExitReason::Killed,
    );
}

#[test]
fn resume_checks_live_state_and_kind_before_tenant() {
    let term = LeaderTerm(1);
    let mut log = ShardLog::in_memory(0, term);
    let job_id = log
        .append_create(term, create_req([1; 16], [0; 32]), 1_000)
        .unwrap()
        .job_id;
    place(&mut log, term, job_id, 1);
    let shared = SharedShardLog::new(log);
    shared.report_ready(ReadyReport {
        job_id,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        ready: true,
        control_endpoint: String::new(),
        error_code: 0,
        error_message: String::new(),
    });
    assert_eq!(shared.query_job(job_id).state, JobState::Running);
    let foreign = JobCreateRequest {
        tenant_id: 2,
        ..resume_req(job_id, [2; 16], [0xA1; 32], 1, true)
    };
    let err = shared
        .append_create(Some(term), foreign, 2_000)
        .unwrap_err();
    assert!(
        matches!(err, LogError::JobAlreadyLive(id) if id == job_id),
        "{err}"
    );
    shared
        .append_exit(term, exit_record(job_id, 1, ExitReason::Moved))
        .unwrap();
    let wrong_kind = JobCreateRequest {
        kind: JobKind::Function,
        ..foreign
    };
    let err = shared
        .append_create(Some(term), wrong_kind, 3_000)
        .unwrap_err();
    assert!(
        matches!(err, LogError::JobKindMismatch { job_id: id, expected: JobKind::Sandbox, got: JobKind::Function } if id == job_id),
        "{err}"
    );
}

#[test]
fn direct_resume_refuses_a_tenant_change_and_replays_the_accepted_request_id() {
    let term = LeaderTerm(1);
    let mut log = ShardLog::in_memory(0, term);
    let create = JobCreateRequest {
        tenant_id: 12345,
        ..create_req([1; 16], [0; 32])
    };
    let job_id = log.append_create(term, create, 1_000).unwrap().job_id;
    let manifest = [0xA1; 32];
    place_and_stop(&mut log, term, job_id, 1, manifest);
    let index = log.log_index();
    let stopped = log.job(job_id).unwrap().clone();
    let foreign = JobCreateRequest {
        tenant_id: 67890,
        ..resume_req(job_id, [2; 16], manifest, 1, true)
    };
    let err = log.append_create(term, foreign, 3_000).unwrap_err();
    assert!(
        matches!(err, LogError::ResumeTenantMismatch(id) if id == job_id),
        "{err}"
    );
    assert_eq!(
        err.to_string(),
        format!("resume precondition failed for {job_id}: job belongs to another tenant")
    );
    assert_eq!(log.log_index(), index);
    assert_eq!(log.job(job_id), Some(&stopped));
    for also_wrong in [
        JobCreateRequest {
            expected_incarnation: 7,
            ..foreign
        },
        JobCreateRequest {
            manifest_digest: [0; 32],
            ..foreign
        },
    ] {
        let err = log.append_create(term, also_wrong, 3_000).unwrap_err();
        assert!(
            matches!(err, LogError::ResumeTenantMismatch(id) if id == job_id),
            "{err}"
        );
    }

    let own = JobCreateRequest {
        tenant_id: create.tenant_id,
        ..foreign
    };
    let accepted = log.append_create(term, own, 3_000).unwrap();
    assert_eq!(
        accepted,
        CreateOutcome {
            job_id,
            log_index: index + 1,
            deduplicated: false
        }
    );
    assert_eq!(
        log.append_create(term, foreign, 3_000).unwrap(),
        CreateOutcome {
            deduplicated: true,
            ..accepted
        }
    );
    assert_eq!(log.log_index(), accepted.log_index);
    assert_eq!(
        log.job(job_id).unwrap().create_request.tenant_id,
        create.tenant_id
    );
}

#[test]
fn group_commit_refuses_a_missing_resume_manifest_without_consuming_the_request_id() {
    let term = LeaderTerm(1);
    let mut log = ShardLog::in_memory(0, term);
    let job_id = log
        .append_create(term, create_req([1; 16], [0; 32]), 1_000)
        .unwrap()
        .job_id;
    let manifest = [0xA1; 32];
    place_and_stop(&mut log, term, job_id, 1, manifest);
    let shared = SharedShardLog::new(log);
    let index = shared.ping().2;
    let stopped = shared.query_job(job_id);
    let missing = resume_req(job_id, [2; 16], [0; 32], 1, true);
    let append = |req| shared.append_create(Some(term), req, 3_000);
    let err = append(missing).unwrap_err();
    assert!(
        matches!(err, LogError::ResumeMissingManifest(id) if id == job_id),
        "{err}"
    );
    assert_eq!(shared.ping().2, index);
    assert_eq!(shared.query_job(job_id), stopped);

    let own = JobCreateRequest {
        manifest_digest: manifest,
        ..missing
    };
    let foreign = JobCreateRequest {
        tenant_id: own.tenant_id + 1,
        ..own
    };
    let err = append(foreign).unwrap_err();
    assert!(
        matches!(err, LogError::ResumeTenantMismatch(id) if id == job_id),
        "{err}"
    );
    assert_eq!(shared.ping().2, index);
    assert_eq!(shared.query_job(job_id), stopped);

    let accepted = append(own).unwrap();
    assert_eq!(
        accepted,
        CreateOutcome {
            job_id,
            deduplicated: false,
            log_index: index + 1
        }
    );
    for replay in [missing, foreign] {
        assert_eq!(
            append(replay).unwrap(),
            CreateOutcome {
                deduplicated: true,
                ..accepted
            }
        );
    }
    assert_eq!(shared.ping().2, accepted.log_index);
    let resumed = shared.query_job(job_id);
    assert_eq!(resumed.incarnation, 2);
    assert_eq!(resumed.create_request.unwrap().manifest_digest, manifest);
    assert_eq!(resumed.create_request.unwrap().tenant_id, own.tenant_id);
}

#[test]
fn remote_log_client_exposes_incarnation_and_preserves_precondition_error() {
    let shard: ShardId = 0;
    let term = LeaderTerm(1);
    let shared = SharedShardLog::new(ShardLog::in_memory(shard, term));
    let mut server = LogServer::bind("127.0.0.1:0", shared.clone()).unwrap();
    let addr = server.local_addr();
    let mut client = LogClient::connect(addr, Duration::from_secs(2)).unwrap();

    let m1 = [0xD4; 32];
    let job_id = client
        .append_create(None, create_req([0x01; 16], [0u8; 32]), 1_000)
        .unwrap()
        .unwrap()
        .job_id;
    let q1 = client.query_job(job_id).unwrap();
    assert!(q1.found);
    assert_eq!(q1.incarnation, 1);

    // Place, stop, and cancel via client.
    client
        .append_placement(
            term,
            PlacementRecord {
                record_version: RECORD_VERSION,
                kind: PlacementKind::Assigned,
                job_id,
                worker_id: 7,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                network_id: 0,
                egress_block: 0,
                placed_at_unix_ms: 0,
            },
        )
        .unwrap()
        .unwrap();
    client
        .record_manifest_owner(job_id, m1, 1)
        .unwrap()
        .unwrap();
    client
        .append_exit(
            term,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                worker_id: 7,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                exit_code: 0,
                reason: ExitReason::Moved,
                exited_at_unix_ms: 1_200,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap()
        .unwrap();
    client
        .append_exit(
            term,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                worker_id: 7,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                exit_code: 0,
                reason: ExitReason::Killed,
                exited_at_unix_ms: 1_300,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap()
        .unwrap();

    let err_msg = client
        .append_create(None, resume_req(job_id, [0x02; 16], m1, 1, true), 2_000)
        .unwrap()
        .expect_err("remote append_create must surface resume precondition failure");
    assert!(
        err_msg.starts_with("resume precondition failed for job-0000000000000001:"),
        "unexpected remote error: {err_msg}"
    );
    assert!(
        err_msg.contains("Killed"),
        "error should mention exit reason: {err_msg}"
    );

    // Verify QueryJobReply wire round-trip with incarnation != 0 both with and without last_snapshot.
    for (last_snapshot, last_snapshot_incarnation) in [(None, 0), (Some(m1), 2)] {
        let msg = ControlMessage::QueryJobReply {
            found: true,
            job_id,
            state: JobState::Exited,
            create_request: Some(create_req([0x01; 16], [0u8; 32])),
            placement: None,
            ready: false,
            control_endpoint: String::new(),
            failed_code: 0,
            failed_message: String::new(),
            exit: None,
            exit_count: 1,
            last_snapshot,
            last_snapshot_incarnation,
            incarnation: 3,
            result: None,
        };
        let frame = msg.encode_frame(99).unwrap();
        let (_, decoded) = ControlMessage::decode_frame(&frame).unwrap();
        assert_eq!(decoded, msg);
    }

    drop(client);
    server.shutdown();
}
