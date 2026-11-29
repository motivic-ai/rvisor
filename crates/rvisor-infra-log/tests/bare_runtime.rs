#![forbid(unsafe_code)]

//! A job keeps its runtime across resumes: a finished `bare` job cannot come back as `rvisor`.

use rvisor_infra_log::{LogError, ShardLog};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, ExitReason, ExitRecord,
    HashAlgorithm, JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, LeaderTerm,
    PlacementEpoch, PlacementRecord, PreemptionOutcome, RECORD_VERSION,
};

fn create(runtime: JobRuntime, request_id: u8) -> JobCreateRequest {
    JobCreateRequest {
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime,
        shape_class: 0,
        tenant_id: 0,
        request_id: [request_id; 16],
        manifest_digest: [0; 32],
        spec_digest: [0x22; 32],
        cpu_millis: 100,
        memory_mib: 64,
        deadline_unix_ms: 10_000,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Terminate,
            false,
        ),
        policy_id: 0,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
    }
}

#[test]
fn resume_must_keep_the_runtime_the_job_was_created_with() {
    let mut log = ShardLog::in_memory(0, LeaderTerm(1));
    let term = LeaderTerm(1);
    let jid = log
        .append_create(term, create(JobRuntime::Bare, 1), 1_000)
        .unwrap()
        .job_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(jid, 7, Attempt(1), PlacementEpoch(1), 0, 0),
    )
    .unwrap();
    log.append_exit(
        term,
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id: jid,
            reason: ExitReason::Exited,
            worker_id: 7,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 2_000,
        },
    )
    .unwrap();

    let mut resume = create(JobRuntime::Rvisor, 2);
    resume.job_id = jid;
    resume.flags = CreateFlags::new(
        CreateMode::Resume,
        JobTier::OnDemand,
        PreemptionOutcome::Terminate,
        false,
    );
    assert!(matches!(
        log.append_create(term, resume, 3_000).unwrap_err(),
        LogError::JobRuntimeMismatch {
            job_id,
            expected: JobRuntime::Bare,
            got: JobRuntime::Rvisor,
        } if job_id == jid
    ));
    assert_eq!(
        log.job(jid).unwrap().create_request.runtime,
        JobRuntime::Bare
    );
}
