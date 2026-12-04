use super::*;

fn tempdir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .expect("create temp dir")
}

struct FaultFile {
    file: File,
    fail_write_after_bytes: Option<usize>,
    fail_write_after_total_bytes: Option<usize>,
    fail_sync: bool,
    fail_set_len: bool,
    fail_seek: bool,
    set_len_calls: usize,
    seek_calls: usize,
}

impl FaultFile {
    fn new(file: File) -> Self {
        Self {
            file,
            fail_write_after_bytes: None,
            fail_write_after_total_bytes: None,
            fail_sync: false,
            fail_set_len: false,
            fail_seek: false,
            set_len_calls: 0,
            seek_calls: 0,
        }
    }
}

impl WalSink for FaultFile {
    fn sink_write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        if let Some(remaining) = self.fail_write_after_total_bytes.as_mut() {
            if buf.len() > *remaining {
                let to_write = *remaining;
                *remaining = 0;
                if to_write > 0 {
                    Write::write_all(&mut self.file, &buf[..to_write])?;
                }
                return Err(std::io::Error::other("injected write_all failure"));
            }
            *remaining -= buf.len();
            return Write::write_all(&mut self.file, buf);
        }
        if let Some(prefix_len) = self.fail_write_after_bytes {
            let to_write = prefix_len.min(buf.len());
            if to_write > 0 {
                Write::write_all(&mut self.file, &buf[..to_write])?;
            }
            return Err(std::io::Error::other("injected write_all failure"));
        }
        Write::write_all(&mut self.file, buf)
    }

    fn sink_sync_data(&mut self) -> std::io::Result<()> {
        if self.fail_sync {
            return Err(std::io::Error::other("injected sync_data failure"));
        }
        self.file.sync_data()
    }

    fn sink_set_len(&mut self, size: u64) -> std::io::Result<()> {
        self.set_len_calls += 1;
        if self.fail_set_len {
            return Err(std::io::Error::other("injected set_len failure"));
        }
        self.file.set_len(size)
    }

    fn sink_seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.seek_calls += 1;
        if self.fail_seek {
            return Err(std::io::Error::other("injected seek failure"));
        }
        Seek::seek(&mut self.file, pos)
    }
}

fn term_record(log_index: u64, term: u64) -> WalRecord {
    WalRecord {
        log_index,
        payload: WalPayload::TermAdvance(LeaderTerm(term)),
    }
}

#[test]
fn wal_always_rolls_back_on_partial_write_and_sync_errors() {
    let tmp = tempdir("rvisor-wal-rollback-always");
    let wal_path = tmp.path().join(WAL_FILE_NAME);
    let file = create_fresh_wal(&wal_path, 0, LeaderTerm(1)).unwrap();

    let mut storage = WalStorage {
        dir: tmp.path().to_path_buf(),
        shard_id: 0,
        sync_mode: SyncMode::Always,
        buf_threshold: STACK_FRAME_CAP,
        buf: Vec::new(),
        file: FaultFile::new(file),
        committed_file_len: WAL_HEADER_LEN as u64,
        poisoned: false,
        sync_count: Arc::new(AtomicU64::new(0)),
        diagnostic_sink: None,
        sync_hook: None,
        post_wal_rename_hook: None,
    };

    // Record 1 commits cleanly.
    storage.append(&term_record(1, 2)).unwrap();
    let len_after_1 = storage.committed_file_len;
    assert_eq!(fs::metadata(&wal_path).unwrap().len(), len_after_1);

    // Partial write_all failure on record 2 -> rolls back file length + seek position.
    storage.file.fail_write_after_bytes = Some(11);
    let err = storage.append(&term_record(2, 3)).unwrap_err();
    assert!(matches!(err, LogError::Io(_)));
    assert_eq!(storage.committed_file_len, len_after_1);
    assert_eq!(fs::metadata(&wal_path).unwrap().len(), len_after_1);
    assert!(storage.file.set_len_calls >= 1);
    assert!(storage.file.seek_calls >= 1);

    // Full write succeeds, sync_data fails on record 2 -> rolls back again.
    storage.file.fail_write_after_bytes = None;
    storage.file.fail_sync = true;
    let err = storage.append(&term_record(2, 4)).unwrap_err();
    assert!(matches!(err, LogError::Io(_)));
    assert_eq!(storage.committed_file_len, len_after_1);
    assert_eq!(fs::metadata(&wal_path).unwrap().len(), len_after_1);

    // Clear fault and append record 2 (term 5) cleanly.
    storage.file.fail_sync = false;
    storage.append(&term_record(2, 5)).unwrap();
    drop(storage);

    let (_, init_term, records, valid_len) =
        load_existing_wal(&wal_path, 0, LeaderTerm(1)).unwrap();
    assert_eq!(init_term, LeaderTerm(1));
    assert_eq!(valid_len, fs::metadata(&wal_path).unwrap().len());
    assert_eq!(records, vec![term_record(1, 2), term_record(2, 5)]);
}

#[test]
fn wal_buffered_flushes_before_push_and_never_retains_failed_frame() {
    let tmp = tempdir("rvisor-wal-rollback-buffered");
    let wal_path = tmp.path().join(WAL_FILE_NAME);
    let file = create_fresh_wal(&wal_path, 0, LeaderTerm(1)).unwrap();

    // A TermAdvance frame is 28 bytes (8 prefix + 12 header + 8 payload).
    // Set buf_threshold = 48 so 1 frame fits in buf (28 < 48), and a 2nd frame
    // hits buf.len() + len == 56 >= 48 and MUST flush frame 1 before pushing frame 2.
    let mut storage = WalStorage {
        dir: tmp.path().to_path_buf(),
        shard_id: 0,
        sync_mode: SyncMode::Buffered,
        buf_threshold: 48,
        buf: Vec::with_capacity(48),
        file: FaultFile::new(file),
        committed_file_len: WAL_HEADER_LEN as u64,
        poisoned: false,
        sync_count: Arc::new(AtomicU64::new(0)),
        diagnostic_sink: None,
        sync_hook: None,
        post_wal_rename_hook: None,
    };

    // Frame 1 buffers in memory without writing to disk yet.
    storage.append(&term_record(1, 2)).unwrap();
    let buf_len_after_1 = storage.buf.len();
    assert_eq!(buf_len_after_1, 28);
    assert_eq!(storage.committed_file_len, WAL_HEADER_LEN as u64);

    // Frame 2 hits threshold and triggers flush of frame 1 first; inject partial write failure.
    storage.file.fail_write_after_bytes = Some(10);
    let err = storage.append(&term_record(2, 99)).unwrap_err();
    assert!(matches!(err, LogError::Io(_)));
    // File rolled back to WAL header, and `buf` still contains ONLY frame 1 (never frame 2).
    assert_eq!(storage.committed_file_len, WAL_HEADER_LEN as u64);
    assert_eq!(
        fs::metadata(&wal_path).unwrap().len(),
        WAL_HEADER_LEN as u64
    );
    assert_eq!(storage.buf.len(), buf_len_after_1);

    // Clear fault, append frame 2 (term 3): flushes frame 1 cleanly, buffers frame 2 (term 3).
    storage.file.fail_write_after_bytes = None;
    storage.append(&term_record(2, 3)).unwrap();
    assert_eq!(
        storage.committed_file_len,
        (WAL_HEADER_LEN + buf_len_after_1) as u64
    );
    assert_eq!(storage.buf.len(), 28);

    // Inject sync_data failure during sync() -> rolls back frame 2 write, keeps frame 2 in buf.
    storage.file.fail_sync = true;
    let err = storage.sync().unwrap_err();
    assert!(matches!(err, LogError::Io(_)));
    assert_eq!(storage.buf.len(), 28);
    assert_eq!(
        fs::metadata(&wal_path).unwrap().len(),
        (WAL_HEADER_LEN + buf_len_after_1) as u64
    );

    // Retry sync() after fault clears -> commits cleanly with no duplicate records.
    storage.file.fail_sync = false;
    storage.sync().unwrap();
    assert!(storage.buf.is_empty());
    drop(storage);

    let (_, _, records, valid_len) = load_existing_wal(&wal_path, 0, LeaderTerm(1)).unwrap();
    assert_eq!(valid_len, fs::metadata(&wal_path).unwrap().len());
    assert_eq!(records, vec![term_record(1, 2), term_record(2, 3)]);
}

#[test]
fn wal_append_batch_atomic_in_always_mode() {
    let tmp = tempdir("rvisor-wal-batch-always");
    let wal_path = tmp.path().join(WAL_FILE_NAME);
    let file = create_fresh_wal(&wal_path, 0, LeaderTerm(1)).unwrap();

    let mut storage = WalStorage {
        dir: tmp.path().to_path_buf(),
        shard_id: 0,
        sync_mode: SyncMode::Always,
        buf_threshold: STACK_FRAME_CAP,
        buf: Vec::new(),
        file: FaultFile::new(file),
        committed_file_len: WAL_HEADER_LEN as u64,
        poisoned: false,
        sync_count: Arc::new(AtomicU64::new(0)),
        diagnostic_sink: None,
        sync_hook: None,
        post_wal_rename_hook: None,
    };

    // Commit record 1 (28 bytes) cleanly.
    storage.append(&term_record(1, 2)).unwrap();
    let len_after_1 = storage.committed_file_len;
    assert_eq!(len_after_1, (WAL_HEADER_LEN + 28) as u64);

    // Inject a failure 36 bytes into the batch write (all 28 bytes of r1 + 8 bytes of r2).
    storage.file.fail_write_after_total_bytes = Some(36);
    let err = storage
        .append_batch(&[term_record(2, 3), term_record(3, 4)])
        .unwrap_err();
    assert!(matches!(err, LogError::Io(_)));
    assert_eq!(storage.committed_file_len, len_after_1);
    assert!(storage.buf.is_empty());
    assert_eq!(fs::metadata(&wal_path).unwrap().len(), len_after_1);
    assert_eq!(storage.file.file.stream_position().unwrap(), len_after_1);

    // Following batch succeeds and reopen replays strictly monotonic committed records.
    storage.file.fail_write_after_total_bytes = None;
    storage
        .append_batch(&[term_record(2, 10), term_record(3, 11)])
        .unwrap();
    drop(storage);

    let (_, _, records, valid_len) = load_existing_wal(&wal_path, 0, LeaderTerm(1)).unwrap();
    assert_eq!(valid_len, fs::metadata(&wal_path).unwrap().len());
    assert_eq!(
        records,
        vec![term_record(1, 2), term_record(2, 10), term_record(3, 11)]
    );
    let reopened = crate::ShardLog::open(tmp.path(), 0, LeaderTerm(1)).unwrap();
    assert_eq!(reopened.log_index(), 3);
    assert_eq!(reopened.leader_term(), LeaderTerm(11));
}

#[test]
fn wal_append_batch_atomic_in_buffered_mode() {
    // Case 1: prior committed record in self.buf (28B), buf_threshold = 48.
    {
        let tmp = tempdir("rvisor-wal-batch-buffered-preflush");
        let wal_path = tmp.path().join(WAL_FILE_NAME);
        let file = create_fresh_wal(&wal_path, 0, LeaderTerm(1)).unwrap();

        let mut storage = WalStorage {
            dir: tmp.path().to_path_buf(),
            shard_id: 0,
            sync_mode: SyncMode::Buffered,
            buf_threshold: 48,
            buf: Vec::with_capacity(48),
            file: FaultFile::new(file),
            committed_file_len: WAL_HEADER_LEN as u64,
            poisoned: false,
            sync_count: Arc::new(AtomicU64::new(0)),
            diagnostic_sink: None,
            sync_hook: None,
            post_wal_rename_hook: None,
        };

        // r0 sits buffered (28B).
        storage.append(&term_record(1, 2)).unwrap();
        assert_eq!(storage.buf.len(), 28);
        assert_eq!(storage.committed_file_len, WAL_HEADER_LEN as u64);

        // If flushing prior buf fails, nothing of the new batch is buffered or written.
        storage.file.fail_write_after_total_bytes = Some(10);
        let err = storage
            .append_batch(&[term_record(2, 3), term_record(3, 4)])
            .unwrap_err();
        assert!(matches!(err, LogError::Io(_)));
        assert_eq!(storage.buf.len(), 28);
        assert_eq!(storage.committed_file_len, WAL_HEADER_LEN as u64);
        assert_eq!(
            fs::metadata(&wal_path).unwrap().len(),
            WAL_HEADER_LEN as u64
        );
        assert_eq!(
            storage.file.file.stream_position().unwrap(),
            WAL_HEADER_LEN as u64
        );

        // Let prior buf (28B) flush cleanly, then fail on the write carrying the batch.
        storage.file.fail_write_after_total_bytes = Some(28 + 10);
        let err = storage
            .append_batch(&[term_record(2, 3), term_record(3, 4)])
            .unwrap_err();
        assert!(matches!(err, LogError::Io(_)));
        let len_after_r0 = (WAL_HEADER_LEN + 28) as u64;
        assert!(
            storage.buf.is_empty(),
            "failed batch must not leave a buffered prefix"
        );
        assert_eq!(storage.committed_file_len, len_after_r0);
        assert_eq!(fs::metadata(&wal_path).unwrap().len(), len_after_r0);
        assert_eq!(storage.file.file.stream_position().unwrap(), len_after_r0);

        // Following batch succeeds and reopen replays strictly monotonic committed records.
        storage.file.fail_write_after_total_bytes = None;
        storage
            .append_batch(&[term_record(2, 10), term_record(3, 11)])
            .unwrap();
        storage.sync().unwrap();
        drop(storage);

        let (_, _, records, valid_len) = load_existing_wal(&wal_path, 0, LeaderTerm(1)).unwrap();
        assert_eq!(valid_len, fs::metadata(&wal_path).unwrap().len());
        assert_eq!(
            records,
            vec![term_record(1, 2), term_record(2, 10), term_record(3, 11)]
        );
        let reopened = crate::ShardLog::open(tmp.path(), 0, LeaderTerm(1)).unwrap();
        assert_eq!(reopened.log_index(), 3);
        assert_eq!(reopened.leader_term(), LeaderTerm(11));
    }

    // Case 2: direct-write path in Buffered (buf_threshold = 24 < 28B frame),
    // failing 36 bytes into a 56-byte two-record batch (inside the second record).
    {
        let tmp = tempdir("rvisor-wal-batch-buffered-direct");
        let wal_path = tmp.path().join(WAL_FILE_NAME);
        let file = create_fresh_wal(&wal_path, 0, LeaderTerm(1)).unwrap();

        let mut storage = WalStorage {
            dir: tmp.path().to_path_buf(),
            shard_id: 0,
            sync_mode: SyncMode::Buffered,
            buf_threshold: 24,
            buf: Vec::with_capacity(24),
            file: FaultFile::new(file),
            committed_file_len: WAL_HEADER_LEN as u64,
            poisoned: false,
            sync_count: Arc::new(AtomicU64::new(0)),
            diagnostic_sink: None,
            sync_hook: None,
            post_wal_rename_hook: None,
        };

        storage.append(&term_record(1, 2)).unwrap();
        let len_after_1 = storage.committed_file_len;
        assert_eq!(len_after_1, (WAL_HEADER_LEN + 28) as u64);
        assert!(storage.buf.is_empty());

        // 36 bytes allows all of r1 (28B) plus 8B of r2 before failing.
        storage.file.fail_write_after_total_bytes = Some(36);
        let err = storage
            .append_batch(&[term_record(2, 3), term_record(3, 4)])
            .unwrap_err();
        assert!(matches!(err, LogError::Io(_)));
        assert!(storage.buf.is_empty());
        assert_eq!(storage.committed_file_len, len_after_1);
        assert_eq!(fs::metadata(&wal_path).unwrap().len(), len_after_1);
        assert_eq!(storage.file.file.stream_position().unwrap(), len_after_1);

        storage.file.fail_write_after_total_bytes = None;
        storage
            .append_batch(&[term_record(2, 20), term_record(3, 21)])
            .unwrap();
        storage.sync().unwrap();
        drop(storage);

        let (_, _, records, valid_len) = load_existing_wal(&wal_path, 0, LeaderTerm(1)).unwrap();
        assert_eq!(valid_len, fs::metadata(&wal_path).unwrap().len());
        assert_eq!(
            records,
            vec![term_record(1, 2), term_record(2, 20), term_record(3, 21)]
        );
        let reopened = crate::ShardLog::open(tmp.path(), 0, LeaderTerm(1)).unwrap();
        assert_eq!(reopened.log_index(), 3);
        assert_eq!(reopened.leader_term(), LeaderTerm(21));
    }
}

#[test]
fn wal_failed_rollback_poisons_storage_until_reopen() {
    let assert_poisoned_io = |res: Result<(), LogError>, label: &str| match res {
        Err(LogError::Io(err)) => {
            assert!(
                err.to_string().contains("poisoned"),
                "{label}: expected poisoned Io error, got: {err}"
            );
        }
        other => panic!("{label}: expected poisoned Io error, got: {other:?}"),
    };

    // Sub-case 1: failing truncate after failing sync (complete CRC-valid tail frame remains
    // on disk). Poisoning refuses subsequent writes so later records cannot reuse log_index 2
    // after the un-truncated frame. Existing open-time recovery (`load_existing_wal`) replays
    // any complete CRC-valid tail frame because it cannot distinguish an un-truncated
    // post-write sync failure from a crash after fdatasync.
    {
        let tmp = tempdir("rvisor-wal-poison-sync-trunc");
        let wal_path = tmp.path().join(WAL_FILE_NAME);
        let file = create_fresh_wal(&wal_path, 0, LeaderTerm(1)).unwrap();

        let mut storage = WalStorage {
            dir: tmp.path().to_path_buf(),
            shard_id: 0,
            sync_mode: SyncMode::Always,
            buf_threshold: STACK_FRAME_CAP,
            buf: Vec::new(),
            file: FaultFile::new(file),
            committed_file_len: WAL_HEADER_LEN as u64,
            poisoned: false,
            sync_count: Arc::new(AtomicU64::new(0)),
            diagnostic_sink: None,
            sync_hook: None,
            post_wal_rename_hook: None,
        };

        storage.append(&term_record(1, 2)).unwrap();

        storage.file.fail_sync = true;
        storage.file.fail_set_len = true;
        let err = storage.append(&term_record(2, 3)).unwrap_err();
        assert!(matches!(err, LogError::Io(_)));

        // Even after underlying faults clear, every write/flush/sync is refused until reopen.
        storage.file.fail_sync = false;
        storage.file.fail_set_len = false;
        assert_poisoned_io(storage.append(&term_record(2, 4)), "next write 1 (append)");
        assert_poisoned_io(
            storage.append_batch(&[term_record(2, 5), term_record(3, 6)]),
            "next write 2 (append_batch)",
        );
        assert_poisoned_io(storage.flush(), "flush after poison");
        assert_poisoned_io(storage.sync(), "sync after poison");
        drop(storage);

        // Reopen succeeds without corruption; open-time recovery replays the committed prefix
        // plus the complete, CRC-valid un-truncated frame at log_index 2.
        let (_, _, records, valid_len) = load_existing_wal(&wal_path, 0, LeaderTerm(1)).unwrap();
        assert_eq!(valid_len, fs::metadata(&wal_path).unwrap().len());
        assert_eq!(records, vec![term_record(1, 2), term_record(2, 3)]);
        let reopened = crate::ShardLog::open(tmp.path(), 0, LeaderTerm(1)).unwrap();
        assert_eq!(reopened.log_index(), 2);
        assert_eq!(reopened.leader_term(), LeaderTerm(3));
    }

    // Sub-case 2: failing truncate after partial write (torn tail remains on disk).
    // Open-time recovery detects the torn tail (`frame_end > bytes.len()`), truncates it,
    // and yields strictly the committed prefix.
    {
        let tmp = tempdir("rvisor-wal-poison-partial-trunc");
        let wal_path = tmp.path().join(WAL_FILE_NAME);
        let file = create_fresh_wal(&wal_path, 0, LeaderTerm(1)).unwrap();

        let mut storage = WalStorage {
            dir: tmp.path().to_path_buf(),
            shard_id: 0,
            sync_mode: SyncMode::Always,
            buf_threshold: STACK_FRAME_CAP,
            buf: Vec::new(),
            file: FaultFile::new(file),
            committed_file_len: WAL_HEADER_LEN as u64,
            poisoned: false,
            sync_count: Arc::new(AtomicU64::new(0)),
            diagnostic_sink: None,
            sync_hook: None,
            post_wal_rename_hook: None,
        };

        storage.append(&term_record(1, 2)).unwrap();

        storage.file.fail_write_after_bytes = Some(11);
        storage.file.fail_set_len = true;
        let err = storage.append(&term_record(2, 3)).unwrap_err();
        assert!(matches!(err, LogError::Io(_)));

        storage.file.fail_write_after_bytes = None;
        storage.file.fail_set_len = false;
        assert_poisoned_io(storage.append(&term_record(2, 4)), "next write 1");
        assert_poisoned_io(
            storage.append_batch(&[term_record(2, 5), term_record(3, 6)]),
            "next write 2",
        );
        assert_poisoned_io(storage.flush(), "flush");
        assert_poisoned_io(storage.sync(), "sync");
        drop(storage);

        let (_, _, records, valid_len) = load_existing_wal(&wal_path, 0, LeaderTerm(1)).unwrap();
        assert_eq!(valid_len, (WAL_HEADER_LEN + 28) as u64);
        assert_eq!(fs::metadata(&wal_path).unwrap().len(), valid_len);
        assert_eq!(records, vec![term_record(1, 2)]);
        let reopened = crate::ShardLog::open(tmp.path(), 0, LeaderTerm(1)).unwrap();
        assert_eq!(reopened.log_index(), 1);
        assert_eq!(reopened.leader_term(), LeaderTerm(2));
    }

    // Sub-case 3: failing seek after failing sync (truncate succeeds, seek fails).
    {
        let tmp = tempdir("rvisor-wal-poison-sync-seek");
        let wal_path = tmp.path().join(WAL_FILE_NAME);
        let file = create_fresh_wal(&wal_path, 0, LeaderTerm(1)).unwrap();

        let mut storage = WalStorage {
            dir: tmp.path().to_path_buf(),
            shard_id: 0,
            sync_mode: SyncMode::Always,
            buf_threshold: STACK_FRAME_CAP,
            buf: Vec::new(),
            file: FaultFile::new(file),
            committed_file_len: WAL_HEADER_LEN as u64,
            poisoned: false,
            sync_count: Arc::new(AtomicU64::new(0)),
            diagnostic_sink: None,
            sync_hook: None,
            post_wal_rename_hook: None,
        };

        storage.append(&term_record(1, 2)).unwrap();

        storage.file.fail_sync = true;
        storage.file.fail_seek = true;
        let err = storage.append(&term_record(2, 3)).unwrap_err();
        assert!(matches!(err, LogError::Io(_)));

        storage.file.fail_sync = false;
        storage.file.fail_seek = false;
        assert_poisoned_io(storage.append(&term_record(2, 4)), "next write 1");
        assert_poisoned_io(
            storage.append_batch(&[term_record(2, 5), term_record(3, 6)]),
            "next write 2",
        );
        drop(storage);

        let (_, _, records, _) = load_existing_wal(&wal_path, 0, LeaderTerm(1)).unwrap();
        assert_eq!(records, vec![term_record(1, 2)]);
    }
}

#[test]
fn manifest_owner_records_round_trip() {
    let mut frame = [0u8; STACK_FRAME_CAP];
    let with_job = WalRecord {
        log_index: 2,
        payload: WalPayload::ManifestOwner {
            tenant_id: 42,
            manifest: [0xCD; 32],
            job_id: JobId::new(3, 7),
            capture_incarnation: 0x123456789abcdef0,
        },
    };
    let with_job_len = encode_wal_frame(&with_job, &mut frame).unwrap();
    assert_eq!(
        with_job_len,
        WAL_FRAME_PREFIX_LEN + WAL_BODY_HEADER_LEN + 48 + JobId::WIRE_LEN
    );
    let decoded_with_job =
        decode_wal_body(&frame[WAL_FRAME_PREFIX_LEN..with_job_len]).expect("decode with job");
    assert_eq!(decoded_with_job, with_job);
    assert!(matches!(
        decode_wal_body(&frame[WAL_FRAME_PREFIX_LEN..with_job_len - 8]),
        Err(LogError::Corruption(_))
    ));

    let removed = WalRecord {
        log_index: 3,
        payload: WalPayload::RemoveManifestOwner {
            tenant_id: 42,
            manifest: [0xCD; 32],
        },
    };
    let rem_len = encode_wal_frame(&removed, &mut frame).unwrap();
    assert_eq!(rem_len, WAL_FRAME_PREFIX_LEN + WAL_BODY_HEADER_LEN + 40);
    let decoded_rem =
        decode_wal_body(&frame[WAL_FRAME_PREFIX_LEN..rem_len]).expect("decode remove");
    assert_eq!(decoded_rem, removed);
}

#[test]
fn wal_exit_round_trip_and_strict_length_bounds() {
    use rvisor_protocol::{
        Attempt, BlobClass, BlobTag, ExitReason, HashAlgorithm, PlacementEpoch, RECORD_VERSION,
    };

    let record = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: JobId::new(2, 9),
        worker_id: 7,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        reason: ExitReason::Exited,
        exited_at_unix_ms: 1_234,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    let blob = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0x5A; 32],
    );

    let mut frame = [0u8; STACK_FRAME_CAP];

    let none_rec = WalRecord {
        log_index: 1,
        payload: WalPayload::Exit {
            record,
            result: None,
        },
    };
    let none_len = encode_wal_frame(&none_rec, &mut frame).unwrap();
    assert_eq!(
        none_len,
        WAL_FRAME_PREFIX_LEN + WAL_BODY_HEADER_LEN + ExitRecord::WIRE_LEN + 1
    );
    let none_body = &frame[WAL_FRAME_PREFIX_LEN..none_len];
    assert_eq!(decode_wal_body(none_body).unwrap(), none_rec);

    // Truncated (missing presence byte) and over-long (trailing byte) for None are refused.
    assert!(matches!(
        decode_wal_body(&none_body[..none_body.len() - 1]),
        Err(LogError::Corruption(_))
    ));
    let mut overlong_none = none_body.to_vec();
    overlong_none.push(0);
    assert!(matches!(
        decode_wal_body(&overlong_none),
        Err(LogError::Corruption(_))
    ));

    // Invalid presence discriminant is refused.
    let mut bad_disc = none_body.to_vec();
    *bad_disc.last_mut().unwrap() = 2;
    assert!(matches!(
        decode_wal_body(&bad_disc),
        Err(LogError::Corruption(_))
    ));

    let some_rec = WalRecord {
        log_index: 2,
        payload: WalPayload::Exit {
            record,
            result: Some(blob),
        },
    };
    let some_len = encode_wal_frame(&some_rec, &mut frame).unwrap();
    assert_eq!(
        some_len,
        WAL_FRAME_PREFIX_LEN + WAL_BODY_HEADER_LEN + ExitRecord::WIRE_LEN + 1 + BlobId::WIRE_LEN
    );
    let some_body = &frame[WAL_FRAME_PREFIX_LEN..some_len];
    assert_eq!(decode_wal_body(some_body).unwrap(), some_rec);

    // Truncated (presence=1 with no blob, or 1 byte short) and over-long are refused.
    assert!(matches!(
        decode_wal_body(&some_body[..WAL_BODY_HEADER_LEN + ExitRecord::WIRE_LEN + 1]),
        Err(LogError::Corruption(_))
    ));
    assert!(matches!(
        decode_wal_body(&some_body[..some_body.len() - 1]),
        Err(LogError::Corruption(_))
    ));
    let mut overlong_some = some_body.to_vec();
    overlong_some.push(0);
    assert!(matches!(
        decode_wal_body(&overlong_some),
        Err(LogError::Corruption(_))
    ));
}

#[test]
fn wal_create_frame_size_boundary_fits_stack_cap_and_round_trips() {
    use rvisor_protocol::{
        AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, HashAlgorithm, JobKind,
        JobRuntime, JobTier, MESH_ID_BIT, PreemptionOutcome, RECORD_VERSION,
    };

    let request = JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: 99,
        request_id: [0xAB; 16],
        manifest_digest: [0x11; 32],
        spec_digest: [0x22; 32],
        cpu_millis: 2000,
        memory_mib: 1024,
        deadline_unix_ms: 1_900_000_000_000,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::Spot,
            PreemptionOutcome::Stop,
            false,
        ),
        policy_id: 3,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 77,
        mesh_ids: [
            MESH_ID_BIT | 1,
            MESH_ID_BIT | 2,
            MESH_ID_BIT | 3,
            MESH_ID_BIT | 4,
        ],
        attribution_id: [0xEE; 16],
        origin_request_id: [0; 16],
    };
    let rec = WalRecord {
        log_index: 1,
        payload: WalPayload::Create {
            assigned_job_id: JobId::new(4, 123),
            request,
        },
    };
    let mut frame = [0u8; STACK_FRAME_CAP];
    let frame_len = encode_wal_frame(&rec, &mut frame).unwrap();
    assert_eq!(frame_len, MAX_WAL_CREATE_FRAME_LEN);
    assert_eq!(frame_len, 286);
    assert!(frame_len <= STACK_FRAME_CAP);
    assert_eq!(
        decode_wal_body(&frame[WAL_FRAME_PREFIX_LEN..frame_len]).unwrap(),
        rec
    );

    // Truncation by 1 byte or trailing 1 byte on a create WAL body is refused.
    let body = &frame[WAL_FRAME_PREFIX_LEN..frame_len];
    assert!(matches!(
        decode_wal_body(&body[..body.len() - 1]),
        Err(LogError::Corruption(_))
    ));
    let mut overlong = body.to_vec();
    overlong.push(0);
    assert!(matches!(
        decode_wal_body(&overlong),
        Err(LogError::Corruption(_))
    ));

    // Buffered WalStorage with buf_threshold equal to frame_len writes the 286-byte create
    // frame cleanly without panicking or losing bytes.
    let tmp = tempdir("rvisor-wal-create-boundary");
    let wal_path = tmp.path().join(WAL_FILE_NAME);
    let file = create_fresh_wal(&wal_path, 4, LeaderTerm(1)).unwrap();
    let mut storage = WalStorage {
        dir: tmp.path().to_path_buf(),
        shard_id: 4,
        sync_mode: SyncMode::Buffered,
        buf_threshold: MAX_WAL_CREATE_FRAME_LEN,
        buf: Vec::new(),
        file,
        committed_file_len: WAL_HEADER_LEN as u64,
        poisoned: false,
        sync_count: Arc::new(AtomicU64::new(0)),
        diagnostic_sink: None,
        sync_hook: None,
        post_wal_rename_hook: None,
    };
    storage.append(&rec).unwrap();
    storage.sync().unwrap();
    drop(storage);

    let (_, _, loaded, _) = load_existing_wal(&wal_path, 4, LeaderTerm(1)).unwrap();
    assert_eq!(loaded, vec![rec]);
}
