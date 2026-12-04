use std::fs::{self, File, OpenOptions};
#[cfg(target_os = "linux")]
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::LeaderTerm;

use super::group_commit::GroupCommitHandle;
use super::*;
use crate::error::DataError;

/// Joins every handle, failing instead of hanging when a wakeup is lost.
fn join_all<T>(handles: Vec<thread::JoinHandle<T>>) -> Vec<thread::Result<T>> {
    let deadline = Instant::now() + Duration::from_secs(60);
    handles
        .into_iter()
        .map(|h| {
            while !h.is_finished() {
                assert!(
                    Instant::now() < deadline,
                    "a writer was still blocked after 60 s"
                );
                thread::sleep(Duration::from_millis(1));
            }
            h.join()
        })
        .collect()
}

/// A fresh directory, removed on drop so a failing test leaves nothing behind.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl std::ops::Deref for TempDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}
fn fresh_dir(tag: &str) -> TempDir {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("rvisor-wal-unit-{tag}-{}-{id}", std::process::id()));
    fs::create_dir_all(&dir).expect("create unit dir");
    TempDir(dir)
}

#[test]
fn unsupported_wal_versions_are_rejected() {
    let dir = fresh_dir("version");
    let wal = dir.join("data.wal");
    {
        let log = LocalWalDataLog::open(&*dir, DurabilityMode::WalFdatasyncGroupCommit).unwrap();
        log.append(b"record").unwrap();
    }
    let mut bytes = fs::read(&wal).unwrap();
    assert_eq!(bytes[4..6], DATA_WAL_VERSION.to_le_bytes());

    for bad_ver in [1u16, 2u16, DATA_WAL_VERSION + 1] {
        bytes[4..6].copy_from_slice(&bad_ver.to_le_bytes());
        fs::write(&wal, &bytes).unwrap();
        let err =
            LocalWalDataLog::open(&*dir, DurabilityMode::WalFdatasyncGroupCommit).unwrap_err();
        assert!(
            err.to_string().contains("unsupported WAL version"),
            "ver {bad_ver}: {err}"
        );
    }
}

fn rw_file(path: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .expect("open wal")
}

impl GroupCommitHandle {
    fn panic_next_round(&self) {
        self.panic_in_lead.store(true, Ordering::Relaxed);
    }
}

#[test]
fn group_commit_io_error_permanently_poisons_committer() {
    let dir = fresh_dir("poison");
    let path = dir.join("readonly.wal");
    fs::write(&path, b"RVDW\x01\x00\x00\x00\x00\x00\x00\x00").expect("seed wal");
    // Open read-only so the leader's write_all fails with EBADF!
    let ro_file = OpenOptions::new().read(true).open(&path).expect("open ro");
    let gc = GroupCommitHandle::new(ro_file);

    let seq1 = gc.enqueue(b"record-1").expect("first enqueue succeeds");
    let err1 = gc.wait_synced(seq1).unwrap_err();
    assert!(
        matches!(err1, DataError::Timeout(_)),
        "a read-only file cannot be truncated either, so the outcome is unknown: {err1:?}"
    );

    // Subsequent enqueue MUST be rejected immediately (never silently advance past failure!).
    let err2 = gc.enqueue(b"record-2").unwrap_err();
    assert!(
        matches!(err2, DataError::Io(_)),
        "expected permanent poison Io error, got {err2:?}"
    );
}

#[test]
fn group_commit_wait_synced_rejects_unissued_token() {
    let dir = fresh_dir("unissued");
    let gc = GroupCommitHandle::new(rw_file(&dir.join("wal.bin")));
    let seq = gc.enqueue(b"one").unwrap();
    let err = gc.wait_synced(seq + 5).unwrap_err();
    assert!(matches!(err, DataError::InternalError(_)), "{err:?}");
    gc.wait_synced(seq).unwrap();
    assert_eq!(gc.synced_seq_fast(), seq);
}

/// Every writer checks, as `wait_synced` returns, that its record is already in the file;
/// returns `(writes, syncs)`.
fn concurrent_writers_land_in_token_order(threads: u32, per_thread: u32) -> (u64, u64) {
    let dir = fresh_dir("concurrent");
    let path = dir.join("wal.bin");
    let gc = Arc::new(GroupCommitHandle::new(rw_file(&path)));
    let handles = (0..threads)
        .map(|tid| {
            let (gc, path) = (gc.clone(), path.clone());
            thread::spawn(move || {
                (0..per_thread)
                    .map(|i| {
                        let mut chunk = [0u8; 8];
                        chunk[..4].copy_from_slice(&tid.to_le_bytes());
                        chunk[4..].copy_from_slice(&i.to_le_bytes());
                        let seq = gc.enqueue(&chunk).unwrap();
                        gc.wait_synced(seq).unwrap();
                        assert!(gc.synced_seq_fast() >= seq);
                        assert!(fs::metadata(&path).unwrap().len() >= seq * 8);
                        seq
                    })
                    .collect::<Vec<u64>>()
            })
        })
        .collect();
    let tokens: Vec<Vec<u64>> = join_all(handles).into_iter().map(|r| r.unwrap()).collect();
    let total = u64::from(threads * per_thread);
    assert_eq!(gc.synced_seq_fast(), total);
    let stats = gc.stats();
    assert_eq!(stats.records, total);

    let bytes = fs::read(&path).unwrap();
    assert_eq!(bytes.len() as u64, total * 8);
    let file_seqs: Vec<u64> = bytes
        .as_chunks::<8>()
        .0
        .iter()
        .map(|ch| {
            let tid = u32::from_le_bytes(ch[..4].try_into().unwrap());
            let i = u32::from_le_bytes(ch[4..].try_into().unwrap());
            tokens[tid as usize][i as usize]
        })
        .collect();
    assert_eq!(file_seqs, (1..=total).collect::<Vec<_>>());
    drop(gc);
    (total, stats.syncs)
}

#[test]
fn group_commit_concurrent_writers_land_in_token_order_and_share_syncs() {
    let (total, syncs) = concurrent_writers_land_in_token_order(16, 200);
    assert!(syncs < total, "{syncs} syncs for {total} writes");
}

/// Two writers with no think time: the leader keeps finishing as the other arrives.
#[test]
fn group_commit_two_writers_trading_leadership_lose_no_wakeup() {
    concurrent_writers_land_in_token_order(2, 1_000);
}

fn write_and_wait(gc: &GroupCommitHandle, records: usize) {
    let mut seq = 0;
    for _ in 0..records {
        seq = gc.enqueue(b"x").unwrap();
    }
    gc.wait_synced(seq).unwrap();
}

#[test]
fn group_commit_lone_writer_bursts_share_one_sync_and_never_wait_for_company() {
    let dir = fresh_dir("lone");
    let gc = GroupCommitHandle::new(rw_file(&dir.join("wal.bin")));
    for (done, burst) in [1, 16, 1, 3, 1, 1, 8, 1].into_iter().enumerate() {
        write_and_wait(&gc, burst);
        assert_eq!(gc.stats().syncs, done as u64 + 1);
    }
    let stats = gc.stats();
    assert_eq!((stats.coalesces, stats.gaps), (0, 0));
}

#[test]
fn group_commit_stops_waiting_for_company_two_syncs_after_it_leaves() {
    let dir = fresh_dir("company");
    let gc = Arc::new(GroupCommitHandle::new(rw_file(&dir.join("wal.bin"))));
    let writers = (0..8)
        .map(|_| {
            let gc = gc.clone();
            thread::spawn(move || (0..50).for_each(|_| write_and_wait(&gc, 1)))
        })
        .collect();
    join_all(writers).into_iter().for_each(|r| r.unwrap());
    let before = gc.stats().coalesces;
    (0..10).for_each(|_| write_and_wait(&gc, 1));
    let waited = gc.stats().coalesces - before;
    assert!(waited <= 2, "lone writer waited for company {waited} times");
}

#[test]
fn group_commit_writes_the_same_wal_bytes_as_the_buffered_writer() {
    let wal_bytes = |mode| {
        let dir = fresh_dir("format");
        {
            let log = LocalWalDataLog::open(&*dir, mode).unwrap();
            log.append(b"one").unwrap();
            log.append_enqueue_prefixed(b"pre", b"fixed").unwrap();
            log.append_batch(&[b"a".to_vec(), vec![7u8; 5_000]])
                .unwrap();
            log.advance_leader_term(LeaderTerm(9)).unwrap();
            log.append(b"").unwrap();
            log.flush().unwrap();
        }
        fs::read(dir.join("data.wal")).unwrap()
    };
    let buffered = wal_bytes(DurabilityMode::WalBuffered);
    assert_eq!(&buffered[..6], b"RVDW\x03\x00");
    assert_eq!(wal_bytes(DurabilityMode::WalFdatasyncGroupCommit), buffered);
}

/// The leader's write into a pipe succeeds and its `fdatasync` fails with `EINVAL`.
#[cfg(target_os = "linux")]
#[test]
fn group_commit_failed_sync_fails_every_waiter_and_never_advances() {
    let dir = fresh_dir("fail-after-ok");
    let path = dir.join("wal.bin");
    let gc = Arc::new(GroupCommitHandle::new(rw_file(&path)));
    let ok_seq = gc.enqueue(b"durable").unwrap();
    gc.wait_synced(ok_seq).unwrap();

    let (mut pipe_out, pipe_in) = std::io::pipe().unwrap();
    gc.pause_and_drain().unwrap();
    gc.resume(Some(File::from(std::os::fd::OwnedFd::from(pipe_in))));
    let waiters = (0..8)
        .map(|_| {
            let gc = gc.clone();
            thread::spawn(move || gc.enqueue(b"lost").and_then(|seq| gc.wait_synced(seq)))
        })
        .collect();
    for res in join_all(waiters) {
        let err = res.unwrap().unwrap_err();
        assert!(
            matches!(err, DataError::Io(_) | DataError::Timeout(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("os error 22"), "{err}");
    }
    assert_eq!(gc.synced_seq_fast(), ok_seq);
    assert!(gc.current_sync_seq().is_err());
    assert!(gc.enqueue(b"later").is_err());
    assert!(gc.pause_and_drain().is_err());
    drop(gc);
    let mut written = Vec::new();
    pipe_out.read_to_end(&mut written).unwrap();
    assert!(
        !written.is_empty() && written.chunks(4).all(|c| c == b"lost"),
        "{written:?}"
    );
    assert_eq!(fs::read(&path).unwrap(), b"durable");
}

fn fail_every_later_write(gc: &GroupCommitHandle, path: &Path) {
    gc.pause_and_drain().unwrap();
    gc.resume(Some(OpenOptions::new().read(true).open(path).unwrap()));
}

#[test]
fn group_commit_token_synced_before_a_failed_batch_still_waits_ok() {
    let dir = fresh_dir("synced-then-fail");
    let path = dir.join("wal.bin");
    let gc = GroupCommitHandle::new(rw_file(&path));
    let ok_seq = gc.enqueue(b"durable").unwrap();
    gc.wait_synced(ok_seq).unwrap();

    fail_every_later_write(&gc, &path);
    let lost = gc.enqueue(b"lost").unwrap();
    assert!(gc.wait_synced(lost).is_err());
    gc.wait_synced(ok_seq).unwrap();
    assert!(gc.is_synced(ok_seq).unwrap());
    assert!(gc.wait_synced(lost).is_err());
    assert!(gc.is_synced(lost).is_err());
    drop(gc);
    assert_eq!(fs::read(&path).unwrap(), b"durable");
}

#[test]
fn group_commit_leader_panic_poisons_the_log_and_wakes_every_waiter() {
    let dir = fresh_dir("leader-panic");
    let path = dir.join("wal.bin");
    let gc = Arc::new(GroupCommitHandle::new(rw_file(&path)));
    let ok_seq = gc.enqueue(b"durable").unwrap();
    gc.wait_synced(ok_seq).unwrap();

    gc.panic_next_round();
    let enqueued = Arc::new(Barrier::new(8));
    let writers = (0..8)
        .map(|_| {
            let (gc, enqueued) = (gc.clone(), enqueued.clone());
            thread::spawn(move || {
                let seq = gc.enqueue(b"lost").unwrap();
                enqueued.wait();
                gc.wait_synced(seq)
            })
        })
        .collect();
    let results = join_all(writers);
    assert_eq!(
        results.iter().filter(|r| r.is_err()).count(),
        1,
        "the leading writer panics"
    );
    for res in results.into_iter().flatten() {
        assert!(matches!(res, Err(DataError::Io(_))), "{res:?}");
    }
    assert_eq!(gc.synced_seq_fast(), ok_seq);
    gc.wait_synced(ok_seq).unwrap();
    assert!(gc.current_sync_seq().is_err());
    assert!(gc.enqueue(b"later").is_err());
    assert!(gc.pause_and_drain().is_err());
    drop(gc);
    assert_eq!(fs::read(&path).unwrap(), b"durable");
}

#[test]
fn group_commit_pause_holds_leaders_until_resume_installs_new_file() {
    let dir = fresh_dir("pause");
    let old_path = dir.join("old.bin");
    let new_path = dir.join("new.bin");
    let gc = Arc::new(GroupCommitHandle::new(rw_file(&old_path)));
    let a = gc.enqueue(b"A").unwrap();
    gc.pause_and_drain().unwrap();
    assert_eq!(gc.synced_seq_fast(), a);
    assert_eq!(fs::read(&old_path).unwrap(), b"A");

    let b = gc.enqueue(b"B").unwrap();
    let waiter = {
        let gc = gc.clone();
        thread::spawn(move || gc.wait_synced(b))
    };
    thread::sleep(Duration::from_millis(50));
    assert_eq!(gc.synced_seq_fast(), a, "a leader ran while paused");
    gc.resume(Some(rw_file(&new_path)));
    for res in join_all(vec![waiter]) {
        res.unwrap().unwrap();
    }
    drop(gc);
    assert_eq!(fs::read(&old_path).unwrap(), b"A");
    assert_eq!(fs::read(&new_path).unwrap(), b"B");
}

fn payloads(dir: &Path) -> Vec<Vec<u8>> {
    let log = LocalWalDataLog::open(dir, DurabilityMode::WalFdatasyncGroupCommit).unwrap();
    log.replay_from(1)
        .unwrap()
        .into_iter()
        .map(|e| e.payload)
        .collect()
}

/// `fails` syncs fail on purpose after `kept` is durable; returns the errors of the
/// failed write and of one refused after it, and the WAL length before the failure.
fn fail_after_kept(dir: &Path, fails: u32, batch: &[Vec<u8>]) -> (DataError, DataError, u64) {
    let log = LocalWalDataLog::open(dir, DurabilityMode::WalFdatasyncGroupCommit).unwrap();
    log.append(b"kept").unwrap();
    let len = fs::metadata(dir.join("data.wal")).unwrap().len();
    log.fail_next_syncs(fails);
    let failed = log.append_batch(batch).unwrap_err();
    let refused = log.append(b"refused").unwrap_err();
    (failed, refused, len)
}

#[test]
fn failed_sync_is_cut_off_the_log_and_reported_not_applied() {
    let dir = fresh_dir("cut-off");
    let (failed, refused, len) = fail_after_kept(&dir, 1, &[b"lost".to_vec()]);
    assert!(matches!(failed, DataError::Io(_)), "{failed:?}");
    assert!(failed.to_string().contains("injected"), "{failed}");
    assert!(matches!(refused, DataError::Io(_)), "{refused:?}");
    assert_eq!(fs::metadata(dir.join("data.wal")).unwrap().len(), len);
    assert_eq!(payloads(&dir), [b"kept".to_vec()]);
}

#[test]
fn failed_sync_that_cannot_be_cut_off_is_reported_outcome_unknown() {
    let dir = fresh_dir("unknown");
    let (failed, refused, _) = fail_after_kept(&dir, 2, &[b"maybe".to_vec()]);
    assert!(matches!(failed, DataError::Timeout(_)), "{failed:?}");
    assert!(failed.to_string().contains("outcome unknown"), "{failed}");
    assert!(matches!(refused, DataError::Io(_)), "{refused:?}");
    assert_eq!(payloads(&dir), [b"kept".to_vec(), b"maybe".to_vec()]);
}

#[test]
fn torn_tail_of_a_failed_batch_is_dropped_on_restart() {
    let dir = fresh_dir("torn");
    let batch = [b"whole".to_vec(), vec![7u8; 64]];
    let (failed, _, _) = fail_after_kept(&dir, 2, &batch);
    assert!(matches!(failed, DataError::Timeout(_)), "{failed:?}");
    let wal = dir.join("data.wal");
    let torn_len = fs::metadata(&wal).unwrap().len() - 30;
    OpenOptions::new()
        .write(true)
        .open(&wal)
        .unwrap()
        .set_len(torn_len)
        .unwrap();

    let whole = [b"kept".to_vec(), b"whole".to_vec()];
    {
        let log = LocalWalDataLog::open(&dir, DurabilityMode::WalFdatasyncGroupCommit).unwrap();
        assert!(fs::metadata(&wal).unwrap().len() < torn_len);
        assert_eq!(log.last_index(), 2);
        assert_eq!(log.append(b"after").unwrap(), 3);
    }
    assert_eq!(payloads(&dir), [&whole[..], &[b"after".to_vec()]].concat());
}

#[test]
fn buffered_mid_batch_failure_truncates_written_prefix_and_reports_not_applied() {
    let dir = fresh_dir("buffered-truncate");
    let log = LocalWalDataLog::open(&*dir, DurabilityMode::WalBuffered).unwrap();
    log.append(b"kept").unwrap();
    let wal = dir.join("data.wal");
    let len_before = fs::metadata(&wal).unwrap().len();

    log.fail_buffered_write_after(1, false);
    let batch_err = log
        .append_batch_enqueue(&[b"first".to_vec(), b"second".to_vec()])
        .unwrap_err();
    assert_eq!(batch_err.written_prefix, 0);
    assert!(matches!(batch_err.error, DataError::Io(_)), "{batch_err:?}");
    assert!(matches!(batch_err.error_for_record(0), DataError::Io(_)));
    assert!(matches!(batch_err.error_for_record(1), DataError::Io(_)));

    let refused = log.append(b"refused").unwrap_err();
    assert!(matches!(refused, DataError::Io(_)), "{refused:?}");
    assert_eq!(fs::metadata(&wal).unwrap().len(), len_before);
    drop(log);

    assert_eq!(payloads(&dir), [b"kept".to_vec()]);
}

#[test]
fn buffered_mid_batch_failure_when_truncate_fails_reports_prefix_timeout() {
    let dir = fresh_dir("buffered-truncate-fail");
    let log = LocalWalDataLog::open(&*dir, DurabilityMode::WalBuffered).unwrap();
    log.append(b"kept").unwrap();

    log.fail_buffered_write_after(1, true);
    let batch_err = log
        .append_batch_enqueue(&[b"first".to_vec(), b"second".to_vec()])
        .unwrap_err();
    assert_eq!(batch_err.written_prefix, 1);
    let first_err = batch_err.error_for_record(0);
    let second_err = batch_err.error_for_record(1);
    assert!(matches!(first_err, DataError::Timeout(_)), "{first_err:?}");
    assert!(first_err.outcome_unknown());
    assert!(matches!(second_err, DataError::Io(_)), "{second_err:?}");
    assert!(matches!(batch_err.into_data_error(), DataError::Timeout(_)));

    let refused = log.append(b"refused").unwrap_err();
    assert!(matches!(refused, DataError::Io(_)), "{refused:?}");
    drop(log);

    assert_eq!(payloads(&dir), [b"kept".to_vec(), b"first".to_vec()]);
}

#[test]
fn default_batch_enqueue_reports_written_prefix_on_mid_batch_failure() {
    struct FailOnSecond {
        inner: LocalWalDataLog,
        calls: AtomicU64,
    }
    impl DataLog for FailOnSecond {
        fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
            if self.calls.fetch_add(1, Ordering::Relaxed) == 1 {
                return Err(DataError::Io("injected second record failure".into()));
            }
            self.inner.append(payload)
        }
        fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
            self.append_batch_enqueue(payloads)
                .map(|(indices, _)| indices)
                .map_err(BatchEnqueueError::into_data_error)
        }
        fn replay_from(&self, from_index: u64) -> Result<Vec<DataLogEntry>, DataError> {
            self.inner.replay_from(from_index)
        }
        fn leader_term(&self) -> LeaderTerm {
            self.inner.leader_term()
        }
        fn advance_leader_term(&self, term: LeaderTerm) -> Result<LeaderTerm, DataError> {
            self.inner.advance_leader_term(term)
        }
        fn last_index(&self) -> u64 {
            self.inner.last_index()
        }
        fn compact_up_to(&self, up_to_index: u64) -> Result<(), DataError> {
            self.inner.compact_up_to(up_to_index)
        }
        fn flush(&self) -> Result<(), DataError> {
            self.inner.flush()
        }
    }

    let log = FailOnSecond {
        inner: LocalWalDataLog::in_memory(),
        calls: AtomicU64::new(0),
    };
    let err = log
        .append_batch_enqueue(&[b"a".to_vec(), b"b".to_vec(), b"c".to_vec()])
        .unwrap_err();
    assert_eq!(err.written_prefix, 1);
    assert!(matches!(err.error_for_record(0), DataError::Timeout(_)));
    assert!(matches!(err.error_for_record(1), DataError::Io(_)));
    assert!(matches!(err.error_for_record(2), DataError::Io(_)));
}
