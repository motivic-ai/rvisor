use super::*;
use rvisor_protocol::{Attempt, RECORD_VERSION};

type ExitResultCase = (
    &'static str,
    JobKind,
    ExitReason,
    Option<BlobId>,
    Result<(), ExitResultError>,
);

fn exit_result_cases() -> Vec<ExitResultCase> {
    let valid = BlobId::new(SNAPSHOT_MANIFEST_BLOB_TAG, [0x11; 32]);
    let zero_id = BlobId::ZERO;
    let reserved_high = BlobId::new(BlobTag(0x91), [0x22; 32]);
    let reserved_low = BlobId::new(BlobTag(0x11), [0x23; 32]);
    let unknown_alg_zero = BlobId::new(BlobTag(0x80), [0x24; 32]);
    let unknown_alg_nine = BlobId::new(BlobTag(9), [0x25; 32]);
    let unknown_alg_index = BlobId::new(BlobTag(0x89), [0x26; 32]);
    let data_class = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
        [0x27; 32],
    );
    let zero_digest = BlobId::new(SNAPSHOT_MANIFEST_BLOB_TAG, [0u8; 32]);

    vec![
        (
            "sandbox moved none",
            JobKind::Sandbox,
            ExitReason::Moved,
            None,
            Ok(()),
        ),
        (
            "sandbox killed none",
            JobKind::Sandbox,
            ExitReason::Killed,
            None,
            Ok(()),
        ),
        (
            "sandbox exited none",
            JobKind::Sandbox,
            ExitReason::Exited,
            None,
            Ok(()),
        ),
        (
            "image build exited none",
            JobKind::ImageBuild,
            ExitReason::Exited,
            None,
            Ok(()),
        ),
        (
            "sandbox moved valid",
            JobKind::Sandbox,
            ExitReason::Moved,
            Some(valid),
            Ok(()),
        ),
        (
            "function moved valid",
            JobKind::Function,
            ExitReason::Moved,
            Some(valid),
            Ok(()),
        ),
        (
            "workflow moved valid",
            JobKind::Workflow,
            ExitReason::Moved,
            Some(valid),
            Ok(()),
        ),
        (
            "image build exited valid",
            JobKind::ImageBuild,
            ExitReason::Exited,
            Some(valid),
            Ok(()),
        ),
        (
            "image build killed valid",
            JobKind::ImageBuild,
            ExitReason::Killed,
            Some(valid),
            Ok(()),
        ),
        (
            "image build failed valid",
            JobKind::ImageBuild,
            ExitReason::Failed,
            Some(valid),
            Ok(()),
        ),
        (
            "image build signaled valid",
            JobKind::ImageBuild,
            ExitReason::Signaled,
            Some(valid),
            Ok(()),
        ),
        (
            "image build moved valid",
            JobKind::ImageBuild,
            ExitReason::Moved,
            Some(valid),
            Ok(()),
        ),
        (
            "sandbox exited valid rejected",
            JobKind::Sandbox,
            ExitReason::Exited,
            Some(valid),
            Err(ExitResultError::Unexpected {
                kind: JobKind::Sandbox,
                reason: ExitReason::Exited,
            }),
        ),
        (
            "sandbox killed valid rejected",
            JobKind::Sandbox,
            ExitReason::Killed,
            Some(valid),
            Err(ExitResultError::Unexpected {
                kind: JobKind::Sandbox,
                reason: ExitReason::Killed,
            }),
        ),
        (
            "sandbox failed valid rejected",
            JobKind::Sandbox,
            ExitReason::Failed,
            Some(valid),
            Err(ExitResultError::Unexpected {
                kind: JobKind::Sandbox,
                reason: ExitReason::Failed,
            }),
        ),
        (
            "sandbox signaled valid rejected",
            JobKind::Sandbox,
            ExitReason::Signaled,
            Some(valid),
            Err(ExitResultError::Unexpected {
                kind: JobKind::Sandbox,
                reason: ExitReason::Signaled,
            }),
        ),
        (
            "function killed valid rejected",
            JobKind::Function,
            ExitReason::Killed,
            Some(valid),
            Err(ExitResultError::Unexpected {
                kind: JobKind::Function,
                reason: ExitReason::Killed,
            }),
        ),
        (
            "workflow failed valid rejected",
            JobKind::Workflow,
            ExitReason::Failed,
            Some(valid),
            Err(ExitResultError::Unexpected {
                kind: JobKind::Workflow,
                reason: ExitReason::Failed,
            }),
        ),
        (
            "zero id on sandbox moved",
            JobKind::Sandbox,
            ExitReason::Moved,
            Some(zero_id),
            Err(ExitResultError::Wire(WireError::InvalidField(
                "exit.result must be non-zero",
            ))),
        ),
        (
            "zero id on image build",
            JobKind::ImageBuild,
            ExitReason::Exited,
            Some(zero_id),
            Err(ExitResultError::Wire(WireError::InvalidField(
                "exit.result must be non-zero",
            ))),
        ),
        (
            "reserved bits 0x91 on sandbox moved",
            JobKind::Sandbox,
            ExitReason::Moved,
            Some(reserved_high),
            Err(ExitResultError::Wire(WireError::NonZeroReserved(
                "blob_tag",
            ))),
        ),
        (
            "reserved bits 0x11 on image build",
            JobKind::ImageBuild,
            ExitReason::Exited,
            Some(reserved_low),
            Err(ExitResultError::Wire(WireError::NonZeroReserved(
                "blob_tag",
            ))),
        ),
        (
            "unknown algorithm 0 on sandbox moved",
            JobKind::Sandbox,
            ExitReason::Moved,
            Some(unknown_alg_zero),
            Err(ExitResultError::Wire(WireError::InvalidDiscriminant {
                field: "blob_tag.algorithm",
                value: 0,
            })),
        ),
        (
            "unknown algorithm 9 on sandbox moved",
            JobKind::Sandbox,
            ExitReason::Moved,
            Some(unknown_alg_nine),
            Err(ExitResultError::Wire(WireError::InvalidDiscriminant {
                field: "blob_tag.algorithm",
                value: 9,
            })),
        ),
        (
            "unknown algorithm 9 with index bit on image build",
            JobKind::ImageBuild,
            ExitReason::Exited,
            Some(unknown_alg_index),
            Err(ExitResultError::Wire(WireError::InvalidDiscriminant {
                field: "blob_tag.algorithm",
                value: 9,
            })),
        ),
        (
            "wrong class (data) on sandbox moved",
            JobKind::Sandbox,
            ExitReason::Moved,
            Some(data_class),
            Err(ExitResultError::Wire(WireError::InvalidField(
                "exit.result must be a sha256 index blob",
            ))),
        ),
        (
            "wrong class (data) on image build",
            JobKind::ImageBuild,
            ExitReason::Exited,
            Some(data_class),
            Err(ExitResultError::Wire(WireError::InvalidField(
                "exit.result must be a sha256 index blob",
            ))),
        ),
        (
            "zero digest on sandbox moved",
            JobKind::Sandbox,
            ExitReason::Moved,
            Some(zero_digest),
            Err(ExitResultError::Wire(WireError::InvalidField(
                "exit.result digest must be non-zero",
            ))),
        ),
        (
            "zero digest on image build",
            JobKind::ImageBuild,
            ExitReason::Exited,
            Some(zero_digest),
            Err(ExitResultError::Wire(WireError::InvalidField(
                "exit.result digest must be non-zero",
            ))),
        ),
    ]
}

fn test_create_request(kind: JobKind, seed: u8) -> JobCreateRequest {
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: SNAPSHOT_MANIFEST_BLOB_TAG,
        kind,
        runtime: rvisor_protocol::JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: 1,
        request_id: [seed; 16],
        manifest_digest: [0u8; 32],
        spec_digest: [0xaa; 32],
        cpu_millis: 500,
        memory_mib: 256,
        deadline_unix_ms: 60_000,
        flags: rvisor_protocol::CreateFlags::new(
            CreateMode::Create,
            rvisor_protocol::JobTier::OnDemand,
            rvisor_protocol::PreemptionOutcome::Terminate,
            false,
        ),
        policy_id: 0,
        affinity_hint: rvisor_protocol::AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    }
}

fn check_private_network_sequence_limit(
    append: impl Fn(&mut ShardLog, JobCreateRequest) -> Result<CreateOutcome, LogError>,
) {
    let term = LeaderTerm(1);
    let mut log = ShardLog::in_memory(3, term);
    let limit = 1 << JobId::PRIVATE_NETWORK_SEQUENCE_BITS;
    log.next_sequence = limit - 1;
    let create = test_create_request(JobKind::Sandbox, 1);
    let job_id = append(&mut log, create).unwrap().job_id;
    assert_eq!(job_id, JobId::new(3, limit - 1));
    let before = log.encode_snapshot().unwrap();
    let refused = test_create_request(JobKind::Sandbox, 2);
    assert!(matches!(
        append(&mut log, refused),
        Err(LogError::CounterOverflow("job_sequence"))
    ));
    assert_eq!(log.encode_snapshot().unwrap(), before);
    assert!(append(&mut log, create).unwrap().deduplicated);

    log.append_placement(
        term,
        PlacementRecord::assigned(job_id, 10, Attempt(1), PlacementEpoch(1), 0, 0, 1_000),
    )
    .unwrap();
    log.append_exit(
        term,
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            worker_id: 10,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            reason: ExitReason::Moved,
            exited_at_unix_ms: 2_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
    )
    .unwrap();
    let mut resume = refused;
    resume.flags = rvisor_protocol::CreateFlags::new(
        CreateMode::Resume,
        rvisor_protocol::JobTier::OnDemand,
        rvisor_protocol::PreemptionOutcome::Move,
        false,
    );
    resume.job_id = job_id;
    resume.manifest_digest = [1; 32];
    let resumed = append(&mut log, resume).unwrap();
    assert_eq!(resumed.job_id, job_id);
    assert!(!resumed.deduplicated);
    assert_eq!(log.next_sequence(), limit);

    log.next_sequence = limit + 1;
    assert!(matches!(
        append(&mut log, test_create_request(JobKind::Sandbox, 3)),
        Err(LogError::CounterOverflow("job_sequence"))
    ));
}

#[test]
fn solo_private_network_sequence_limit() {
    check_private_network_sequence_limit(|log, req| log.append_create(LeaderTerm(1), req, 3_000));
}

#[test]
fn replicated_private_network_sequence_limit() {
    check_private_network_sequence_limit(|log, req| {
        log.append_validated_create_in_memory(req, 3_000)
    });
}

#[test]
fn validate_exit_result_for_covers_every_case() {
    let cases = exit_result_cases();

    for (idx, (name, kind, reason, result, expected)) in cases.iter().enumerate() {
        assert_eq!(
            validate_exit_result_for(*kind, *reason, *result),
            *expected,
            "case {idx} ({name})"
        );

        // 1. Verify ShardLog::append_exit_with_result agrees on every first exit.
        let term = LeaderTerm(1);
        let mut log = ShardLog::in_memory(0, term);
        let job_id = log
            .append_create(term, test_create_request(*kind, idx as u8 + 1), 1_000)
            .unwrap()
            .job_id;
        log.append_placement(
            term,
            PlacementRecord::assigned(job_id, 10, Attempt(1), PlacementEpoch(1), 1, 1_001, 1_000),
        )
        .unwrap();
        let exit = ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            worker_id: 10,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            reason: *reason,
            exited_at_unix_ms: 1_002,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        let log_res = log.append_exit_with_result(term, exit, *result);
        match expected {
            Ok(()) => assert!(
                log_res.is_ok(),
                "first exit case {idx} ({name}): {log_res:?}"
            ),
            Err(exp_err) => {
                let err =
                    log_res.expect_err(&format!("first exit case {idx} ({name}) should fail"));
                assert_eq!(
                    err.to_string(),
                    exp_err.clone().into_log_error(job_id).to_string(),
                    "first exit case {idx} ({name})"
                );
            }
        }

        // 2. Verify a terminal exit cancelling a stop (Moved -> non-Moved) agrees with the predicate.
        if *reason != ExitReason::Moved {
            let mut stop_log = ShardLog::in_memory(0, term);
            let stop_job = stop_log
                .append_create(term, test_create_request(*kind, idx as u8 + 101), 1_000)
                .unwrap()
                .job_id;
            stop_log
                .append_placement(
                    term,
                    PlacementRecord::assigned(
                        stop_job,
                        10,
                        Attempt(1),
                        PlacementEpoch(1),
                        1,
                        1_001,
                        1_000,
                    ),
                )
                .unwrap();
            let stop_exit = ExitRecord {
                record_version: RECORD_VERSION,
                job_id: stop_job,
                worker_id: 10,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                reason: ExitReason::Moved,
                exited_at_unix_ms: 1_002,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            };
            stop_log
                .append_exit_with_result(term, stop_exit, None)
                .unwrap();
            let idx_after_stop = stop_log.log_index();

            let cancel_exit = ExitRecord {
                reason: *reason,
                exited_at_unix_ms: 1_003,
                ..stop_exit
            };
            let cancel_res = stop_log.append_exit_with_result(term, cancel_exit, *result);
            match expected {
                Ok(()) => assert!(
                    matches!(cancel_res, Ok(ExitOutcome::Recorded { .. })),
                    "stop-cancel case {idx} ({name}): {cancel_res:?}"
                ),
                Err(exp_err) => {
                    let err = cancel_res
                        .expect_err(&format!("stop-cancel case {idx} ({name}) should fail"));
                    assert_eq!(
                        err.to_string(),
                        exp_err.clone().into_log_error(stop_job).to_string(),
                        "stop-cancel case {idx} ({name})"
                    );
                    assert_eq!(stop_log.log_index(), idx_after_stop);
                    assert_eq!(stop_log.job(stop_job).unwrap().last_exit, Some(stop_exit));
                }
            }
        }
    }
}

#[test]
fn repeat_exit_is_deduplicated_whatever_the_result() {
    let cases = exit_result_cases();
    let term = LeaderTerm(1);

    for (idx, (name, kind, reason, result, _expected)) in cases.iter().enumerate() {
        let mut log = ShardLog::in_memory(0, term);
        let job_id = log
            .append_create(term, test_create_request(*kind, idx as u8 + 1), 1_000)
            .unwrap()
            .job_id;
        log.append_placement(
            term,
            PlacementRecord::assigned(job_id, 10, Attempt(1), PlacementEpoch(1), 1, 1_001, 1_000),
        )
        .unwrap();
        let first = ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            worker_id: 10,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: -9,
            reason: ExitReason::Killed,
            exited_at_unix_ms: 1_002,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        assert!(matches!(
            log.append_exit_with_result(term, first, None).unwrap(),
            ExitOutcome::Recorded { .. }
        ));
        let idx_after_first = log.log_index();

        let repeat = ExitRecord {
            reason: *reason,
            exit_code: 0,
            exited_at_unix_ms: 1_003,
            ..first
        };
        assert_eq!(
            log.append_exit_with_result(term, repeat, *result)
                .unwrap_or_else(|e| {
                    panic!("repeat case {idx} ({name}) must deduplicate, got {e:?}")
                }),
            ExitOutcome::Deduplicated {
                record: first,
                exit_count: 1,
            },
            "repeat case {idx} ({name})"
        );
        assert_eq!(log.log_index(), idx_after_first);
        let entry = log.job(job_id).unwrap();
        assert_eq!(entry.last_exit, Some(first));
        assert_eq!(entry.result, None);
    }
}
