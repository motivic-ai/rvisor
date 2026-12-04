use super::*;
use rvisor_protocol::{BlobClass, BlobTag, ExitReason, HashAlgorithm, RECORD_VERSION};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn second_open_of_a_held_directory_is_refused_until_the_first_is_dropped() {
    let tmp = TempDir::new("rvisor-worker-journal-lock");
    let first = JournalStore::open(tmp.0.clone()).unwrap();

    let err = JournalStore::open(tmp.0.clone())
        .err()
        .expect("a held journal directory must not open twice");
    assert_eq!(err.kind(), ErrorKind::ResourceBusy);
    assert_eq!(
        err.to_string(),
        format!(
            "journal directory `{}` is held by another worker",
            tmp.0.display()
        )
    );

    // Keep a duplicate live across the drop and reopen, as a forked child could. The reopen
    // checks that the drop released the lock while the duplicate was still open.
    let copy = first.lock.try_clone().unwrap();
    drop(first);
    JournalStore::open(tmp.0.clone()).unwrap();
    drop(copy);
}

#[test]
fn journal_roundtrip_and_corruption_detection() {
    let tmp = TempDir::new("rvisor-worker-journal");
    let store = JournalStore::open(tmp.0.clone()).unwrap();
    assert_eq!(store.load().unwrap(), JournalData::default());

    let sample = JournalData {
        highest_leader_term: LeaderTerm(42),
        tombstones: vec![TombstoneRecord {
            request_id: [0xAB; 16],
            attempt: Attempt(2),
            deadline_unix_ms: 9_999_999_999,
        }],
        active_jobs: vec![ActiveSandboxRecord {
            job_id: JobId::new(3, 100),
            request_id: [0x11; 16],
            attempt: Attempt(1),
            epoch: PlacementEpoch(5),
            worker_id: 9,
            limits: JobLimits {
                cpu_millis: 1000,
                memory_mib: 256,
            },
            deadline_unix_ms: 8_888_888_888,
            control_socket_path: tmp.0.join("s-3-64-5.sock"),
            exit_journal_path: tmp.0.join("s-3-64-5.exit"),
            runtime: JobRuntime::Bare,
            is_image_build: true,
            process_pid: 4242,
            process_start_ticks: 987_654,
        }],
        completed_requests: vec![
            CompletedRequestRecord {
                request_id: [0x22; 16],
                attempt: Attempt(1),
                job_id: JobId::new(1, 7),
                epoch: PlacementEpoch(1),
                deadline_unix_ms: 9_999_999_999,
                outcome: CompletedOutcome::Exited,
                code: 0,
                message: String::new(),
            },
            CompletedRequestRecord {
                request_id: [0x33; 16],
                attempt: Attempt(2),
                job_id: JobId::new(1, 8),
                epoch: PlacementEpoch(3),
                deadline_unix_ms: 9_999_999_999,
                outcome: CompletedOutcome::Failed,
                code: 77,
                message: "cold boot failed".into(),
            },
        ],
        exit_outbox: vec![ExitOutboxRecord {
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id: JobId::new(1, 7),
                reason: ExitReason::Exited,
                worker_id: 9,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 1_700_000_000_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            result: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0x55; 32],
            ),
        }],
    };

    store.save(&sample).unwrap();
    assert_eq!(store.load().unwrap(), sample);
    let raw = fs::read(tmp.0.join(JOURNAL_FILENAME)).unwrap();
    assert_eq!(raw[4..6], JOURNAL_VERSION.to_le_bytes());

    // Unsupported older journal versions (including v4) are rejected cleanly.
    for bad_ver in [3u16, 4u16] {
        let mut old_ver = raw.clone();
        old_ver[4..6].copy_from_slice(&bad_ver.to_le_bytes());
        fs::write(tmp.0.join(JOURNAL_FILENAME), &old_ver).unwrap();
        let err = store.load().unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("unsupported worker journal version {bad_ver}")),
            "unexpected error for version {bad_ver}: {err}"
        );
    }

    // Corrupt a payload byte and confirm CRC detection rejects it.
    let mut raw = raw;
    let last = raw.len() - 1;
    raw[last] ^= 0x01;
    fs::write(tmp.0.join(JOURNAL_FILENAME), &raw).unwrap();
    assert!(store.load().is_err());
}

#[test]
fn a_store_that_has_saved_still_holds_its_directory() {
    let tmp = TempDir::new("rvisor-worker-journal-save-lock");
    let store = JournalStore::open(tmp.0.clone()).unwrap();
    store.save(&JournalData::default()).unwrap();
    let err = JournalStore::open(tmp.0.clone())
        .err()
        .expect("a save must not give up the directory's lock");
    assert_eq!(err.kind(), ErrorKind::ResourceBusy);
}

#[test]
fn read_exit_journal_rejects_truncated_and_trailing_garbage() {
    let tmp = TempDir::new("rvisor-worker-exit-journal-validate");
    let rec = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: JobId::new(1, 9),
        reason: ExitReason::Exited,
        worker_id: 4,
        epoch: PlacementEpoch(2),
        attempt: Attempt(1),
        exit_code: 7,
        exited_at_unix_ms: 1_700_000_000_123,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    let valid_bytes = rec.encode().unwrap();

    let valid_path = tmp.0.join("valid.exit");
    fs::write(&valid_path, valid_bytes).unwrap();
    assert_eq!(read_exit_journal(&valid_path), Some(rec));

    let truncated_path = tmp.0.join("truncated.exit");
    fs::write(&truncated_path, &valid_bytes[..valid_bytes.len() - 1]).unwrap();
    assert_eq!(read_exit_journal(&truncated_path), None);

    let trailing_path = tmp.0.join("trailing.exit");
    let mut with_garbage = valid_bytes.to_vec();
    with_garbage.push(0xFF);
    fs::write(&trailing_path, with_garbage).unwrap();
    assert_eq!(read_exit_journal(&trailing_path), None);

    assert_eq!(read_exit_journal(&tmp.0.join("missing.exit")), None);
}
