#![forbid(unsafe_code)]

//! Acceptance tests for Package N1 (`rvisor-infra-log` single-node v0).

use rvisor_infra_log::{ExitOutcome, JobState, LogError, ShardLog};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, ExitReason, ExitRecord,
    HashAlgorithm, JobCreateRequest, JobId, JobKind, JobTier, LeaderTerm, PlacementEpoch,
    PlacementRecord, PreemptionOutcome, RECORD_VERSION, RequestId,
};

fn make_create_request(req_id: RequestId, deadline_unix_ms: u64) -> JobCreateRequest {
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: rvisor_protocol::JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: 42,
        request_id: req_id,
        manifest_digest: [0u8; 32],
        spec_digest: [0xAB; 32],
        cpu_millis: 1000,
        memory_mib: 512,
        deadline_unix_ms,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 7,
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

fn make_resume_request(
    req_id: RequestId,
    job_id: JobId,
    deadline_unix_ms: u64,
) -> JobCreateRequest {
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: rvisor_protocol::JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: 42,
        request_id: req_id,
        manifest_digest: [0xCD; 32],
        spec_digest: [0xAB; 32],
        cpu_millis: 1000,
        memory_mib: 512,
        deadline_unix_ms,
        flags: CreateFlags::new(
            CreateMode::Resume,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 7,
        affinity_hint: AffinityHint::default(),
        job_id,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    }
}

#[test]
fn n1_create_assigns_monotonic_job_id_and_deduplicates_retries() {
    let shard = 3;
    let term = LeaderTerm(1);
    let mut log = ShardLog::in_memory(shard, term);

    let req1 = make_create_request([0x01; 16], 5_000);
    let req2 = make_create_request([0x02; 16], 5_000);
    let req3 = make_create_request([0x03; 16], 6_000);

    let out1 = log.append_create(term, req1, 1_000).unwrap();
    let out2 = log.append_create(term, req2, 1_000).unwrap();
    let out3 = log.append_create(term, req3, 1_000).unwrap();

    assert!(!out1.deduplicated);
    assert!(!out2.deduplicated);
    assert!(!out3.deduplicated);
    assert_eq!(out1.job_id, JobId::new(shard, 1));
    assert_eq!(out2.job_id, JobId::new(shard, 2));
    assert_eq!(out3.job_id, JobId::new(shard, 3));
    assert!(out1.job_id.sequence < out2.job_id.sequence);
    assert!(out2.job_id.sequence < out3.job_id.sequence);

    // Retry req1 strictly before deadline and right at deadline -> exact same JobId,
    // without allocating a new sandbox.
    let retry_before = log.append_create(term, req1, 4_999).unwrap();
    assert!(retry_before.deduplicated);
    assert_eq!(retry_before.job_id, out1.job_id);
    assert_eq!(log.job_count(), 3);
    assert_eq!(log.next_sequence(), 4);

    let retry_at_deadline = log.append_create(term, req1, 5_000).unwrap();
    assert!(retry_at_deadline.deduplicated);
    assert_eq!(retry_at_deadline.job_id, out1.job_id);
    assert_eq!(log.job_count(), 3);

    // Retry req1 after its deadline -> refused cleanly, no new sandbox allocated.
    let err = log.append_create(term, req1, 5_001).unwrap_err();
    assert!(
        matches!(err, LogError::RequestExpired { .. }),
        "got: {err:?}"
    );
    assert_eq!(log.job_count(), 3);
    assert_eq!(log.next_sequence(), 4);
}

#[test]
fn n1_resume_prevents_concurrent_duplicate_live_job() {
    let shard = 5;
    let term = LeaderTerm(1);
    let mut log = ShardLog::in_memory(shard, term);

    // Create and place a sandbox so it is live.
    let created = log
        .append_create(term, make_create_request([0x10; 16], 10_000), 1_000)
        .unwrap();
    let sid = created.job_id;
    let placement = PlacementRecord::assigned(
        sid,
        101,
        Attempt(1),
        PlacementEpoch(1),
        0x1111,
        0x2222,
        1_000,
    );
    log.append_placement(term, placement).unwrap();

    // Resume while currently live -> rejected.
    let live_resume = make_resume_request([0x11; 16], sid, 10_000);
    for manifest_digest in [live_resume.manifest_digest, [0; 32]] {
        let request = JobCreateRequest {
            manifest_digest,
            ..live_resume
        };
        let err = log.append_create(term, request, 2_000).unwrap_err();
        assert!(
            matches!(err, LogError::JobAlreadyLive(id) if id == sid),
            "expected JobAlreadyLive, got: {err:?}"
        );
    }
    assert_eq!(log.job(sid).unwrap().state, JobState::Placed);

    // Record a stop for the current placement: the exit a resume comes back from.
    let exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: sid,
        reason: ExitReason::Moved,
        worker_id: 101,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 3_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    let exit_out = log.append_exit(term, exit).unwrap();
    assert!(matches!(
        exit_out,
        ExitOutcome::Recorded { exit_count: 1, .. }
    ));
    assert_eq!(log.job(sid).unwrap().state, JobState::Exited);
    assert_eq!(log.placement(sid), None);

    // Now resume succeeds and preserves the exact same JobId.
    let resumed = log
        .append_create(term, make_resume_request([0x12; 16], sid, 10_000), 4_000)
        .unwrap();
    assert!(!resumed.deduplicated);
    assert_eq!(resumed.job_id, sid);
    assert_eq!(log.job(sid).unwrap().state, JobState::Pending);
    assert_eq!(log.next_placement_epoch(sid), Some(PlacementEpoch(2)));

    // Re-placing the resumed sandbox advances epoch cleanly.
    let placement2 = PlacementRecord::assigned(
        sid,
        202,
        Attempt(1),
        PlacementEpoch(2),
        0x3333,
        0x4444,
        1_000,
    );
    log.append_placement(term, placement2).unwrap();
    assert_eq!(log.placement(sid), Some(placement2));

    // Concurrent second resume while resumed sandbox is live again -> rejected.
    let dup_resume = make_resume_request([0x13; 16], sid, 10_000);
    let err2 = log.append_create(term, dup_resume, 4_500).unwrap_err();
    assert!(matches!(err2, LogError::JobAlreadyLive(id) if id == sid));
}

#[test]
fn n1_placement_lookup_and_stale_leader_term_fencing() {
    let shard = 2;
    let term1 = LeaderTerm(1);
    let mut log = ShardLog::in_memory(shard, term1);

    let created = log
        .append_create(term1, make_create_request([0x20; 16], 10_000), 1_000)
        .unwrap();
    let sid = created.job_id;
    assert_eq!(log.placement(sid), None);

    let placement = PlacementRecord::assigned(
        sid,
        77,
        Attempt(2),
        PlacementEpoch(1),
        0xDEAD_BEEF,
        0xCAFE_BABE,
        1_000,
    );
    log.append_placement(term1, placement).unwrap();

    // O(1) placement lookup returns exact committed placement fields.
    let looked_up = log.placement(sid).expect("placement must be present");
    assert_eq!(looked_up.worker_id, 77);
    assert_eq!(looked_up.attempt, Attempt(2));
    assert_eq!(looked_up.epoch, PlacementEpoch(1));
    assert_eq!(looked_up.network_id, 0xDEAD_BEEF);
    assert_eq!(looked_up.egress_block, 0xCAFE_BABE);
    assert_eq!(looked_up, placement);

    // Advance the shard's LeaderTerm.
    let term2 = LeaderTerm(2);
    let aborted = log.advance_leader_term(term2).unwrap();
    assert!(aborted.is_empty());
    assert_eq!(log.leader_term(), term2);

    // Any subsequent append carrying the older LeaderTerm is rejected.
    let stale_create = log
        .append_create(term1, make_create_request([0x21; 16], 10_000), 2_000)
        .unwrap_err();
    assert!(matches!(
        stale_create,
        LogError::StaleLeaderTerm {
            current: LeaderTerm(2),
            got: LeaderTerm(1)
        }
    ));

    let stale_placement = log
        .append_placement(
            term1,
            PlacementRecord::assigned(sid, 88, Attempt(3), PlacementEpoch(2), 1, 2, 1_000),
        )
        .unwrap_err();
    assert!(matches!(
        stale_placement,
        LogError::StaleLeaderTerm {
            current: LeaderTerm(2),
            got: LeaderTerm(1)
        }
    ));

    let stale_exit = log
        .append_exit(
            term1,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: sid,
                reason: ExitReason::Exited,
                worker_id: 77,
                epoch: PlacementEpoch(1),
                attempt: Attempt(2),
                exit_code: 0,
                exited_at_unix_ms: 2_500,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap_err();
    assert!(matches!(
        stale_exit,
        LogError::StaleLeaderTerm {
            current: LeaderTerm(2),
            got: LeaderTerm(1)
        }
    ));

    // Appends at the current LeaderTerm succeed.
    let ok_create = log
        .append_create(term2, make_create_request([0x21; 16], 10_000), 2_000)
        .unwrap();
    assert_eq!(ok_create.job_id, JobId::new(shard, 2));
}

#[test]
fn n1_exit_accepted_only_for_current_placement_and_recorded_once() {
    let shard = 1;
    let term = LeaderTerm(1);
    let mut log = ShardLog::in_memory(shard, term);

    let sid = log
        .append_create(term, make_create_request([0x30; 16], 10_000), 1_000)
        .unwrap()
        .job_id;

    // Initial placement on worker 10 at epoch 1, then re-placed on worker 20 at epoch 2.
    log.append_placement(
        term,
        PlacementRecord::assigned(sid, 10, Attempt(1), PlacementEpoch(1), 1, 1, 1_000),
    )
    .unwrap();
    log.append_placement(
        term,
        PlacementRecord::assigned(sid, 20, Attempt(2), PlacementEpoch(2), 1, 2, 1_000),
    )
    .unwrap();

    // (1) Wrong worker_id, stale PlacementEpoch, or wrong Attempt -> rejected; sandbox stays live.
    let wrong_worker = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: sid,
        reason: ExitReason::Exited,
        worker_id: 99,
        epoch: PlacementEpoch(2),
        attempt: Attempt(2),
        exit_code: 1,
        exited_at_unix_ms: 2_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(matches!(
        log.append_exit(term, wrong_worker).unwrap_err(),
        LogError::StaleExit { .. }
    ));

    let stale_epoch = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: sid,
        reason: ExitReason::Exited,
        worker_id: 10,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 2_001,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(matches!(
        log.append_exit(term, stale_epoch).unwrap_err(),
        LogError::StaleExit { .. }
    ));

    let wrong_attempt = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: sid,
        reason: ExitReason::Exited,
        worker_id: 20,
        epoch: PlacementEpoch(2),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 2_002,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert!(matches!(
        log.append_exit(term, wrong_attempt).unwrap_err(),
        LogError::StaleExit { .. }
    ));

    // Sandbox must still be live on current placement.
    assert_eq!(log.job(sid).unwrap().state, JobState::Placed);
    assert_eq!(log.job(sid).unwrap().exit_count, 0);
    assert_eq!(log.placement(sid).unwrap().worker_id, 20);

    // (2) Exit matching current (worker_id, attempt, epoch) -> accepted and persisted.
    let valid_exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: sid,
        reason: ExitReason::Exited,
        worker_id: 20,
        epoch: PlacementEpoch(2),
        attempt: Attempt(2),
        exit_code: 0,
        exited_at_unix_ms: 3_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    let out1 = log.append_exit(term, valid_exit).unwrap();
    assert!(matches!(
        out1,
        ExitOutcome::Recorded {
            record,
            exit_count: 1,
            ..
        } if record == valid_exit
    ));
    let entry = log.job(sid).unwrap();
    assert_eq!(entry.state, JobState::Exited);
    assert_eq!(entry.last_exit, Some(valid_exit));
    assert_eq!(entry.exit_count, 1);
    assert_eq!(log.placement(sid), None);

    // (3) Commit the same ExitRecord a second (and third) time (outbox retry) ->
    //     deduplicated cleanly so exit is recorded exactly once (exit_count == 1).
    let log_idx_before_retry = log.log_index();
    let out2 = log.append_exit(term, valid_exit).unwrap();
    assert_eq!(
        out2,
        ExitOutcome::Deduplicated {
            record: valid_exit,
            exit_count: 1,
        }
    );
    let out3 = log.append_exit(term, valid_exit).unwrap();
    assert_eq!(
        out3,
        ExitOutcome::Deduplicated {
            record: valid_exit,
            exit_count: 1,
        }
    );
    assert_eq!(log.job(sid).unwrap().exit_count, 1);
    assert_eq!(log.log_index(), log_idx_before_retry);
}
