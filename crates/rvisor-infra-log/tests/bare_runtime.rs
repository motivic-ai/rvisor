#![forbid(unsafe_code)]

//! A job keeps its runtime across resumes: a finished `bare` job cannot come back as `rvisor`.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_infra_log::{LogError, ShardLog};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, ExitReason, ExitRecord,
    HashAlgorithm, JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, LeaderTerm,
    PlacementEpoch, PlacementRecord, PreemptionOutcome, RECORD_VERSION,
};

fn create(runtime: JobRuntime, request_id: u8) -> JobCreateRequest {
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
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
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    }
}

/// Create a job with `runtime`, place it and record its exit.
fn stopped_job(log: &mut ShardLog, runtime: JobRuntime) -> JobId {
    let term = LeaderTerm(1);
    let jid = log
        .append_create(term, create(runtime, 1), 1_000)
        .unwrap()
        .job_id;
    log.append_placement(
        term,
        PlacementRecord::assigned(jid, 7, Attempt(1), PlacementEpoch(1), 0, 0, 1_000),
    )
    .unwrap();
    log.append_exit(
        term,
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id: jid,
            reason: ExitReason::Moved,
            worker_id: 7,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 2_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
    )
    .unwrap();
    jid
}

fn resume_of(jid: JobId, runtime: JobRuntime) -> JobCreateRequest {
    let mut resume = create(runtime, 2);
    resume.job_id = jid;
    resume.flags = CreateFlags::new(
        CreateMode::Resume,
        JobTier::OnDemand,
        PreemptionOutcome::Terminate,
        false,
    );
    resume
}

#[test]
fn resume_must_keep_the_runtime_the_job_was_created_with() {
    let mut log = ShardLog::in_memory(0, LeaderTerm(1));
    let term = LeaderTerm(1);
    let jid = stopped_job(&mut log, JobRuntime::Bare);
    let resume = resume_of(jid, JobRuntime::Rvisor);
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

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

/// Replay refuses a write-ahead log in which a resume names another runtime than its job's.
/// `append_create` never writes one, so the log is made by rewriting the runtime byte of the
/// job's create record (and that frame's checksum) after a valid resume was appended.
#[test]
fn wal_replay_refuses_a_resume_with_another_runtime() {
    const WAL_HEADER_LEN: usize = 16;
    const FRAME_PREFIX_LEN: usize = 8;
    const RUNTIME_OFFSET: usize = 146;

    let tmp = TempDir::new("rvisor-log-bare-replay");
    let term = LeaderTerm(1);
    {
        let mut log = ShardLog::open(&tmp.0, 0, term).unwrap();
        let jid = stopped_job(&mut log, JobRuntime::Rvisor);
        let mut resume = resume_of(jid, JobRuntime::Rvisor);
        resume.manifest_digest = [0x33; 32];
        log.append_create(term, resume, 3_000).unwrap();
        log.sync().unwrap();
    }
    assert!(ShardLog::open(&tmp.0, 0, term).is_ok());

    let wal_path = tmp.0.join("wal.log");
    let mut wal = fs::read(&wal_path).unwrap();
    let body_len = u32::from_le_bytes(wal[WAL_HEADER_LEN..WAL_HEADER_LEN + 4].try_into().unwrap());
    let body_start = WAL_HEADER_LEN + FRAME_PREFIX_LEN;
    let body_end = body_start + body_len as usize;
    let request_id = [1u8; 16];
    let record_start = body_start
        + wal[body_start..body_end]
            .windows(16)
            .position(|w| w == request_id)
            .expect("first frame holds the create record")
        - 16;
    assert_eq!(wal[record_start + RUNTIME_OFFSET], JobRuntime::Rvisor as u8);
    wal[record_start + RUNTIME_OFFSET] = JobRuntime::Bare as u8;
    let crc = crc32(&wal[body_start..body_end]);
    wal[WAL_HEADER_LEN + 4..body_start].copy_from_slice(&crc.to_le_bytes());
    fs::write(&wal_path, &wal).unwrap();

    match ShardLog::open(&tmp.0, 0, term) {
        Err(LogError::Corruption(msg)) => assert!(msg.contains("runtime mismatch"), "{msg}"),
        Err(other) => panic!("expected Corruption, got {other:?}"),
        Ok(_) => panic!("replay accepted a resume with another runtime"),
    }
}
