#![forbid(unsafe_code)]

//! Comprehensive M9 integration tests for `rvisor-infra-volume` (Packages V1, V3, V4, V5, V6).

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobSlice, BlobStore, LocalDirStore};
use rvisor_infra_volume::{
    ByteRangeLock, CompactSwap, DirBatchOp, EXTENT_ALIGN, ExtentBacking, ExtentDelta,
    ExternalObjectStore, ExternalPin, HeldLease, InMemoryBucketStore, InodeId, LeaseMode,
    ListenEndpoint, LocalWalVolumeLog, LockKind, LockResult, ManualClock, OwnershipMap, QuotaKind,
    ROOT_INODE, RecallNotice, RecallReason, SessionId, VOLUME_PROTO_VERSION, VolumeClient,
    VolumeConfig, VolumeError, VolumeLog, VolumeMessage, VolumeRequest, VolumeRequestEnvelope,
    VolumeResponse, VolumeServer, VolumeService, VolumeServiceConfig, VolumeTreeSnapshot,
    WireVolumeError, walk_reachable_blobs,
};
use rvisor_protocol::{JobId, LeaderTerm, PlacementEpoch, WireError};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-infra-volume-it-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &PathBuf {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn job(seq: u64) -> JobId {
    JobId::new(1, seq)
}

fn call(
    svc: &VolumeService,
    session_id: SessionId,
    seq: u64,
    request: VolumeRequest,
) -> Result<VolumeResponse, VolumeError> {
    svc.execute(VolumeRequestEnvelope {
        session_id,
        seq,
        request,
    })
}

fn put_extent(store: &dyn BlobStore, file_offset: u64, bytes: &[u8]) -> ExtentDelta {
    let (blob_id, _) = store.put_data(bytes).expect("put_data");
    ExtentDelta {
        file_offset,
        len: bytes.len() as u64,
        backing: ExtentBacking::Blob(BlobSlice {
            blob_id,
            offset: 0,
            len: bytes.len() as u32,
        }),
    }
}

fn make_service(
    dir: &TempDir,
    clock: Arc<ManualClock>,
    bucket: Option<Arc<dyn ExternalObjectStore>>,
    cfg: VolumeServiceConfig,
) -> (
    Arc<LocalDirStore>,
    Arc<LocalWalVolumeLog>,
    Arc<VolumeService>,
) {
    let store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open blob store"));
    let log = Arc::new(LocalWalVolumeLog::open(dir.path().join("state")).expect("open wal"));
    let svc = Arc::new(
        VolumeService::open(store.clone(), log.clone(), clock, bucket, cfg)
            .expect("open volume service"),
    );
    (store, log, svc)
}

// ---------------------------------------------------------------------------
// 1. Multi-job close-to-open, exclusive lease recall, stale epoch fencing,
//    expected_base_versions, and writable shared mmap refusal (Demos 1, 3, 7)
// ---------------------------------------------------------------------------

#[test]
fn close_to_open_recall_stale_epoch_and_shared_mmap_rules() {
    let dir = TempDir::new("cto");
    let clock = Arc::new(ManualClock::new(1_000));
    let (store, _log, svc) =
        make_service(&dir, clock.clone(), None, VolumeServiceConfig::default());

    let vol = 10;
    svc.create_volume(vol, VolumeConfig::default()).unwrap();

    let (sess_a, term_a, _) = svc
        .open_session(vol, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();
    let (sess_b, _, _) = svc
        .open_session(vol, 0, job(2), PlacementEpoch(1), vec![])
        .unwrap();
    assert_eq!(term_a, LeaderTerm(1));

    // Job A creates `hello.txt`, acquires Exclusive lease, publishes bytes, and closes.
    let ino = match call(
        &svc,
        sess_a,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "hello.txt".into(),
            mode: 0o644,
            uid: 1000,
            gid: 1000,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };

    let ep_a1 = match call(
        &svc,
        sess_a,
        2,
        VolumeRequest::AcquireLease {
            inode: ino,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };

    // Writable shared mmap is allowed under Exclusive lease for A, refused for B.
    match call(
        &svc,
        sess_a,
        3,
        VolumeRequest::CheckWritableSharedMmap { inode: ino },
    )
    .unwrap()
    {
        VolumeResponse::WritableSharedMmapAllowed {
            allowed,
            holder_epoch,
        } => {
            assert!(allowed);
            assert_eq!(holder_epoch, Some(ep_a1));
        }
        other => panic!("unexpected: {other:?}"),
    }
    match call(
        &svc,
        sess_b,
        1,
        VolumeRequest::CheckWritableSharedMmap { inode: ino },
    )
    .unwrap()
    {
        VolumeResponse::WritableSharedMmapAllowed {
            allowed,
            holder_epoch,
        } => {
            assert!(!allowed);
            assert_eq!(holder_epoch, None);
        }
        other => panic!("unexpected: {other:?}"),
    }

    let payload_v1 = vec![b'A'; 4096];
    let pub1 = call(
        &svc,
        sess_a,
        4,
        VolumeRequest::Publish {
            inode: ino,
            lease_epoch: ep_a1,
            deltas: vec![put_extent(&*store, 0, &payload_v1)],
            mtime_unix_ms: 1_500,
            expected_base_versions: Some(vec![(0, 0)]),
        },
    )
    .unwrap();
    assert_eq!(
        pub1,
        VolumeResponse::Publish {
            new_size: 4096,
            committed_versions: vec![(0, 1)],
        }
    );

    call(
        &svc,
        sess_a,
        5,
        VolumeRequest::ReleaseLease {
            inode: ino,
            epoch: ep_a1,
        },
    )
    .unwrap();

    // Job B looks up and reads exact bytes.
    let looked = match call(
        &svc,
        sess_b,
        2,
        VolumeRequest::Lookup {
            parent: ROOT_INODE,
            name: "hello.txt".into(),
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(looked.inode, ino);
    assert_eq!(looked.size, 4096);
    assert_eq!(svc.read_file_bytes(vol, ino).unwrap(), payload_v1);

    // Demo 3: Job A holds Exclusive lease again; Job B opens for writing -> recalls A.
    let ep_a2 = match call(
        &svc,
        sess_a,
        6,
        VolumeRequest::AcquireLease {
            inode: ino,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };

    let pending = call(
        &svc,
        sess_b,
        3,
        VolumeRequest::AcquireLease {
            inode: ino,
            mode: LeaseMode::SharedWrite,
        },
    )
    .unwrap();
    assert_eq!(
        pending,
        VolumeResponse::LeasePendingRecall {
            holder_job_id: job(1),
        }
    );

    // Job A receives FileRecall, publishes dirty update, releases lease.
    let recalls = svc.poll_recalls(vol, job(1));
    assert_eq!(
        recalls,
        vec![RecallNotice::FileRecall {
            volume_id: vol,
            inode: ino,
            epoch: ep_a2,
            reason: RecallReason::WriteConflict,
        }]
    );

    // Stale expected_base_versions (expecting 0 when actual is 1) is rejected with ExtentVersionConflict.
    let payload_v2 = vec![b'B'; 4096];
    let conflict = call(
        &svc,
        sess_a,
        7,
        VolumeRequest::Publish {
            inode: ino,
            lease_epoch: ep_a2,
            deltas: vec![put_extent(&*store, 0, &payload_v2)],
            mtime_unix_ms: 2_000,
            expected_base_versions: Some(vec![(0, 0)]),
        },
    );
    assert!(matches!(
        conflict,
        Err(VolumeError::ExtentVersionConflict {
            inode,
            file_offset: 0,
            expected: 0,
            actual: 1,
        }) if inode == ino
    ));

    // With correct base version (1), publish succeeds -> version 2.
    call(
        &svc,
        sess_a,
        8,
        VolumeRequest::Publish {
            inode: ino,
            lease_epoch: ep_a2,
            deltas: vec![put_extent(&*store, 0, &payload_v2)],
            mtime_unix_ms: 2_000,
            expected_base_versions: Some(vec![(0, 1)]),
        },
    )
    .unwrap();
    call(
        &svc,
        sess_a,
        9,
        VolumeRequest::ReleaseLease {
            inode: ino,
            epoch: ep_a2,
        },
    )
    .unwrap();

    // Job B now acquires SharedWrite lease and sees version 2 + updated bytes.
    let ep_b1 = match call(
        &svc,
        sess_b,
        4,
        VolumeRequest::AcquireLease {
            inode: ino,
            mode: LeaseMode::SharedWrite,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted {
            epoch,
            size,
            extents,
            ..
        } => {
            assert_eq!(size, 4096);
            let versions: Vec<(u64, u64)> =
                extents.iter().map(|e| (e.file_offset, e.version)).collect();
            assert_eq!(versions, vec![(0, 2)]);
            epoch
        }
        other => panic!("unexpected: {other:?}"),
    };

    // Under SharedWrite lease, writable shared mmap is refused (prevents silent WAL corruption).
    match call(
        &svc,
        sess_b,
        5,
        VolumeRequest::CheckWritableSharedMmap { inode: ino },
    )
    .unwrap()
    {
        VolumeResponse::WritableSharedMmapAllowed { allowed, .. } => assert!(!allowed),
        other => panic!("unexpected: {other:?}"),
    }

    // Partitioned Job A's late publish with old epoch `ep_a2` is fenced with StaleLeaseEpoch!
    let late = call(
        &svc,
        sess_a,
        10,
        VolumeRequest::Publish {
            inode: ino,
            lease_epoch: ep_a2,
            deltas: vec![put_extent(&*store, 0, &vec![b'X'; 4096])],
            mtime_unix_ms: 3_000,
            expected_base_versions: None,
        },
    );
    assert!(matches!(late, Err(VolumeError::StaleLeaseEpoch { .. })));

    // Data remains untouched at Job A's committed v2 until B publishes.
    assert_eq!(svc.read_file_bytes(vol, ino).unwrap(), payload_v2);
    call(
        &svc,
        sess_b,
        6,
        VolumeRequest::ReleaseLease {
            inode: ino,
            epoch: ep_b1,
        },
    )
    .unwrap();
}

// ---------------------------------------------------------------------------
// 2. Directory leases (V3, B:F15.2): reserved inodes, nested dirs, lookup/readdir/getattr
//    recalls, batch publish, and deadlock-free / loop-free opposed renames
// ---------------------------------------------------------------------------

#[test]
fn directory_leases_nested_dirs_recall_and_opposed_renames() {
    let dir = TempDir::new("dirlease");
    let clock = Arc::new(ManualClock::new(10_000));
    let (store, _log, svc) = make_service(&dir, clock, None, VolumeServiceConfig::default());

    let vol = 20;
    svc.create_volume(vol, VolumeConfig::default()).unwrap();
    let (sess_a, _, _) = svc
        .open_session(vol, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();
    let (sess_b, _, _) = svc
        .open_session(vol, 0, job(2), PlacementEpoch(1), vec![])
        .unwrap();

    // Create two top-level dirs `dir_a` and `dir_b`.
    let dir_a = match call(
        &svc,
        sess_a,
        1,
        VolumeRequest::Mkdir {
            parent: ROOT_INODE,
            name: "dir_a".into(),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };
    let dir_b = match call(
        &svc,
        sess_b,
        1,
        VolumeRequest::Mkdir {
            parent: ROOT_INODE,
            name: "dir_b".into(),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };

    // Job A acquires directory lease on `dir_a` with 50 reserved inodes.
    let (dir_ep, ino_start, ino_count) = match call(
        &svc,
        sess_a,
        2,
        VolumeRequest::AcquireDirLease {
            dir_inode: dir_a,
            reserved_ino_count: 50,
        },
    )
    .unwrap()
    {
        VolumeResponse::DirLeaseGranted {
            epoch,
            ino_start,
            ino_count,
            ..
        } => (epoch, ino_start, ino_count),
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(ino_count, 50);

    // Out-of-range inode in PublishDirBatch is rejected cleanly.
    let bad_ino = call(
        &svc,
        sess_a,
        3,
        VolumeRequest::PublishDirBatch {
            dir_inode: dir_a,
            epoch: dir_ep,
            ops: vec![DirBatchOp::Mkdir {
                parent: dir_a,
                inode: ino_start + 500,
                name: "bad".into(),
                mode: 0o755,
                uid: 0,
                gid: 0,
                mtime_unix_ms: 10_001,
            }],
        },
    );
    assert!(matches!(bad_ino, Err(VolumeError::PermissionDenied(_))));

    // Job A creates a nested directory `sub` + file `sub/file1.txt` inside a single batch.
    let sub_ino = ino_start;
    let file1_ino = ino_start + 1;
    let file2_ino = ino_start + 2;
    let data1 = b"created-under-dir-lease-nested".to_vec();
    let link = |inode, name: &str, target: &[u8]| DirBatchOp::Symlink {
        parent: sub_ino,
        inode,
        name: name.into(),
        target: target.to_vec(),
        mode: 0o777,
        uid: 0,
        gid: 0,
        mtime_unix_ms: 10_002,
    };
    for target in [b"a\0b".to_vec(), vec![b'x'; 4096]] {
        let bad_batch = VolumeRequest::PublishDirBatch {
            dir_inode: dir_a,
            epoch: dir_ep,
            ops: vec![DirBatchOp::Symlink {
                parent: dir_a,
                inode: ino_start,
                name: "bad-link".into(),
                target,
                mode: 0o777,
                uid: 0,
                gid: 0,
                mtime_unix_ms: 10_002,
            }],
        };
        assert!(matches!(
            call(&svc, sess_a, 31, bad_batch),
            Err(VolumeError::InvalidArgument(_))
        ));
    }
    let batch1 = call(
        &svc,
        sess_a,
        4,
        VolumeRequest::PublishDirBatch {
            dir_inode: dir_a,
            epoch: dir_ep,
            ops: vec![
                DirBatchOp::Mkdir {
                    parent: dir_a,
                    inode: sub_ino,
                    name: "sub".into(),
                    mode: 0o755,
                    uid: 0,
                    gid: 0,
                    mtime_unix_ms: 10_002,
                },
                link(ino_start + 3, "relative", b"../../x"),
                DirBatchOp::CreateFile {
                    parent: sub_ino,
                    inode: file1_ino,
                    name: "file1.txt".into(),
                    mode: 0o644,
                    uid: 0,
                    gid: 0,
                    extents: vec![put_extent(&*store, 0, &data1)],
                    size: data1.len() as u64,
                    mtime_unix_ms: 10_002,
                },
            ],
        },
    )
    .unwrap();
    assert_eq!(batch1, VolumeResponse::PublishDirBatch { applied: 3 });

    // Nested dir `sub` is automatically leased to Job A: Job B's Lookup, Readdir, and Getattr
    // on BOTH `dir_a` and `sub` trigger DirRecall and return DirLeasePendingRecall!
    assert!(matches!(
        call(
            &svc,
            sess_b,
            2,
            VolumeRequest::Lookup {
                parent: sub_ino,
                name: "file1.txt".into(),
            }
        ),
        Err(VolumeError::DirLeasePendingRecall { dir_inode, holder_job_id })
            if dir_inode == dir_a && holder_job_id == job(1)
    ));
    assert!(matches!(
        call(&svc, sess_b, 3, VolumeRequest::Readdir { dir: sub_ino }),
        Err(VolumeError::DirLeasePendingRecall { dir_inode, .. }) if dir_inode == dir_a
    ));
    assert!(matches!(
        call(&svc, sess_b, 4, VolumeRequest::Getattr { inode: sub_ino }),
        Err(VolumeError::DirLeasePendingRecall { dir_inode, .. }) if dir_inode == dir_a
    ));

    // Job A receives DirRecall, flushes one more local file `top.txt`, and releases the dir lease.
    let recalls = svc.poll_recalls(vol, job(1));
    assert_eq!(
        recalls,
        vec![RecallNotice::DirRecall {
            volume_id: vol,
            dir_inode: dir_a,
            epoch: dir_ep,
            reason: RecallReason::DirLookup,
        }]
    );

    let data2 = b"flushed-on-recall".to_vec();
    call(
        &svc,
        sess_a,
        5,
        VolumeRequest::PublishDirBatch {
            dir_inode: dir_a,
            epoch: dir_ep,
            ops: vec![
                link(ino_start + 4, "absolute", b"/etc/passwd"),
                DirBatchOp::CreateFile {
                    parent: dir_a,
                    inode: file2_ino,
                    name: "top.txt".into(),
                    mode: 0o644,
                    uid: 0,
                    gid: 0,
                    extents: vec![put_extent(&*store, 0, &data2)],
                    size: data2.len() as u64,
                    mtime_unix_ms: 10_005,
                },
            ],
        },
    )
    .unwrap();
    call(
        &svc,
        sess_a,
        6,
        VolumeRequest::ReleaseDirLease {
            dir_inode: dir_a,
            epoch: dir_ep,
        },
    )
    .unwrap();

    // Job B now sees `sub/file1.txt` and `top.txt` immediately and reads exact bytes!
    let entries = match call(&svc, sess_b, 5, VolumeRequest::Readdir { dir: dir_a }).unwrap() {
        VolumeResponse::Readdir { entries } => entries,
        other => panic!("unexpected: {other:?}"),
    };
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["sub", "top.txt"]);
    assert_eq!(svc.read_file_bytes(vol, file1_ino).unwrap(), data1);
    assert_eq!(svc.read_file_bytes(vol, file2_ino).unwrap(), data2);

    for (name, target) in [
        ("relative", b"../../x".as_slice()),
        ("absolute", b"/etc/passwd"),
    ] {
        let VolumeResponse::Attr { attr } = call(
            &svc,
            sess_b,
            0,
            VolumeRequest::Lookup {
                parent: sub_ino,
                name: name.into(),
            },
        )
        .unwrap() else {
            panic!("expected symlink")
        };
        assert_eq!(attr.kind, rvisor_infra_volume::FileKind::Symlink);
        assert_eq!(attr.symlink_target.as_deref(), Some(target));
    }

    // Cycle detection on Rename: moving `dir_a` into its own descendant `sub` MUST fail!
    let loop_err = call(
        &svc,
        sess_a,
        7,
        VolumeRequest::Rename {
            old_parent: ROOT_INODE,
            old_name: "dir_a".into(),
            new_parent: sub_ino,
            new_name: "cycle".into(),
        },
    );
    assert!(matches!(
        loop_err,
        Err(VolumeError::LoopDetected { src, dst_parent })
            if src == dir_a && dst_parent == sub_ino
    ));

    // Opposed cross-directory renames run concurrently across threads without deadlock or cycles!
    let svc1 = Arc::clone(&svc);
    let svc2 = Arc::clone(&svc);
    let t1 = thread::spawn(move || {
        call(
            &svc1,
            sess_a,
            8,
            VolumeRequest::Rename {
                old_parent: ROOT_INODE,
                old_name: "dir_a".into(),
                new_parent: dir_b,
                new_name: "moved_a".into(),
            },
        )
    });
    let t2 = thread::spawn(move || {
        call(
            &svc2,
            sess_b,
            6,
            VolumeRequest::Rename {
                old_parent: ROOT_INODE,
                old_name: "dir_b".into(),
                new_parent: dir_a,
                new_name: "moved_b".into(),
            },
        )
    });
    let r1 = t1.join().expect("thread 1");
    let r2 = t2.join().expect("thread 2");

    // Exactly one succeeds and the other is rejected with LoopDetected (never both succeed!).
    match (r1, r2) {
        (
            Ok(VolumeResponse::Renamed {
                attr,
                replaced_inode,
            }),
            Err(VolumeError::LoopDetected { .. }),
        ) => {
            assert_eq!(attr.inode, dir_a);
            assert_eq!(attr.parent, dir_b);
            assert_eq!(replaced_inode, None);
        }
        (
            Err(VolumeError::LoopDetected { .. }),
            Ok(VolumeResponse::Renamed {
                attr,
                replaced_inode,
            }),
        ) => {
            assert_eq!(attr.inode, dir_b);
            assert_eq!(attr.parent, dir_a);
            assert_eq!(replaced_inode, None);
        }
        other => panic!("expected one Ok(Renamed) and one LoopDetected, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 3. Advisory byte-range locks (conflict/split/merge), HandoverLocks on recall,
//    and monotonic Publish size preservation (B:F14)
// ---------------------------------------------------------------------------

#[test]
fn advisory_locks_split_merge_handover_and_monotonic_publish_size() {
    let dir = TempDir::new("sqlite-locks");
    let clock = Arc::new(ManualClock::new(20_000));
    let (store, _log, svc) = make_service(&dir, clock, None, VolumeServiceConfig::default());

    let vol = 30;
    svc.create_volume(vol, VolumeConfig::default()).unwrap();
    let (sess_a, _, _) = svc
        .open_session(vol, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();
    let (sess_b, _, _) = svc
        .open_session(vol, 0, job(2), PlacementEpoch(1), vec![])
        .unwrap();

    let db_ino = match call(
        &svc,
        sess_a,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "app.sqlite".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };

    // Part A: Byte-range lock conflict / split / merge / downgrade keyed by (job_id, owner).
    // Owner 10 in Job A locks Exclusive [0, 100).
    let r = call(
        &svc,
        sess_a,
        2,
        VolumeRequest::Lock {
            inode: db_ino,
            owner: 10,
            kind: LockKind::Exclusive,
            start: 0,
            len: 100,
        },
    )
    .unwrap();
    assert!(matches!(
        r,
        VolumeResponse::Lock {
            result: LockResult::Acquired,
            ..
        }
    ));

    // Different owner (11) in SAME Job A contends on [50, 60)!
    let r = call(
        &svc,
        sess_a,
        3,
        VolumeRequest::Lock {
            inode: db_ino,
            owner: 11,
            kind: LockKind::Shared,
            start: 50,
            len: 10,
        },
    )
    .unwrap();
    assert!(matches!(
        r,
        VolumeResponse::Lock {
            result: LockResult::Contended,
            ..
        }
    ));

    // Owner 10 unlocks middle [20, 40) -> splits into [0, 20) and [40, 100).
    call(
        &svc,
        sess_a,
        4,
        VolumeRequest::Lock {
            inode: db_ino,
            owner: 10,
            kind: LockKind::Unlock,
            start: 20,
            len: 20,
        },
    )
    .unwrap();

    // Job B acquires Exclusive [20, 40) cleanly, but contends on [35, 45).
    assert!(matches!(
        call(
            &svc,
            sess_b,
            1,
            VolumeRequest::Lock {
                inode: db_ino,
                owner: 1,
                kind: LockKind::Exclusive,
                start: 20,
                len: 20,
            },
        )
        .unwrap(),
        VolumeResponse::Lock {
            result: LockResult::Acquired,
            ..
        }
    ));
    assert!(matches!(
        call(
            &svc,
            sess_b,
            2,
            VolumeRequest::Lock {
                inode: db_ino,
                owner: 1,
                kind: LockKind::Exclusive,
                start: 35,
                len: 10,
            },
        )
        .unwrap(),
        VolumeResponse::Lock {
            result: LockResult::Contended,
            ..
        }
    ));

    // Owner 10 extends [40, 100) with [100, 150) -> merges into single [40, 150) interval.
    call(
        &svc,
        sess_a,
        5,
        VolumeRequest::Lock {
            inode: db_ino,
            owner: 10,
            kind: LockKind::Exclusive,
            start: 100,
            len: 50,
        },
    )
    .unwrap();
    // Owner 10 downgrades [0, 20) to Shared -> Job B acquires Shared [0, 20).
    call(
        &svc,
        sess_a,
        6,
        VolumeRequest::Lock {
            inode: db_ino,
            owner: 10,
            kind: LockKind::Shared,
            start: 0,
            len: 20,
        },
    )
    .unwrap();
    assert!(matches!(
        call(
            &svc,
            sess_b,
            3,
            VolumeRequest::Lock {
                inode: db_ino,
                owner: 2,
                kind: LockKind::Shared,
                start: 0,
                len: 20,
            },
        )
        .unwrap(),
        VolumeResponse::Lock {
            result: LockResult::Acquired,
            ..
        }
    ));

    // Verify merged intervals for owner 10: [0,20) Shared + [40,150) Exclusive.
    let a_locks: Vec<ByteRangeLock> = svc
        .list_locks(vol, db_ino)
        .unwrap()
        .into_iter()
        .filter(|(j, l)| *j == job(1) && l.owner == 10)
        .map(|(_, l)| l)
        .collect();
    assert_eq!(
        a_locks,
        vec![
            ByteRangeLock {
                owner: 10,
                kind: LockKind::Shared,
                start: 0,
                len: 20,
            },
            ByteRangeLock {
                owner: 10,
                kind: LockKind::Exclusive,
                start: 40,
                len: 110,
            },
        ]
    );

    // Clear all locks before testing HandoverLocks.
    call(
        &svc,
        sess_a,
        7,
        VolumeRequest::Lock {
            inode: db_ino,
            owner: 10,
            kind: LockKind::Unlock,
            start: 0,
            len: 0,
        },
    )
    .unwrap();
    call(
        &svc,
        sess_b,
        4,
        VolumeRequest::Lock {
            inode: db_ino,
            owner: 1,
            kind: LockKind::Unlock,
            start: 0,
            len: 0,
        },
    )
    .unwrap();
    call(
        &svc,
        sess_b,
        5,
        VolumeRequest::Lock {
            inode: db_ino,
            owner: 2,
            kind: LockKind::Unlock,
            start: 0,
            len: 0,
        },
    )
    .unwrap();

    // Part B: Exclusive lease local locking + HandoverLocks on recall (`B:F14.5`).
    let ep_a = match call(
        &svc,
        sess_a,
        8,
        VolumeRequest::AcquireLease {
            inode: db_ino,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };

    // Job B requests Exclusive lock on SQLite reserved byte -> recalls Job A's Exclusive lease!
    let lock_recall = call(
        &svc,
        sess_b,
        6,
        VolumeRequest::Lock {
            inode: db_ino,
            owner: 77,
            kind: LockKind::Exclusive,
            start: 1_073_741_824,
            len: 1,
        },
    );
    assert!(matches!(
        lock_recall,
        Err(VolumeError::LeasePendingRecall { inode, holder_job_id })
            if inode == db_ino && holder_job_id == job(1)
    ));
    assert_eq!(svc.poll_recalls(vol, job(1)).len(), 1);

    // Job A hands over its local SQLite RESERVED lock, publishes 16 KiB, and releases lease.
    call(
        &svc,
        sess_a,
        9,
        VolumeRequest::HandoverLocks {
            inode: db_ino,
            lease_epoch: ep_a,
            locks: vec![ByteRangeLock {
                owner: 55,
                kind: LockKind::Exclusive,
                start: 1_073_741_824,
                len: 1,
            }],
        },
    )
    .unwrap();
    let page_16k = vec![0x42; 16 * 1024];
    call(
        &svc,
        sess_a,
        10,
        VolumeRequest::Publish {
            inode: db_ino,
            lease_epoch: ep_a,
            deltas: vec![put_extent(&*store, 0, &page_16k)],
            mtime_unix_ms: 21_000,
            expected_base_versions: None,
        },
    )
    .unwrap();
    call(
        &svc,
        sess_a,
        11,
        VolumeRequest::ReleaseLease {
            inode: db_ino,
            epoch: ep_a,
        },
    )
    .unwrap();

    // Job B retries Lock -> Contended because Job A's handed-over lock is active, AND B sees revalidated size 16384!
    match call(
        &svc,
        sess_b,
        7,
        VolumeRequest::Lock {
            inode: db_ino,
            owner: 77,
            kind: LockKind::Exclusive,
            start: 1_073_741_824,
            len: 1,
        },
    )
    .unwrap()
    {
        VolumeResponse::Lock {
            result,
            revalidated_size,
            ..
        } => {
            assert_eq!(result, LockResult::Contended);
            assert_eq!(revalidated_size, 16 * 1024);
        }
        other => panic!("unexpected: {other:?}"),
    }

    // Job A unlocks -> Job B acquires immediately.
    call(
        &svc,
        sess_a,
        12,
        VolumeRequest::Lock {
            inode: db_ino,
            owner: 55,
            kind: LockKind::Unlock,
            start: 1_073_741_824,
            len: 1,
        },
    )
    .unwrap();
    assert!(matches!(
        call(
            &svc,
            sess_b,
            8,
            VolumeRequest::Lock {
                inode: db_ino,
                owner: 77,
                kind: LockKind::Exclusive,
                start: 1_073_741_824,
                len: 1,
            },
        )
        .unwrap(),
        VolumeResponse::Lock {
            result: LockResult::Acquired,
            ..
        }
    ));

    // Part C: Monotonic publish size preservation (`B:F14.4`).
    // Both A and B acquire SharedWrite. File is 16 KiB. B publishes only [0, 4096) -> size MUST stay 16 KiB!
    let ep_a_sw = match call(
        &svc,
        sess_a,
        13,
        VolumeRequest::AcquireLease {
            inode: db_ino,
            mode: LeaseMode::SharedWrite,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };
    let ep_b_sw = match call(
        &svc,
        sess_b,
        9,
        VolumeRequest::AcquireLease {
            inode: db_ino,
            mode: LeaseMode::SharedWrite,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };

    let patch_4k = vec![0x99; 4096];
    let pub_b = call(
        &svc,
        sess_b,
        10,
        VolumeRequest::Publish {
            inode: db_ino,
            lease_epoch: ep_b_sw,
            deltas: vec![put_extent(&*store, 0, &patch_4k)],
            mtime_unix_ms: 22_000,
            expected_base_versions: None,
        },
    )
    .unwrap();
    assert_eq!(
        pub_b,
        VolumeResponse::Publish {
            new_size: 16 * 1024,
            committed_versions: vec![(0, 2)],
        }
    );

    // Bytes [0..4096) have B's update, [4096..16384) still have A's data!
    let bytes = svc.read_file_bytes(vol, db_ino).unwrap();
    assert_eq!(bytes.len(), 16 * 1024);
    assert_eq!(&bytes[..4096], &patch_4k[..]);
    assert_eq!(&bytes[4096..], &vec![0x42; 12 * 1024][..]);

    // Only explicit Truncate shrinks file size.
    call(
        &svc,
        sess_a,
        14,
        VolumeRequest::Truncate {
            inode: db_ino,
            new_size: 8192,
            lease_epoch: Some(ep_a_sw),
            mtime_unix_ms: 23_000,
        },
    )
    .unwrap();
    assert_eq!(svc.read_file_bytes(vol, db_ino).unwrap().len(), 8192);
}

// ---------------------------------------------------------------------------
// 4. Constant-time SnapshotVolume(quiesce=false) vs quiesce=true, VolumeTreeNode
//    roundtrip, and GC root completeness (B:F13, B:F15.1, Demos 4 & 9)
// ---------------------------------------------------------------------------

#[test]
fn snapshots_quiesce_and_gc_root_completeness() {
    let dir = TempDir::new("snap-gc");
    let clock = Arc::new(ManualClock::new(30_000));
    let (store, _log, svc) = make_service(&dir, clock, None, VolumeServiceConfig::default());

    let vol = 40;
    // Large flush threshold so newly published blobs sit in unflushed_tail_blobs before flush!
    svc.create_volume(
        vol,
        VolumeConfig {
            flush_threshold_ops: 1000,
            ..VolumeConfig::default()
        },
    )
    .unwrap();

    let (sess_a, _, _) = svc
        .open_session(vol, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();

    let f1 = match call(
        &svc,
        sess_a,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "f1.bin".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };
    let ep1 = match call(
        &svc,
        sess_a,
        2,
        VolumeRequest::AcquireLease {
            inode: f1,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };

    let data_v1 = vec![0x11; 4096];
    call(
        &svc,
        sess_a,
        3,
        VolumeRequest::Publish {
            inode: f1,
            lease_epoch: ep1,
            deltas: vec![put_extent(&*store, 0, &data_v1)],
            mtime_unix_ms: 30_100,
            expected_base_versions: None,
        },
    )
    .unwrap();

    // Job A STILL holds exclusive lease ep1!
    // Snapshot with quiesce=false completes IMMEDIATELY in O(1) without recalling A.
    let (_snap1_id, snap1_root, snap1_idx) = svc.snapshot_volume(vol, false).unwrap();
    assert!(snap1_idx > 0);
    assert!(svc.poll_recalls(vol, job(1)).is_empty());
    assert_eq!(
        svc.read_snapshot_file_bytes(snap1_root, f1).unwrap(),
        data_v1
    );

    // Snapshot with quiesce=true recalls Job A and waits for A's dirty publish!
    // Exercise multi-threaded `snapshot_volume_wait` while Job A responds on another thread.
    let svc_bg = Arc::clone(&svc);
    let store_bg = Arc::clone(&store);
    let data_v2 = vec![0x22; 4096];
    let data_v2_bg = data_v2.clone();
    let writer_thread = thread::spawn(move || {
        // Wait until SnapshotQuiesce recall arrives.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let recalls = svc_bg.poll_recalls(vol, job(1));
            if recalls.iter().any(|r| {
                matches!(
                    r,
                    RecallNotice::FileRecall {
                        inode,
                        reason: RecallReason::SnapshotQuiesce,
                        ..
                    } if *inode == f1
                )
            }) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for quiesce recall"
            );
            thread::sleep(Duration::from_millis(5));
        }

        // Publish dirty v2 and release lease.
        call(
            &svc_bg,
            sess_a,
            4,
            VolumeRequest::Publish {
                inode: f1,
                lease_epoch: ep1,
                deltas: vec![put_extent(&*store_bg, 0, &data_v2_bg)],
                mtime_unix_ms: 30_200,
                expected_base_versions: None,
            },
        )
        .unwrap();
        call(
            &svc_bg,
            sess_a,
            5,
            VolumeRequest::ReleaseLease {
                inode: f1,
                epoch: ep1,
            },
        )
        .unwrap();
    });

    let (_snap2_id, snap2_root, snap2_idx) = svc
        .snapshot_volume_wait(vol, true, Duration::from_secs(5))
        .unwrap();
    writer_thread.join().expect("writer thread");
    assert!(snap2_idx > snap1_idx);
    assert_eq!(
        svc.read_snapshot_file_bytes(snap2_root, f1).unwrap(),
        data_v2
    );
    // Original snap1 still holds v1 cleanly!
    assert_eq!(
        svc.read_snapshot_file_bytes(snap1_root, f1).unwrap(),
        data_v1
    );

    // Now publish a third version WITHOUT flushing or taking a snapshot (stays in unflushed_tail_blobs!).
    let ep2 = match call(
        &svc,
        sess_a,
        6,
        VolumeRequest::AcquireLease {
            inode: f1,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };
    let data_v3 = vec![0x33; 4096];
    let (blob_v3, _) = store.put_data(&data_v3).unwrap();
    call(
        &svc,
        sess_a,
        7,
        VolumeRequest::Publish {
            inode: f1,
            lease_epoch: ep2,
            deltas: vec![ExtentDelta {
                file_offset: 0,
                len: 4096,
                backing: ExtentBacking::Blob(BlobSlice {
                    blob_id: blob_v3,
                    offset: 0,
                    len: 4096,
                }),
            }],
            mtime_unix_ms: 30_300,
            expected_base_versions: None,
        },
    )
    .unwrap();

    // Plant an unreferenced garbage blob in BlobStore to verify GC sweeps ONLY dead blobs.
    let (dead_blob, _) = store.put_data(b"unreferenced-orphan-garbage").unwrap();

    // Demo 9 / B:F13: Query GC roots, walk ONLY envelope headers, sweep everything unreachable!
    let roots = svc.gc_roots(vol).unwrap();
    assert!(roots.root_index_blobs.contains(&snap1_root));
    assert!(roots.root_index_blobs.contains(&snap2_root));
    assert!(roots.unflushed_tail_blobs.contains(&blob_v3));

    let reachable = walk_reachable_blobs(
        &*store,
        &roots.root_index_blobs,
        &roots.unflushed_tail_blobs,
    )
    .unwrap();
    assert!(reachable.contains(&blob_v3));
    assert!(!reachable.contains(&dead_blob));

    for (blob_id, _) in store.list(None).unwrap() {
        if !reachable.contains(&blob_id) {
            store.delete(&blob_id, None).unwrap();
        }
    }

    // Dead blob swept; 100% of live published data AND all snapshots survive intact!
    assert!(store.head(&dead_blob).unwrap().is_none());
    assert_eq!(svc.read_file_bytes(vol, f1).unwrap(), data_v3);
    assert_eq!(
        svc.read_snapshot_file_bytes(snap1_root, f1).unwrap(),
        data_v1
    );
    assert_eq!(
        svc.read_snapshot_file_bytes(snap2_root, f1).unwrap(),
        data_v2
    );

    // Roundtrip VolumeTreeNode snapshot check.
    let (tree_snap2, _) = VolumeTreeSnapshot::load(&*store, snap2_root).unwrap();
    assert_eq!(tree_snap2.volume_id, vol);
    assert_eq!(tree_snap2.inodes[&f1].attr.size, 4096);
}

// ---------------------------------------------------------------------------
// 5. Session placement-epoch fencing (S:D7.3) & sequence idempotency on retry
// ---------------------------------------------------------------------------

#[test]
fn session_placement_epoch_fencing_and_sequence_idempotency() {
    let dir = TempDir::new("session-fence");
    let clock = Arc::new(ManualClock::new(40_000));
    let (store, _log, svc) = make_service(&dir, clock, None, VolumeServiceConfig::default());

    let vol = 50;
    svc.create_volume(vol, VolumeConfig::default()).unwrap();

    let (s1, _, _) = svc
        .open_session(vol, 0, job(9), PlacementEpoch(1), vec![])
        .unwrap();

    // Exclusive create with seq=1; retrying same (s1, seq=1) returns exact cached reply!
    let r1 = call(
        &svc,
        s1,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "once.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap();
    let r1_retry = call(
        &svc,
        s1,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "once.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap();
    assert_eq!(r1, r1_retry);
    let ino = match r1 {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };

    // Acquire lease and publish with seq=3; retrying seq=3 does NOT double-increment version!
    let ep = match call(
        &svc,
        s1,
        2,
        VolumeRequest::AcquireLease {
            inode: ino,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };

    let delta = put_extent(&*store, 0, &vec![0x55; 4096]);
    let p1 = call(
        &svc,
        s1,
        3,
        VolumeRequest::Publish {
            inode: ino,
            lease_epoch: ep,
            deltas: vec![delta.clone()],
            mtime_unix_ms: 40_100,
            expected_base_versions: Some(vec![(0, 0)]),
        },
    )
    .unwrap();
    let p1_retry = call(
        &svc,
        s1,
        3,
        VolumeRequest::Publish {
            inode: ino,
            lease_epoch: ep,
            deltas: vec![delta],
            mtime_unix_ms: 40_100,
            expected_base_versions: Some(vec![(0, 0)]),
        },
    )
    .unwrap();
    assert_eq!(p1, p1_retry);
    assert_eq!(
        p1,
        VolumeResponse::Publish {
            new_size: 4096,
            committed_versions: vec![(0, 1)],
        }
    );

    // Move job to new worker (PlacementEpoch(2)), re-presenting held lease + one bogus stale lease.
    let stale_held = HeldLease::File {
        inode: ino,
        mode: LeaseMode::Exclusive,
        epoch: 9999,
    };
    let valid_held = HeldLease::File {
        inode: ino,
        mode: LeaseMode::Exclusive,
        epoch: ep,
    };
    let (s2, _, revoked) = svc
        .open_session(
            vol,
            0,
            job(9),
            PlacementEpoch(2),
            vec![valid_held, stale_held],
        )
        .unwrap();
    assert_ne!(s1, s2);
    assert_eq!(revoked, vec![stale_held]);

    // Stale placement epoch cannot hijack active session!
    assert!(matches!(
        svc.open_session(vol, 0, job(9), PlacementEpoch(1), vec![]),
        Err(VolumeError::StalePlacementEpoch {
            current: PlacementEpoch(2),
            offered: PlacementEpoch(1),
        })
    ));

    // Old session s1 is immediately fenced!
    assert!(matches!(
        call(&svc, s1, 4, VolumeRequest::Getattr { inode: ino }),
        Err(VolumeError::StaleSession(sid)) if sid == s1
    ));

    // New session s2 keeps the job's lease and can publish smoothly.
    let p2 = call(
        &svc,
        s2,
        1,
        VolumeRequest::Publish {
            inode: ino,
            lease_epoch: ep,
            deltas: vec![put_extent(&*store, 4096, &vec![0x66; 4096])],
            mtime_unix_ms: 40_200,
            expected_base_versions: None,
        },
    )
    .unwrap();
    assert_eq!(
        p2,
        VolumeResponse::Publish {
            new_size: 8192,
            committed_versions: vec![(4096, 1)],
        }
    );
}

// ---------------------------------------------------------------------------
// 6. Two-part recall timing (silence vs progress), AnnouncePause, and
//    on_leader_change() grace extension (B:F16.3, B:F14.5, Demo 11)
// ---------------------------------------------------------------------------

#[test]
fn recall_timing_silence_progress_pause_and_leader_grace() {
    let dir = TempDir::new("timers");
    let clock = Arc::new(ManualClock::new(1_000));
    let cfg = VolumeServiceConfig {
        recall_silence_ms: 5_000,
        leader_grace_ms: 10_000,
        ..VolumeServiceConfig::default()
    };
    let (_store, log, svc) = make_service(&dir, clock.clone(), None, cfg);

    let vol = 60;
    svc.create_volume(vol, VolumeConfig::default()).unwrap();
    let (sess_a, _, _) = svc
        .open_session(vol, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();
    let (sess_b, _, _) = svc
        .open_session(vol, 0, job(2), PlacementEpoch(1), vec![])
        .unwrap();

    let mk_file = |seq: u64, name: &str| -> InodeId {
        match call(
            &svc,
            sess_a,
            seq,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: name.into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        )
        .unwrap()
        {
            VolumeResponse::Attr { attr } => attr.inode,
            other => panic!("unexpected: {other:?}"),
        }
    };

    // Case 1: Dead/silent holder revoked after recall_silence_ms (5s).
    let f_dead = mk_file(1, "dead.bin");
    let _ep_dead = match call(
        &svc,
        sess_a,
        2,
        VolumeRequest::AcquireLease {
            inode: f_dead,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };
    // T = 1_000: B contends -> recall deadline = 6_000.
    assert!(matches!(
        call(
            &svc,
            sess_b,
            1,
            VolumeRequest::AcquireLease {
                inode: f_dead,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));

    clock.set_ms(5_999);
    // Retries MUST NOT extend dead holder's silence deadline!
    assert!(matches!(
        call(
            &svc,
            sess_b,
            2,
            VolumeRequest::AcquireLease {
                inode: f_dead,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));

    clock.set_ms(6_000);
    // Expired -> B immediately acquires Exclusive lease!
    assert!(matches!(
        call(
            &svc,
            sess_b,
            3,
            VolumeRequest::AcquireLease {
                inode: f_dead,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));

    // Case 2: Active publisher reporting progress keeps lease far past recall_silence_ms!
    let f_prog = mk_file(3, "huge.bin");
    let ep_prog = match call(
        &svc,
        sess_a,
        4,
        VolumeRequest::AcquireLease {
            inode: f_prog,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };
    clock.set_ms(10_000);
    assert!(matches!(
        call(
            &svc,
            sess_b,
            4,
            VolumeRequest::AcquireLease {
                inode: f_prog,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));

    // At T=14_000, A reports 2 GiB remaining -> extends silence deadline to 19_000.
    clock.set_ms(14_000);
    call(
        &svc,
        sess_a,
        5,
        VolumeRequest::ReportRecallProgress {
            inode: f_prog,
            epoch: ep_prog,
            bytes_remaining: 2 * 1024 * 1024 * 1024,
        },
    )
    .unwrap();
    // At T=18_500 (well past initial 15_000!), A STILL holds the lease!
    clock.set_ms(18_500);
    assert!(matches!(
        call(
            &svc,
            sess_b,
            5,
            VolumeRequest::AcquireLease {
                inode: f_prog,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));
    // A reports progress again -> extends to 23_500, then releases gracefully at T=22_000.
    call(
        &svc,
        sess_a,
        6,
        VolumeRequest::ReportRecallProgress {
            inode: f_prog,
            epoch: ep_prog,
            bytes_remaining: 512 * 1024 * 1024,
        },
    )
    .unwrap();
    clock.set_ms(22_000);
    call(
        &svc,
        sess_a,
        7,
        VolumeRequest::ReleaseLease {
            inode: f_prog,
            epoch: ep_prog,
        },
    )
    .unwrap();
    assert!(matches!(
        call(
            &svc,
            sess_b,
            6,
            VolumeRequest::AcquireLease {
                inode: f_prog,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));

    // Case 3: Planned pause (`AnnouncePause`) excuses silence until deadline, revokes on overrun!
    let f_pause = mk_file(8, "paused.bin");
    call(
        &svc,
        sess_a,
        9,
        VolumeRequest::AcquireLease {
            inode: f_pause,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap();
    clock.set_ms(30_000);
    call(
        &svc,
        0,
        0,
        VolumeRequest::AnnouncePause {
            job_id: job(1),
            until_unix_ms: 50_000,
        },
    )
    .unwrap();
    // Recall arrives at T=31_000 (normal silence would expire at 36_000, but pause excuses until 50_000).
    clock.set_ms(31_000);
    assert!(matches!(
        call(
            &svc,
            sess_b,
            7,
            VolumeRequest::AcquireLease {
                inode: f_pause,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));
    clock.set_ms(49_999);
    assert!(matches!(
        call(
            &svc,
            sess_b,
            8,
            VolumeRequest::AcquireLease {
                inode: f_pause,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));
    // Overruns announced pause at T=50_000 -> revoked!
    clock.set_ms(50_000);
    assert!(matches!(
        call(
            &svc,
            sess_b,
            9,
            VolumeRequest::AcquireLease {
                inode: f_pause,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));

    // Case 4: Leader change grace (`on_leader_change()`) extends active recall timers!
    let f_leader = mk_file(10, "leader.bin");
    call(
        &svc,
        sess_a,
        11,
        VolumeRequest::AcquireLease {
            inode: f_leader,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap();
    clock.set_ms(60_000);
    assert!(matches!(
        call(
            &svc,
            sess_b,
            10,
            VolumeRequest::AcquireLease {
                inode: f_leader,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));
    // At T=64_000 (1s before silence expiry at 65_000), leader changes -> grace extends to 74_000!
    clock.set_ms(64_000);
    let new_term = log.advance_term_for_test();
    assert_eq!(svc.on_leader_change().unwrap(), new_term);
    assert_eq!(new_term, LeaderTerm(2));

    clock.set_ms(73_999);
    assert!(matches!(
        call(
            &svc,
            sess_b,
            11,
            VolumeRequest::AcquireLease {
                inode: f_leader,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));

    clock.set_ms(74_000);
    assert!(matches!(
        call(
            &svc,
            sess_b,
            12,
            VolumeRequest::AcquireLease {
                inode: f_leader,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));
}

// ---------------------------------------------------------------------------
// 7. Conditional compaction (V4, B:F17.3): skips concurrently modified extents
//    without clobbering writer updates
// ---------------------------------------------------------------------------

#[test]
fn conditional_compaction_skips_concurrent_writer_updates() {
    let dir = TempDir::new("compact");
    let clock = Arc::new(ManualClock::new(70_000));
    let (store, _log, svc) = make_service(&dir, clock, None, VolumeServiceConfig::default());

    let vol = 70;
    svc.create_volume(vol, VolumeConfig::default()).unwrap();
    let (sess_w, _, _) = svc
        .open_session(vol, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();
    let (sess_c, _, _) = svc
        .open_session(vol, 0, job(2), PlacementEpoch(1), vec![])
        .unwrap();

    let ino = match call(
        &svc,
        sess_w,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "frag.dat".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };

    let ep = match call(
        &svc,
        sess_w,
        2,
        VolumeRequest::AcquireLease {
            inode: ino,
            mode: LeaseMode::SharedWrite,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };

    // Write 4 separate fragmented 4 KiB blobs at offsets 0, 4096, 8192, 12288 (all version 1).
    let b0 = vec![0x10; 4096];
    let b1 = vec![0x20; 4096];
    let b2 = vec![0x30; 4096];
    let b3 = vec![0x40; 4096];
    call(
        &svc,
        sess_w,
        3,
        VolumeRequest::Publish {
            inode: ino,
            lease_epoch: ep,
            deltas: vec![
                put_extent(&*store, 0, &b0),
                put_extent(&*store, 4096, &b1),
                put_extent(&*store, 8192, &b2),
                put_extent(&*store, 12288, &b3),
            ],
            mtime_unix_ms: 70_100,
            expected_base_versions: None,
        },
    )
    .unwrap();

    // Compactor packs all 4 extents into one 16 KiB blob Z while they were all at version 1.
    let mut packed = Vec::with_capacity(16 * 1024);
    packed.extend_from_slice(&b0);
    packed.extend_from_slice(&b1);
    packed.extend_from_slice(&b2);
    packed.extend_from_slice(&b3);
    let (packed_blob, _) = store.put_data(&packed).unwrap();

    // Before compactor swaps, concurrent writer updates offset 4096 -> version bumps to 2!
    let fresh_b1 = vec![0xFF; 4096];
    call(
        &svc,
        sess_w,
        4,
        VolumeRequest::Publish {
            inode: ino,
            lease_epoch: ep,
            deltas: vec![put_extent(&*store, 4096, &fresh_b1)],
            mtime_unix_ms: 70_200,
            expected_base_versions: None,
        },
    )
    .unwrap();

    // Compactor submits conditional swaps expecting version 1 on all 4 offsets.
    let compact_res = call(
        &svc,
        sess_c,
        1,
        VolumeRequest::CompactInode {
            inode: ino,
            replacements: vec![
                CompactSwap::single(
                    0,
                    4096,
                    1,
                    ExtentBacking::Blob(BlobSlice {
                        blob_id: packed_blob,
                        offset: 0,
                        len: 4096,
                    }),
                ),
                CompactSwap::single(
                    4096,
                    4096,
                    1,
                    ExtentBacking::Blob(BlobSlice {
                        blob_id: packed_blob,
                        offset: 4096,
                        len: 4096,
                    }),
                ),
                CompactSwap::single(
                    8192,
                    4096,
                    1,
                    ExtentBacking::Blob(BlobSlice {
                        blob_id: packed_blob,
                        offset: 8192,
                        len: 4096,
                    }),
                ),
                CompactSwap::single(
                    12288,
                    4096,
                    1,
                    ExtentBacking::Blob(BlobSlice {
                        blob_id: packed_blob,
                        offset: 12288,
                        len: 4096,
                    }),
                ),
            ],
        },
    )
    .unwrap();

    assert_eq!(
        compact_res,
        VolumeResponse::Compact {
            swapped_offsets: vec![0, 8192, 12288],
            skipped_offsets: vec![4096],
        }
    );

    // Concurrent writer's bytes at offset 4096 are 100% preserved while 0, 8192, 12288 point to packed_blob!
    let full = svc.read_file_bytes(vol, ino).unwrap();
    assert_eq!(&full[0..4096], &b0[..]);
    assert_eq!(&full[4096..8192], &fresh_b1[..]);
    assert_eq!(&full[8192..12288], &b2[..]);
    assert_eq!(&full[12288..16384], &b3[..]);

    // Verify extent map backing directly.
    let extents = match call(&svc, sess_c, 2, VolumeRequest::Getattr { inode: ino }).unwrap() {
        VolumeResponse::Getattr { extents, .. } => extents,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(extents.len(), 4);
    assert!(matches!(
        extents[0].backing,
        ExtentBacking::Blob(BlobSlice { blob_id, .. }) if blob_id == packed_blob
    ));
    assert!(matches!(
        extents[1].backing,
        ExtentBacking::Blob(BlobSlice { blob_id, .. }) if blob_id != packed_blob
    ));

    // Coalescing swap across [8192, 16384) succeeds when both current versions (2, 2) match!
    let mut tail_8k = Vec::with_capacity(8192);
    tail_8k.extend_from_slice(&b2);
    tail_8k.extend_from_slice(&b3);
    let (tail_blob, _) = store.put_data(&tail_8k).unwrap();
    let coalesced = call(
        &svc,
        sess_c,
        3,
        VolumeRequest::CompactInode {
            inode: ino,
            replacements: vec![CompactSwap {
                file_offset: 8192,
                len: 8192,
                expected_versions: vec![(8192, 2), (12288, 2)],
                new_backing: ExtentBacking::Blob(BlobSlice {
                    blob_id: tail_blob,
                    offset: 0,
                    len: 8192,
                }),
            }],
        },
    )
    .unwrap();
    assert_eq!(
        coalesced,
        VolumeResponse::Compact {
            swapped_offsets: vec![8192],
            skipped_offsets: vec![],
        }
    );
    let extents_after = match call(&svc, sess_c, 4, VolumeRequest::Getattr { inode: ino }).unwrap()
    {
        VolumeResponse::Getattr { extents, .. } => extents,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(extents_after.len(), 3);
    assert_eq!(svc.read_file_bytes(vol, ino).unwrap(), full);
}

// ---------------------------------------------------------------------------
// 8. Bucket-backed lazy import, external pin mismatch error, and safe export
//    that materializes snapshot external ranges before overwriting (V5, B:F17.2)
// ---------------------------------------------------------------------------

#[test]
fn bucket_lazy_import_pin_safety_and_safe_export_materializes_snapshots() {
    let dir = TempDir::new("bucket-v5");
    let clock = Arc::new(ManualClock::new(80_000));
    let bucket_store = Arc::new(InMemoryBucketStore::new());
    bucket_store.create_bucket("datasets", false); // unversioned -> ETag pinned!
    bucket_store.create_bucket("versioned-ds", true); // versioned -> VersionId pinned!

    let orig_weights = vec![0xAA; 8192];
    let orig_config = b"{\"lr\":0.001}\n".to_vec();
    bucket_store
        .put_object("datasets", "base/weights.bin", &orig_weights, 79_000)
        .unwrap();
    bucket_store
        .put_object("datasets", "base/cfg/config.json", &orig_config, 79_000)
        .unwrap();

    let (store, _log, svc) = make_service(
        &dir,
        clock,
        Some(bucket_store.clone()),
        VolumeServiceConfig::default(),
    );

    let vol = 80;
    svc.create_volume(vol, VolumeConfig::default()).unwrap();
    let (sess, _, _) = svc
        .open_session(vol, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();

    let data_blobs_before = store
        .list(Some(rvisor_protocol::BlobClass::Data))
        .unwrap()
        .len();

    // Lazy import from unversioned bucket prefix.
    let imp = call(
        &svc,
        0,
        0,
        VolumeRequest::ImportBucketPrefix {
            volume_id: vol,
            grant_id: 42,
            bucket: "datasets".into(),
            prefix: "base/".into(),
            target_dir: ROOT_INODE,
            objects: vec![],
            eager: false,
        },
    )
    .unwrap();
    assert_eq!(
        imp,
        VolumeResponse::ImportBucket {
            files_imported: 2,
            dirs_created: 1,
            bytes_imported: (orig_weights.len() + orig_config.len()) as u64,
        }
    );

    // Lazy import wrote ZERO data blobs to LocalDirStore!
    let data_blobs_after = store
        .list(Some(rvisor_protocol::BlobClass::Data))
        .unwrap()
        .len();
    assert_eq!(data_blobs_before, data_blobs_after);

    let weights_ino = match call(
        &svc,
        sess,
        1,
        VolumeRequest::Lookup {
            parent: ROOT_INODE,
            name: "weights.bin".into(),
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };
    let cfg_dir = match call(
        &svc,
        sess,
        2,
        VolumeRequest::Lookup {
            parent: ROOT_INODE,
            name: "cfg".into(),
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };
    let cfg_ino = match call(
        &svc,
        sess,
        3,
        VolumeRequest::Lookup {
            parent: cfg_dir,
            name: "config.json".into(),
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };

    // Verify extents are pinned ExternalExtentRefs with ETag pins and read exact bytes.
    let weights_extents =
        match call(&svc, sess, 4, VolumeRequest::Getattr { inode: weights_ino }).unwrap() {
            VolumeResponse::Getattr { extents, .. } => extents,
            other => panic!("unexpected: {other:?}"),
        };
    assert!(matches!(
        &weights_extents[0].backing,
        ExtentBacking::External(ext) if ext.grant_id == 42 && matches!(ext.pin, ExternalPin::ETag(_))
    ));
    assert_eq!(svc.read_file_bytes(vol, weights_ino).unwrap(), orig_weights);
    assert_eq!(svc.read_file_bytes(vol, cfg_ino).unwrap(), orig_config);

    // Take snapshot S1 while snapshot still references external unversioned bucket objects!
    let (snap1_id, snap1_root_before, _) = svc.snapshot_volume(vol, false).unwrap();

    // Mutate `weights.bin` in live volume.
    let ep = match call(
        &svc,
        sess,
        5,
        VolumeRequest::AcquireLease {
            inode: weights_ino,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };
    let new_weights = vec![0xBB; 8192];
    call(
        &svc,
        sess,
        6,
        VolumeRequest::Publish {
            inode: weights_ino,
            lease_epoch: ep,
            deltas: vec![put_extent(&*store, 0, &new_weights)],
            mtime_unix_ms: 81_000,
            expected_base_versions: None,
        },
    )
    .unwrap();
    call(
        &svc,
        sess,
        7,
        VolumeRequest::ReleaseLease {
            inode: weights_ino,
            epoch: ep,
        },
    )
    .unwrap();

    // Safe Export back to the SAME bucket prefix (`datasets/base/`):
    // MUST materialize S1's external refs into immutable BlobStore blobs BEFORE overwriting!
    let exp = call(
        &svc,
        0,
        0,
        VolumeRequest::ExportBucketPrefix {
            volume_id: vol,
            bucket: "datasets".into(),
            prefix: "base/".into(),
            source_dir: ROOT_INODE,
        },
    )
    .unwrap();
    match exp {
        VolumeResponse::ExportBucket {
            files_exported,
            bytes_exported,
            materialized_extents,
            rewritten_snapshots,
        } => {
            assert_eq!(files_exported, 2);
            assert_eq!(
                bytes_exported,
                (new_weights.len() + orig_config.len()) as u64
            );
            assert!(materialized_extents >= 2);
            assert_eq!(rewritten_snapshots, 1);
        }
        other => panic!("unexpected: {other:?}"),
    }

    // Bucket now has NEW weights; S1's root was rewritten to Blob backing and STILL reads ORIGINAL weights!
    let (bucket_weights_now, _) = bucket_store
        .get_current("datasets", "base/weights.bin")
        .unwrap();
    assert_eq!(bucket_weights_now, new_weights);

    let snap1_root_after = svc.snapshot_root(vol, snap1_id).unwrap();
    assert_ne!(snap1_root_before, snap1_root_after);
    assert_eq!(
        svc.read_snapshot_file_bytes(snap1_root_after, weights_ino)
            .unwrap(),
        orig_weights
    );
    assert_eq!(
        svc.read_snapshot_file_bytes(snap1_root_after, cfg_ino)
            .unwrap(),
        orig_config
    );

    // Rewritten S1 snapshot contains ZERO External extents to overwritten keys, and GC protects its blobs!
    let (snap1_tree, _) = VolumeTreeSnapshot::load(&*store, snap1_root_after).unwrap();
    for node in snap1_tree.inodes.values() {
        for ext in node.extents.values() {
            assert!(matches!(ext.backing, ExtentBacking::Blob(_)));
        }
    }
    let roots = svc.gc_roots(vol).unwrap();
    assert!(roots.root_index_blobs.contains(&snap1_root_after));

    // Demo 6 hazard check: external out-of-band overwrite of an unversioned lazily-imported object
    // produces ExternalPinMismatch (I/O error), NEVER torn bytes!
    bucket_store
        .put_object("datasets", "live/secret.bin", b"v1-clean-data", 82_000)
        .unwrap();
    call(
        &svc,
        0,
        0,
        VolumeRequest::ImportBucketPrefix {
            volume_id: vol,
            grant_id: 43,
            bucket: "datasets".into(),
            prefix: "live/".into(),
            target_dir: ROOT_INODE,
            objects: vec![],
            eager: false,
        },
    )
    .unwrap();
    let secret_ino = match call(
        &svc,
        sess,
        8,
        VolumeRequest::Lookup {
            parent: ROOT_INODE,
            name: "secret.bin".into(),
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };
    // Overwrite externally -> ETag changes!
    bucket_store
        .put_object("datasets", "live/secret.bin", b"v2-mutated-data", 83_000)
        .unwrap();
    assert!(matches!(
        svc.read_file_bytes(vol, secret_ino),
        Err(VolumeError::ExternalPinMismatch { .. })
    ));

    // Versioned bucket: external overwrite preserves historical VersionId bytes!
    bucket_store
        .put_object("versioned-ds", "v/item.bin", b"historical-v1", 84_000)
        .unwrap();
    call(
        &svc,
        0,
        0,
        VolumeRequest::ImportBucketPrefix {
            volume_id: vol,
            grant_id: 44,
            bucket: "versioned-ds".into(),
            prefix: "v/".into(),
            target_dir: ROOT_INODE,
            objects: vec![],
            eager: false,
        },
    )
    .unwrap();
    let item_ino = match call(
        &svc,
        sess,
        9,
        VolumeRequest::Lookup {
            parent: ROOT_INODE,
            name: "item.bin".into(),
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };
    bucket_store
        .put_object("versioned-ds", "v/item.bin", b"newer-v2", 85_000)
        .unwrap();
    assert_eq!(
        svc.read_file_bytes(vol, item_ino).unwrap(),
        b"historical-v1"
    );
}

// ---------------------------------------------------------------------------
// 9. Quotas, UID/GID ownership mapping (V6), and durable WAL recovery across restart
// ---------------------------------------------------------------------------

#[test]
fn quotas_ownership_mapping_and_wal_persistence_across_restart() {
    let dir = TempDir::new("v6-restart");
    let clock = Arc::new(ManualClock::new(90_000));

    let vol_offset = 90;
    let vol_squash = 91;

    let (file_ino, snap_root, orig_session) = {
        let (store, _log, svc) =
            make_service(&dir, clock.clone(), None, VolumeServiceConfig::default());

        // Volume 90: tenant 7, max 3 inodes (root + 2), max 8192 bytes, UID/GID offset mapping.
        svc.create_volume(
            vol_offset,
            VolumeConfig {
                tenant_id: 7,
                max_bytes: 8192,
                max_inodes: 3,
                ownership: OwnershipMap::Offset {
                    uid_offset: 100_000,
                    gid_offset: 200_000,
                },
                flush_threshold_ops: 100,
            },
        )
        .unwrap();

        // Volume 91: squash all ownership to nobody/nogroup (65534:65534).
        svc.create_volume(
            vol_squash,
            VolumeConfig {
                tenant_id: 8,
                max_bytes: 0,
                max_inodes: 0,
                ownership: OwnershipMap::Squash {
                    uid: 65534,
                    gid: 65534,
                },
                flush_threshold_ops: 64,
            },
        )
        .unwrap();

        let (s_off, _, _) = svc
            .open_session(vol_offset, 7, job(1), PlacementEpoch(1), vec![])
            .unwrap();
        let (s_sq, _, _) = svc
            .open_session(vol_squash, 8, job(1), PlacementEpoch(1), vec![])
            .unwrap();

        // Verify Offset mapping on Create.
        let a1 = match call(
            &svc,
            s_off,
            1,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "f1".into(),
                mode: 0o600,
                uid: 1000,
                gid: 1001,
                exclusive: true,
            },
        )
        .unwrap()
        {
            VolumeResponse::Attr { attr } => attr,
            other => panic!("unexpected: {other:?}"),
        };
        assert_eq!(a1.uid, 101_000);
        assert_eq!(a1.gid, 201_001);

        // Verify Squash mapping on Create & Setattr.
        let sq_attr = match call(
            &svc,
            s_sq,
            1,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "squashed".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        )
        .unwrap()
        {
            VolumeResponse::Attr { attr } => attr,
            other => panic!("unexpected: {other:?}"),
        };
        assert_eq!(sq_attr.uid, 65534);
        assert_eq!(sq_attr.gid, 65534);

        // Inode quota: 2nd file hits 3 inodes (root + f1 + f2); 3rd file fails with QuotaExceeded(Inodes).
        call(
            &svc,
            s_off,
            2,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "f2".into(),
                mode: 0o644,
                uid: 1,
                gid: 1,
                exclusive: true,
            },
        )
        .unwrap();
        assert!(matches!(
            call(
                &svc,
                s_off,
                3,
                VolumeRequest::Create {
                    parent: ROOT_INODE,
                    name: "f3".into(),
                    mode: 0o644,
                    uid: 1,
                    gid: 1,
                    exclusive: true,
                },
            ),
            Err(VolumeError::QuotaExceeded {
                kind: QuotaKind::Inodes,
                used: 4,
                limit: 3,
            })
        ));

        // Byte quota: publishing 12 KiB fails with QuotaExceeded(Bytes); publishing 8 KiB succeeds.
        let ep = match call(
            &svc,
            s_off,
            4,
            VolumeRequest::AcquireLease {
                inode: a1.inode,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap()
        {
            VolumeResponse::LeaseGranted { epoch, .. } => epoch,
            other => panic!("unexpected: {other:?}"),
        };
        assert!(matches!(
            call(
                &svc,
                s_off,
                5,
                VolumeRequest::Publish {
                    inode: a1.inode,
                    lease_epoch: ep,
                    deltas: vec![put_extent(&*store, 0, &vec![0x77; 12 * 1024])],
                    mtime_unix_ms: 91_000,
                    expected_base_versions: None,
                },
            ),
            Err(VolumeError::QuotaExceeded {
                kind: QuotaKind::Bytes,
                used: 12_288,
                limit: 8_192,
            })
        ));
        call(
            &svc,
            s_off,
            6,
            VolumeRequest::Publish {
                inode: a1.inode,
                lease_epoch: ep,
                deltas: vec![put_extent(&*store, 0, &vec![0x77; 8192])],
                mtime_unix_ms: 91_500,
                expected_base_versions: None,
            },
        )
        .unwrap();

        // Install a lock and take a snapshot before simulating crash/restart.
        call(
            &svc,
            s_off,
            7,
            VolumeRequest::HandoverLocks {
                inode: a1.inode,
                lease_epoch: ep,
                locks: vec![ByteRangeLock {
                    owner: 42,
                    kind: LockKind::Exclusive,
                    start: 0,
                    len: EXTENT_ALIGN,
                }],
            },
        )
        .unwrap();
        let (_sid, sroot, _) = svc.snapshot_volume(vol_offset, false).unwrap();

        (a1.inode, sroot, s_off)
    };

    // Restart: reopen LocalDirStore + LocalWalVolumeLog + VolumeService from disk!
    let (_store2, _log2, svc2) = make_service(&dir, clock, None, VolumeServiceConfig::default());

    // Verify metadata, tenant_id, quotas, ownership, file data, snapshot, locks, and session dedup survived!
    match call(
        &svc2,
        0,
        0,
        VolumeRequest::GetVolumeInfo {
            volume_id: vol_offset,
        },
    )
    .unwrap()
    {
        VolumeResponse::VolumeInfo {
            config,
            used_bytes,
            used_inodes,
            snapshot_count,
            ..
        } => {
            assert_eq!(config.tenant_id, 7);
            assert_eq!(used_bytes, 8192);
            assert_eq!(used_inodes, 3);
            assert_eq!(snapshot_count, 1);
        }
        other => panic!("unexpected: {other:?}"),
    }

    assert_eq!(
        svc2.read_file_bytes(vol_offset, file_ino).unwrap(),
        vec![0x77; 8192]
    );
    assert_eq!(
        svc2.read_snapshot_file_bytes(snap_root, file_ino).unwrap(),
        vec![0x77; 8192]
    );
    assert_eq!(svc2.list_locks(vol_offset, file_ino).unwrap().len(), 1);

    // Retrying seq=1 on recovered session `orig_session` returns cached Create result idempotently!
    let replay_retry = call(
        &svc2,
        orig_session,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "f1".into(),
            mode: 0o600,
            uid: 1000,
            gid: 1001,
            exclusive: true,
        },
    )
    .unwrap();
    assert!(matches!(
        replay_retry,
        VolumeResponse::Attr { attr } if attr.inode == file_ino && attr.uid == 101_000
    ));
}

// ---------------------------------------------------------------------------
// 10. Wire Server + Client over TCP & Unix socket, plus spawned CLI binary test
// ---------------------------------------------------------------------------

#[test]
fn tcp_and_unix_wire_server_roundtrip() {
    let dir = TempDir::new("wire-srv");
    let clock = Arc::new(ManualClock::new(100_000));
    let (store, _log, svc) = make_service(&dir, clock, None, VolumeServiceConfig::default());

    // TCP ephemeral port `127.0.0.1:0`
    let tcp_srv = VolumeServer::bind(ListenEndpoint::parse("127.0.0.1:0").unwrap(), svc.clone())
        .expect("bind tcp");
    let tcp_handle = tcp_srv.spawn();

    let mut client = VolumeClient::connect(tcp_handle.bound_addr()).expect("connect tcp");
    assert_eq!(client.handshake().unwrap(), VOLUME_PROTO_VERSION);

    client
        .call(
            0,
            0,
            VolumeRequest::CreateVolume {
                volume_id: 101,
                config: VolumeConfig::default(),
            },
        )
        .unwrap();
    let sess = match client
        .call(
            0,
            0,
            VolumeRequest::OpenSession {
                volume_id: 101,
                tenant_id: 0,
                job_id: job(42),
                placement_epoch: PlacementEpoch(1),
                client_instance: 0,
                held_leases: vec![],
            },
        )
        .unwrap()
    {
        VolumeResponse::SessionOpened { session_id, .. } => session_id,
        other => panic!("unexpected: {other:?}"),
    };
    let ino = match client
        .call(
            sess,
            1,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "wire.bin".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        )
        .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };
    let ep = match client
        .call(
            sess,
            2,
            VolumeRequest::AcquireLease {
                inode: ino,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };
    let payload = vec![0xCD; 4096];
    client
        .call(
            sess,
            3,
            VolumeRequest::Publish {
                inode: ino,
                lease_epoch: ep,
                deltas: vec![put_extent(&*store, 0, &payload)],
                mtime_unix_ms: 100_100,
                expected_base_versions: None,
            },
        )
        .unwrap();
    assert_eq!(svc.read_file_bytes(101, ino).unwrap(), payload);

    // Structured wire error check (stale lease epoch -> code 11).
    let err = client
        .call(
            sess,
            4,
            VolumeRequest::Publish {
                inode: ino,
                lease_epoch: ep + 99,
                deltas: vec![],
                mtime_unix_ms: 100_200,
                expected_base_versions: None,
            },
        )
        .unwrap_err();
    assert!(matches!(err, VolumeError::Remote { code: 11, .. }));

    drop(client);
    tcp_handle.shutdown();

    // Unix domain socket inside fresh temp dir
    #[cfg(unix)]
    {
        let sock_path = dir.path().join("vol.sock");
        let spec = format!("unix://{}", sock_path.display());
        let unix_srv = VolumeServer::bind(ListenEndpoint::parse(&spec).unwrap(), svc.clone())
            .expect("bind unix");
        let unix_handle = unix_srv.spawn();

        let mut uclient = VolumeClient::connect_unix(&sock_path).expect("connect unix");
        assert_eq!(uclient.handshake().unwrap(), VOLUME_PROTO_VERSION);
        let roots = match uclient
            .call(0, 0, VolumeRequest::QueryGcRoots { volume_id: 101 })
            .unwrap()
        {
            VolumeResponse::GcRoots(r) => r,
            other => panic!("unexpected: {other:?}"),
        };
        assert!(!roots.root_index_blobs.is_empty());

        drop(uclient);
        unix_handle.shutdown();
    }
}

#[test]
fn cli_binary_serves_ephemeral_tcp_and_writes_addr_file() {
    let dir = TempDir::new("cli-bin");
    let blob_dir = dir.path().join("blobs");
    let state_dir = dir.path().join("state");
    let addr_file = dir.path().join("listen.addr");

    let bin = env!("CARGO_BIN_EXE_rvisor-infra-volume");
    let child = Command::new(bin)
        .args([
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--addr-file",
            addr_file.to_str().unwrap(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rvisor-infra-volume binary");
    let _guard = ChildGuard(child);

    let deadline = Instant::now() + Duration::from_secs(5);
    let addr_text = loop {
        if let Ok(s) = fs::read_to_string(&addr_file)
            && !s.trim().is_empty()
        {
            break s.trim().to_owned();
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for --addr-file"
        );
        thread::sleep(Duration::from_millis(10));
    };

    let sa: SocketAddr = addr_text.parse().expect("valid bound SocketAddr");
    let mut client = VolumeClient::connect_tcp(sa).expect("connect to spawned binary");
    assert_eq!(client.handshake().unwrap(), VOLUME_PROTO_VERSION);

    let created = client
        .call(
            0,
            0,
            VolumeRequest::CreateVolume {
                volume_id: 777,
                config: VolumeConfig::default(),
            },
        )
        .unwrap();
    assert!(matches!(
        created,
        VolumeResponse::VolumeCreated {
            volume_id: 777,
            root_inode: ROOT_INODE,
            ..
        }
    ));
}

#[test]
fn quiesce_barrier_blocks_new_leases_until_snapshot_completes() {
    let dir = TempDir::new("quiesce-barrier");
    let clock = Arc::new(ManualClock::new(110_000));
    let (_store, _log, svc) = make_service(&dir, clock, None, VolumeServiceConfig::default());

    let vol = 110;
    svc.create_volume(vol, VolumeConfig::default()).unwrap();
    let (s_a, _, _) = svc
        .open_session(vol, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();
    let (s_b, _, _) = svc
        .open_session(vol, 0, job(2), PlacementEpoch(1), vec![])
        .unwrap();

    let f1 = match call(
        &svc,
        s_a,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "a.bin".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };
    let f2 = match call(
        &svc,
        s_b,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "b.bin".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };

    let ep_a = match call(
        &svc,
        s_a,
        2,
        VolumeRequest::AcquireLease {
            inode: f1,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };

    // Start quiesce -> QuiescePending, and new lease grants on unrelated file f2 are paused!
    assert!(matches!(
        svc.snapshot_volume(vol, true),
        Err(VolumeError::QuiescePending { .. })
    ));
    assert!(matches!(
        call(
            &svc,
            s_b,
            2,
            VolumeRequest::AcquireLease {
                inode: f2,
                mode: LeaseMode::Exclusive,
            }
        ),
        Err(VolumeError::QuiesceInProgress(v)) if v == vol
    ));

    // Once Job A releases its lease, snapshot commits and lifts the quiesce barrier!
    call(
        &svc,
        s_a,
        3,
        VolumeRequest::ReleaseLease {
            inode: f1,
            epoch: ep_a,
        },
    )
    .unwrap();
    svc.snapshot_volume(vol, true).unwrap();

    assert!(matches!(
        call(
            &svc,
            s_b,
            3,
            VolumeRequest::AcquireLease {
                inode: f2,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));
}

#[test]
fn quota_reclamation_on_unlink_and_truncate() {
    let dir = TempDir::new("quota-reclaim");
    let clock = Arc::new(ManualClock::new(120_000));
    let (store, _log, svc) = make_service(&dir, clock, None, VolumeServiceConfig::default());

    let vol = 120;
    svc.create_volume(
        vol,
        VolumeConfig {
            tenant_id: 1,
            max_bytes: 8192,
            max_inodes: 2, // root + 1 file
            ownership: OwnershipMap::Passthrough,
            flush_threshold_ops: 64,
        },
    )
    .unwrap();

    let (sess, _, _) = svc
        .open_session(vol, 1, job(1), PlacementEpoch(1), vec![])
        .unwrap();

    let f1 = match call(
        &svc,
        sess,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "f1".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };
    let ep = match call(
        &svc,
        sess,
        2,
        VolumeRequest::AcquireLease {
            inode: f1,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };
    call(
        &svc,
        sess,
        3,
        VolumeRequest::Publish {
            inode: f1,
            lease_epoch: ep,
            deltas: vec![put_extent(&*store, 0, &vec![1u8; 8192])],
            mtime_unix_ms: 120_100,
            expected_base_versions: None,
        },
    )
    .unwrap();

    // Truncate down to 4096 reclaims 4096 bytes of quota.
    call(
        &svc,
        sess,
        4,
        VolumeRequest::Truncate {
            inode: f1,
            new_size: 4096,
            lease_epoch: Some(ep),
            mtime_unix_ms: 120_200,
        },
    )
    .unwrap();
    // Publish back up to 8192 succeeds again!
    call(
        &svc,
        sess,
        5,
        VolumeRequest::Publish {
            inode: f1,
            lease_epoch: ep,
            deltas: vec![put_extent(&*store, 4096, &vec![2u8; 4096])],
            mtime_unix_ms: 120_300,
            expected_base_versions: None,
        },
    )
    .unwrap();

    // Unlink reclaims BOTH inode and byte quotas so a brand-new 8192-byte file fits!
    call(
        &svc,
        sess,
        6,
        VolumeRequest::Unlink {
            parent: ROOT_INODE,
            name: "f1".into(),
            is_dir: false,
        },
    )
    .unwrap();

    let f2 = match call(
        &svc,
        sess,
        7,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "f2".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };
    let ep2 = match call(
        &svc,
        sess,
        8,
        VolumeRequest::AcquireLease {
            inode: f2,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };
    call(
        &svc,
        sess,
        9,
        VolumeRequest::Publish {
            inode: f2,
            lease_epoch: ep2,
            deltas: vec![put_extent(&*store, 0, &vec![3u8; 8192])],
            mtime_unix_ms: 120_400,
            expected_base_versions: None,
        },
    )
    .unwrap();
}

#[test]
fn opposed_renames_under_two_dir_leases_and_cross_volume_safe_export() {
    let dir = TempDir::new("opposed-and-xvol");
    let clock = Arc::new(ManualClock::new(130_000));
    let bucket_store = Arc::new(InMemoryBucketStore::new());
    bucket_store.create_bucket("shared", false);
    bucket_store
        .put_object("shared", "p/data.bin", &vec![0x12; 4096], 129_000)
        .unwrap();

    let (store, _log, svc) = make_service(
        &dir,
        clock,
        Some(bucket_store.clone()),
        VolumeServiceConfig::default(),
    );

    // Part A: Opposed cross-dir renames while BOTH jobs hold dir leases.
    let vol = 130;
    svc.create_volume(vol, VolumeConfig::default()).unwrap();
    let (s_a, _, _) = svc
        .open_session(vol, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();
    let (s_b, _, _) = svc
        .open_session(vol, 0, job(2), PlacementEpoch(1), vec![])
        .unwrap();

    let dir_a = match call(
        &svc,
        s_a,
        1,
        VolumeRequest::Mkdir {
            parent: ROOT_INODE,
            name: "a".into(),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };
    let dir_b = match call(
        &svc,
        s_b,
        1,
        VolumeRequest::Mkdir {
            parent: ROOT_INODE,
            name: "b".into(),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };
    call(
        &svc,
        s_a,
        2,
        VolumeRequest::Create {
            parent: dir_a,
            name: "x".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap();
    call(
        &svc,
        s_b,
        2,
        VolumeRequest::Create {
            parent: dir_b,
            name: "y".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap();

    let ep_a = match call(
        &svc,
        s_a,
        3,
        VolumeRequest::AcquireDirLease {
            dir_inode: dir_a,
            reserved_ino_count: 10,
        },
    )
    .unwrap()
    {
        VolumeResponse::DirLeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };
    let ep_b = match call(
        &svc,
        s_b,
        3,
        VolumeRequest::AcquireDirLease {
            dir_inode: dir_b,
            reserved_ino_count: 10,
        },
    )
    .unwrap()
    {
        VolumeResponse::DirLeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };

    // Job A tries rename(a/x -> b/x_moved): recalls B's dir lease on b without blocking!
    assert!(matches!(
        call(
            &svc,
            s_a,
            4,
            VolumeRequest::Rename {
                old_parent: dir_a,
                old_name: "x".into(),
                new_parent: dir_b,
                new_name: "x_moved".into(),
            }
        ),
        Err(VolumeError::DirLeasePendingRecall { dir_inode, holder_job_id })
            if dir_inode == dir_b && holder_job_id == job(2)
    ));
    // Job B tries rename(b/y -> a/y_moved): recalls A's dir lease on a without blocking!
    assert!(matches!(
        call(
            &svc,
            s_b,
            4,
            VolumeRequest::Rename {
                old_parent: dir_b,
                old_name: "y".into(),
                new_parent: dir_a,
                new_name: "y_moved".into(),
            }
        ),
        Err(VolumeError::DirLeasePendingRecall { dir_inode, holder_job_id })
            if dir_inode == dir_a && holder_job_id == job(1)
    ));

    // Both honor their DirRecalls and release; then both opposed renames succeed cleanly!
    assert_eq!(svc.poll_recalls(vol, job(1)).len(), 1);
    assert_eq!(svc.poll_recalls(vol, job(2)).len(), 1);
    call(
        &svc,
        s_a,
        5,
        VolumeRequest::ReleaseDirLease {
            dir_inode: dir_a,
            epoch: ep_a,
        },
    )
    .unwrap();
    call(
        &svc,
        s_b,
        5,
        VolumeRequest::ReleaseDirLease {
            dir_inode: dir_b,
            epoch: ep_b,
        },
    )
    .unwrap();

    call(
        &svc,
        s_a,
        6,
        VolumeRequest::Rename {
            old_parent: dir_a,
            old_name: "x".into(),
            new_parent: dir_b,
            new_name: "x_moved".into(),
        },
    )
    .unwrap();
    call(
        &svc,
        s_b,
        6,
        VolumeRequest::Rename {
            old_parent: dir_b,
            old_name: "y".into(),
            new_parent: dir_a,
            new_name: "y_moved".into(),
        },
    )
    .unwrap();

    assert!(
        call(
            &svc,
            s_a,
            7,
            VolumeRequest::Lookup {
                parent: dir_b,
                name: "x_moved".into(),
            }
        )
        .is_ok()
    );
    assert!(
        call(
            &svc,
            s_b,
            7,
            VolumeRequest::Lookup {
                parent: dir_a,
                name: "y_moved".into(),
            }
        )
        .is_ok()
    );

    // Part B: Two separate live volumes lazily importing the same unversioned bucket prefix.
    // Exporting Volume 131 MUST materialize Volume 132's live external extent before overwriting!
    let v1 = 131;
    let v2 = 132;
    svc.create_volume(v1, VolumeConfig::default()).unwrap();
    svc.create_volume(v2, VolumeConfig::default()).unwrap();
    for v in [v1, v2] {
        call(
            &svc,
            0,
            0,
            VolumeRequest::ImportBucketPrefix {
                volume_id: v,
                grant_id: 1,
                bucket: "shared".into(),
                prefix: "p/".into(),
                target_dir: ROOT_INODE,
                objects: vec![],
                eager: false,
            },
        )
        .unwrap();
    }

    let (s1, _, _) = svc
        .open_session(v1, 0, job(10), PlacementEpoch(1), vec![])
        .unwrap();
    let (s2, _, _) = svc
        .open_session(v2, 0, job(11), PlacementEpoch(1), vec![])
        .unwrap();
    let ino1 = match call(
        &svc,
        s1,
        1,
        VolumeRequest::Lookup {
            parent: ROOT_INODE,
            name: "data.bin".into(),
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };
    let ino2 = match call(
        &svc,
        s2,
        1,
        VolumeRequest::Lookup {
            parent: ROOT_INODE,
            name: "data.bin".into(),
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };

    let ep1 = match call(
        &svc,
        s1,
        2,
        VolumeRequest::AcquireLease {
            inode: ino1,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };
    let updated = vec![0x99; 4096];
    call(
        &svc,
        s1,
        3,
        VolumeRequest::Publish {
            inode: ino1,
            lease_epoch: ep1,
            deltas: vec![put_extent(&*store, 0, &updated)],
            mtime_unix_ms: 131_000,
            expected_base_versions: None,
        },
    )
    .unwrap();

    // Export v1 back to `shared/p/` -> overwrites `p/data.bin`!
    call(
        &svc,
        0,
        0,
        VolumeRequest::ExportBucketPrefix {
            volume_id: v1,
            bucket: "shared".into(),
            prefix: "p/".into(),
            source_dir: ROOT_INODE,
        },
    )
    .unwrap();

    // v2's live file was materialized into BlobStore BEFORE overwrite and still reads original 0x12 bytes!
    assert_eq!(svc.read_file_bytes(v2, ino2).unwrap(), vec![0x12; 4096]);
    assert_eq!(
        bucket_store.get_current("shared", "p/data.bin").unwrap().0,
        updated
    );
}

#[test]
fn review_regressions_partial_setattr_offset_stalled_recall_and_idle_server_shutdown() {
    let dir = TempDir::new("review-reg");
    let clock = Arc::new(ManualClock::new(200_000));
    let (_store, _log, svc) = make_service(
        &dir,
        clock.clone(),
        None,
        VolumeServiceConfig {
            recall_silence_ms: 5_000,
            ..VolumeServiceConfig::default()
        },
    );

    let vol = 200;
    svc.create_volume(
        vol,
        VolumeConfig {
            tenant_id: 1,
            max_bytes: 0,
            max_inodes: 0,
            ownership: OwnershipMap::Offset {
                uid_offset: 100_000,
                gid_offset: 200_000,
            },
            flush_threshold_ops: 64,
        },
    )
    .unwrap();
    let (s1, _, _) = svc
        .open_session(vol, 1, job(1), PlacementEpoch(1), vec![])
        .unwrap();
    let (s2, _, _) = svc
        .open_session(vol, 1, job(2), PlacementEpoch(1), vec![])
        .unwrap();

    // 1. Partial Setattr(uid=Some, gid=None) must NOT double-offset canonical gid.
    let attr = match call(
        &svc,
        s1,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "own.bin".into(),
            mode: 0o644,
            uid: 10,
            gid: 20,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(attr.uid, 100_010);
    assert_eq!(attr.gid, 200_020);

    let after_uid = match call(
        &svc,
        s1,
        2,
        VolumeRequest::Setattr {
            inode: attr.inode,
            mode: None,
            uid: Some(15),
            gid: None,
            size: None,
            mtime_unix_ms: None,
            atime_unix_ms: None,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(after_uid.uid, 100_015);
    assert_eq!(
        after_uid.gid, 200_020,
        "gid must not be double-offset when Setattr only updates uid"
    );

    // 2. Non-decreasing ReportRecallProgress must NOT keep extending recall deadline forever.
    let ep = match call(
        &svc,
        s1,
        3,
        VolumeRequest::AcquireLease {
            inode: attr.inode,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };
    // Trigger recall at T=200_000 (initial deadline 205_000).
    assert!(matches!(
        call(
            &svc,
            s2,
            1,
            VolumeRequest::AcquireLease {
                inode: attr.inode,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));
    // First progress at T=203_000 sets baseline bytes_remaining=1024 and extends deadline to 208_000.
    clock.set_ms(203_000);
    call(
        &svc,
        s1,
        4,
        VolumeRequest::ReportRecallProgress {
            inode: attr.inode,
            epoch: ep,
            bytes_remaining: 1024,
        },
    )
    .unwrap();
    // Stalled progress at T=207_000 (same 1024 bytes remaining) must NOT extend past 208_000!
    clock.set_ms(207_000);
    call(
        &svc,
        s1,
        5,
        VolumeRequest::ReportRecallProgress {
            inode: attr.inode,
            epoch: ep,
            bytes_remaining: 1024,
        },
    )
    .unwrap();
    clock.set_ms(208_000);
    assert!(matches!(
        call(
            &svc,
            s2,
            2,
            VolumeRequest::AcquireLease {
                inode: attr.inode,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));

    // 3. VolumeServerHandle::shutdown returns promptly while an idle client holds its socket open.
    let server = VolumeServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind tcp");
    let addr = server.bound_addr().clone();
    let handle = server.spawn();
    let mut idle_client = VolumeClient::connect(&addr).expect("connect idle client");
    assert_eq!(idle_client.handshake().unwrap(), VOLUME_PROTO_VERSION);
    let t0 = std::time::Instant::now();
    handle.shutdown();
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "VolumeServerHandle::shutdown stalled on idle client"
    );
    drop(idle_client);
}

#[test]
fn open_session_enforces_volume_tenant_isolation_and_replay() {
    let dir = TempDir::new("tenant-isolation");
    let clock = Arc::new(ManualClock::new(100_000));
    let vol_t7 = 700u64;
    let vol_t0 = 701u64;

    let (orig_s7, file_ino) = {
        let (_store, _log, svc) = make_service(
            &dir,
            Arc::clone(&clock),
            None,
            VolumeServiceConfig::default(),
        );

        // Capture the exact wire error reply for a missing vol_t7 BEFORE creating it.
        let missing_err = svc
            .open_session(vol_t7, 8, job(88), PlacementEpoch(1), vec![])
            .expect_err("missing volume must return NoSuchVolume");
        assert!(
            matches!(missing_err, VolumeError::NoSuchVolume(700)),
            "expected NoSuchVolume(700), got: {missing_err:?}"
        );
        let missing_wire_bytes = VolumeMessage::Response(Err(WireVolumeError::from(&missing_err)))
            .encode_frame(42)
            .unwrap();

        svc.create_volume(
            vol_t7,
            VolumeConfig {
                tenant_id: 7,
                ..VolumeConfig::default()
            },
        )
        .unwrap();
        svc.create_volume(
            vol_t0,
            VolumeConfig {
                tenant_id: 0,
                ..VolumeConfig::default()
            },
        )
        .unwrap();

        let idx_before_refusal = svc.last_applied_index();

        // Tenant 8 must be refused on tenant 7's volume with the exact same NoSuchVolume error
        // and byte-identical wire reply as a missing volume (no existence oracle), even when
        // presenting a higher placement epoch and spoofed held leases.
        let err_t8 = svc
            .open_session(
                vol_t7,
                8,
                job(88),
                PlacementEpoch(99),
                vec![HeldLease::File {
                    inode: ROOT_INODE,
                    mode: LeaseMode::Exclusive,
                    epoch: 1,
                }],
            )
            .expect_err("tenant 8 must be refused on tenant 7's volume");
        assert!(
            matches!(err_t8, VolumeError::NoSuchVolume(700)),
            "expected NoSuchVolume(700) for tenant 8, got: {err_t8:?}"
        );
        assert_eq!(err_t8.wire_code(), 1);
        let wrong_tenant_wire_bytes = VolumeMessage::Response(Err(WireVolumeError::from(&err_t8)))
            .encode_frame(42)
            .unwrap();
        assert_eq!(
            wrong_tenant_wire_bytes, missing_wire_bytes,
            "wrong-tenant and missing-volume OpenSession replies must be byte-identical"
        );

        // Tenant 0 gets no wildcard privilege on a non-zero tenant volume.
        let err_t0 = svc
            .open_session(vol_t7, 0, job(89), PlacementEpoch(1), vec![])
            .expect_err("tenant 0 must not bypass tenant 7 check");
        assert!(
            matches!(err_t0, VolumeError::NoSuchVolume(700)),
            "expected NoSuchVolume(700) for tenant 0, got: {err_t0:?}"
        );

        // Refused opens must not advance the log or create session/lease/lock/epoch state.
        assert_eq!(
            svc.last_applied_index(),
            idx_before_refusal,
            "refused OpenSession must not append to the volume log"
        );
        // If session_id 1 had been created for job(88), a lookup on session 1 would succeed.
        assert!(matches!(
            call(&svc, 1, 1, VolumeRequest::Getattr { inode: ROOT_INODE }),
            Err(VolumeError::StaleSession(1))
        ));
        assert!(svc.list_locks(vol_t7, ROOT_INODE).unwrap().is_empty());

        // Tenant 7 opens successfully at epoch 1 (proving refused epoch 99 left no state),
        // creates a file, acquires an exclusive lease and byte-range lock.
        let (s7, _, revoked) = svc
            .open_session(vol_t7, 7, job(77), PlacementEpoch(1), vec![])
            .expect("tenant 7 must be granted a session on tenant 7's volume");
        assert!(revoked.is_empty());
        let file_ino = match call(
            &svc,
            s7,
            1,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "secret.txt".into(),
                mode: 0o600,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        )
        .unwrap()
        {
            VolumeResponse::Attr { attr } => attr.inode,
            other => panic!("unexpected create response: {other:?}"),
        };
        assert!(matches!(
            call(
                &svc,
                s7,
                2,
                VolumeRequest::AcquireLease {
                    inode: file_ino,
                    mode: LeaseMode::Exclusive,
                },
            )
            .unwrap(),
            VolumeResponse::LeaseGranted { .. }
        ));
        assert!(matches!(
            call(
                &svc,
                s7,
                3,
                VolumeRequest::Lock {
                    inode: file_ino,
                    owner: 1,
                    kind: LockKind::Exclusive,
                    start: 0,
                    len: 0,
                },
            )
            .unwrap(),
            VolumeResponse::Lock {
                result: LockResult::Acquired,
                ..
            }
        ));

        // Another refused attempt by tenant 8 (even reusing job(77) at a higher epoch!)
        // must not evict tenant 7's session, lease, or lock.
        let idx_before_hijack = svc.last_applied_index();
        let hijack_err = svc
            .open_session(vol_t7, 8, job(77), PlacementEpoch(50), vec![])
            .expect_err("tenant 8 must not hijack tenant 7's job/session");
        assert!(matches!(hijack_err, VolumeError::NoSuchVolume(700)));
        assert_eq!(svc.last_applied_index(), idx_before_hijack);
        assert_eq!(svc.list_locks(vol_t7, file_ino).unwrap().len(), 1);
        assert!(matches!(
            call(&svc, s7, 4, VolumeRequest::Getattr { inode: file_ino }).unwrap(),
            VolumeResponse::Getattr { .. }
        ));

        // Tenant 0 volume is opened with tenant 0 and refuses tenant 7.
        let (s0, _, _) = svc
            .open_session(vol_t0, 0, job(10), PlacementEpoch(1), vec![])
            .expect("tenant 0 must open tenant 0 volume");
        assert!(s0 > 0);
        assert!(matches!(
            svc.open_session(vol_t0, 7, job(11), PlacementEpoch(1), vec![]),
            Err(VolumeError::NoSuchVolume(701))
        ));

        (s7, file_ino)
    };

    // Reopen from persisted WAL and verify replay preserves tenant enforcement and session state.
    let (_store2, _log2, svc2) = make_service(&dir, clock, None, VolumeServiceConfig::default());

    let err_replay_t8 = svc2
        .open_session(vol_t7, 8, job(90), PlacementEpoch(1), vec![])
        .expect_err("replayed service must refuse tenant 8 on tenant 7's volume");
    assert!(matches!(err_replay_t8, VolumeError::NoSuchVolume(700)));
    let (s7_after_replay, _, _) = svc2
        .open_session(vol_t7, 7, job(91), PlacementEpoch(1), vec![])
        .expect("replayed service must grant tenant 7 on tenant 7's volume");
    assert!(s7_after_replay > 0);
    // Original session and lock survived replay intact.
    assert_eq!(svc2.list_locks(vol_t7, file_ino).unwrap().len(), 1);
    assert!(matches!(
        call(
            &svc2,
            orig_s7,
            5,
            VolumeRequest::Getattr { inode: file_ino },
        )
        .unwrap(),
        VolumeResponse::Getattr { .. }
    ));
}

#[test]
fn symlink_target_bounds_ownership_quota_snapshot_and_wal_replay() {
    let dir = TempDir::new("symlink-wal");
    let clock = Arc::new(ManualClock::new(100));
    let (store, log, svc) = make_service(&dir, clock.clone(), None, VolumeServiceConfig::default());
    svc.create_volume(
        1,
        VolumeConfig {
            max_bytes: 4095,
            ..VolumeConfig::default()
        },
    )
    .unwrap();
    let (session, _, _) = svc
        .open_session(1, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();
    let create = |name: &str, target: Vec<u8>| VolumeRequest::Symlink {
        parent: ROOT_INODE,
        name: name.into(),
        target,
        mode: 0o777,
        uid: 12,
        gid: 34,
    };
    for (seq, target) in [vec![], vec![b'x'; 4096], b"a\0b".to_vec()]
        .into_iter()
        .enumerate()
    {
        assert!(matches!(
            call(&svc, session, seq as u64 + 1, create("link", target)),
            Err(VolumeError::InvalidArgument(_))
        ));
    }
    let target = vec![0xff; 4095];
    let VolumeResponse::Attr { attr } =
        call(&svc, session, 4, create("link", target.clone())).unwrap()
    else {
        panic!("expected symlink attributes")
    };
    assert_eq!(attr.kind, rvisor_infra_volume::FileKind::Symlink);
    assert_eq!(
        (attr.uid, attr.gid, attr.size, attr.nlink),
        (12, 34, 4095, 1)
    );
    for (seq, mode, size) in [(5, Some(0o600), None), (6, None, Some(1))] {
        assert!(matches!(
            call(
                &svc,
                session,
                seq,
                VolumeRequest::Setattr {
                    inode: attr.inode,
                    mode,
                    size,
                    uid: None,
                    gid: None,
                    atime_unix_ms: None,
                    mtime_unix_ms: None
                }
            ),
            Err(VolumeError::InvalidArgument(_))
        ));
    }
    assert!(matches!(
        call(&svc, session, 7, create("link", vec![1])),
        Err(VolumeError::AlreadyExists(_))
    ));
    assert!(matches!(
        call(&svc, session, 8, create("more", vec![1])),
        Err(VolumeError::QuotaExceeded { .. })
    ));
    for key in ["link", "link/child"] {
        let result = call(
            &svc,
            0,
            0,
            VolumeRequest::ImportBucketPrefix {
                volume_id: 1,
                grant_id: 1,
                bucket: "bucket".into(),
                prefix: String::new(),
                target_dir: ROOT_INODE,
                objects: vec![rvisor_infra_volume::ImportedBucketObject {
                    key: key.into(),
                    size: 0,
                    pin: ExternalPin::ETag("empty".into()),
                    mtime_unix_ms: 100,
                }],
                eager: false,
            },
        );
        if key == "link" {
            assert!(matches!(result, Err(VolumeError::AlreadyExists(_))));
        } else {
            assert!(matches!(result, Err(VolumeError::NotDir(_))));
        }
    }
    let VolumeResponse::Attr { attr: expected } = call(
        &svc,
        session,
        9,
        VolumeRequest::Setattr {
            inode: attr.inode,
            mode: None,
            size: None,
            uid: Some(56),
            gid: Some(78),
            mtime_unix_ms: Some(432),
            atime_unix_ms: Some(123),
        },
    )
    .unwrap() else {
        panic!("expected updated symlink attributes")
    };
    assert_eq!(
        (
            expected.uid,
            expected.gid,
            expected.mtime_unix_ms,
            expected.atime_unix_ms
        ),
        (56, 78, 432, 123)
    );
    assert_eq!(expected.symlink_target.as_deref(), Some(target.as_slice()));
    let (_, root, _) = svc.snapshot_volume(1, false).unwrap();
    let (tree, _) = VolumeTreeSnapshot::load(&*store, root).unwrap();
    let node = &tree.inodes[&attr.inode];
    assert_eq!(node.attr, expected);
    assert!(node.extents.is_empty() && node.entries.is_empty());
    let mut legacy = store.get_index(&root).unwrap();
    legacy.payload[..2].copy_from_slice(&1u16.to_le_bytes());
    let (old_root, _) = store.put_index(&legacy).unwrap();
    assert!(matches!(
        VolumeTreeSnapshot::load(&*store, old_root),
        Err(VolumeError::Wire(WireError::UnsupportedVersion(1)))
    ));
    drop((svc, log, store));

    let (_, _, reopened) = make_service(&dir, clock, None, VolumeServiceConfig::default());
    assert_eq!(
        call(
            &reopened,
            session,
            10,
            VolumeRequest::Lookup {
                parent: ROOT_INODE,
                name: "link".into(),
            }
        )
        .unwrap(),
        VolumeResponse::Attr { attr: expected }
    );
    call(
        &reopened,
        session,
        11,
        VolumeRequest::Unlink {
            parent: ROOT_INODE,
            name: "link".into(),
            is_dir: false,
        },
    )
    .unwrap();
    call(&reopened, session, 12, create("replacement", target)).unwrap();
}

#[test]
fn local_wal_refuses_v1_log_command_at_startup() {
    let dir = TempDir::new("local-wal-v1");
    let store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).unwrap());
    let log = Arc::new(LocalWalVolumeLog::open(dir.path().join("state")).unwrap());

    let mut v1_cmd = Vec::new();
    v1_cmd.extend_from_slice(&1u16.to_le_bytes()); // unsupported LOG_CMD_VERSION == 1
    v1_cmd.push(1u8);
    v1_cmd.extend_from_slice(&42u64.to_le_bytes());
    log.append(&v1_cmd).unwrap();
    drop(log);

    let reopened_log = Arc::new(LocalWalVolumeLog::open(dir.path().join("state")).unwrap());
    let err = VolumeService::open(
        store,
        reopened_log,
        Arc::new(ManualClock::new(1_000)),
        None,
        VolumeServiceConfig::default(),
    )
    .err()
    .expect("LocalWalVolumeLog containing v1 LogCommand must be refused on open");
    assert!(
        matches!(err, VolumeError::Wire(WireError::UnsupportedVersion(1))),
        "expected UnsupportedVersion(1) for LocalWal v1 record, got: {err:?}"
    );
}

#[test]
fn rename_returns_moved_inode_attr_across_normal_noop_dedupe_and_wal_replay() {
    let dir = TempDir::new("rename-attr-reply");
    let clock = Arc::new(ManualClock::new(300_000));
    let (store, log, svc) = make_service(&dir, clock.clone(), None, VolumeServiceConfig::default());

    let vol = 701;
    svc.create_volume(vol, VolumeConfig::default()).unwrap();
    let (sess, _, _) = svc
        .open_session(vol, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();

    let dir_a = match call(
        &svc,
        sess,
        1,
        VolumeRequest::Mkdir {
            parent: ROOT_INODE,
            name: "a".into(),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("expected Attr, got {other:?}"),
    };
    let dir_b = match call(
        &svc,
        sess,
        2,
        VolumeRequest::Mkdir {
            parent: ROOT_INODE,
            name: "b".into(),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("expected Attr, got {other:?}"),
    };
    let file = match call(
        &svc,
        sess,
        3,
        VolumeRequest::Create {
            parent: dir_a.inode,
            name: "f.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("expected Attr, got {other:?}"),
    };

    // Normal cross-directory rename returns Renamed with updated parent and replaced_inode: None.
    let moved = match call(
        &svc,
        sess,
        4,
        VolumeRequest::Rename {
            old_parent: dir_a.inode,
            old_name: "f.txt".into(),
            new_parent: dir_b.inode,
            new_name: "f_moved.txt".into(),
        },
    )
    .unwrap()
    {
        VolumeResponse::Renamed {
            attr,
            replaced_inode,
        } => {
            assert_eq!(replaced_inode, None);
            attr
        }
        other => panic!("expected Renamed on rename, got {other:?}"),
    };
    assert_eq!(moved.inode, file.inode);
    assert_eq!(moved.parent, dir_b.inode);

    // Dedupe retry with same seq returns cached Renamed.
    let retried = match call(
        &svc,
        sess,
        4,
        VolumeRequest::Rename {
            old_parent: dir_a.inode,
            old_name: "f.txt".into(),
            new_parent: dir_b.inode,
            new_name: "f_moved.txt".into(),
        },
    )
    .unwrap()
    {
        VolumeResponse::Renamed {
            attr,
            replaced_inode,
        } => {
            assert_eq!(replaced_inode, None);
            attr
        }
        other => panic!("expected cached Renamed on dedupe retry, got {other:?}"),
    };
    assert_eq!(retried, moved);

    // Self-rename (no-op path) returns Renamed of the source inode with replaced_inode: None.
    let self_moved = match call(
        &svc,
        sess,
        5,
        VolumeRequest::Rename {
            old_parent: dir_b.inode,
            old_name: "f_moved.txt".into(),
            new_parent: dir_b.inode,
            new_name: "f_moved.txt".into(),
        },
    )
    .unwrap()
    {
        VolumeResponse::Renamed {
            attr,
            replaced_inode,
        } => {
            assert_eq!(replaced_inode, None);
            attr
        }
        other => panic!("expected Renamed on self-rename no-op, got {other:?}"),
    };
    assert_eq!(self_moved.inode, file.inode);
    assert_eq!(self_moved.parent, dir_b.inode);

    // WAL replay recovers both the renamed state and the cached Renamed dedupe reply.
    drop(svc);
    let reopened = VolumeService::open(store, log, clock, None, VolumeServiceConfig::default())
        .expect("reopen volume service from WAL");
    let replayed_dedupe = match call(
        &reopened,
        sess,
        4,
        VolumeRequest::Rename {
            old_parent: dir_a.inode,
            old_name: "f.txt".into(),
            new_parent: dir_b.inode,
            new_name: "f_moved.txt".into(),
        },
    )
    .unwrap()
    {
        VolumeResponse::Renamed {
            attr,
            replaced_inode,
        } => {
            assert_eq!(replaced_inode, None);
            attr
        }
        other => panic!("expected cached Renamed after WAL replay, got {other:?}"),
    };
    assert_eq!(replayed_dedupe, moved);

    // Replacing rename returns `replaced_inode: Some(victim.inode)`, and `Unlink` returns
    // `Unlinked { deleted_inode }`.
    let victim = match call(
        &reopened,
        sess,
        6,
        VolumeRequest::Create {
            parent: dir_b.inode,
            name: "victim.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("expected Attr on create victim, got {other:?}"),
    };
    let replaced_resp = call(
        &reopened,
        sess,
        7,
        VolumeRequest::Rename {
            old_parent: dir_b.inode,
            old_name: "f_moved.txt".into(),
            new_parent: dir_b.inode,
            new_name: "victim.txt".into(),
        },
    )
    .unwrap();
    match replaced_resp {
        VolumeResponse::Renamed {
            attr,
            replaced_inode,
        } => {
            assert_eq!(attr.inode, file.inode);
            assert_eq!(replaced_inode, Some(victim.inode));
        }
        other => panic!("expected Renamed with replaced_inode, got {other:?}"),
    }
    assert_eq!(
        call(
            &reopened,
            sess,
            8,
            VolumeRequest::Unlink {
                parent: dir_b.inode,
                name: "victim.txt".into(),
                is_dir: false,
            },
        )
        .unwrap(),
        VolumeResponse::Unlinked {
            deleted_inode: file.inode,
        }
    );
}

#[test]
fn open_session_preserves_applied_seqs_only_for_same_instance_and_same_epoch() {
    let store = Arc::new(rvisor_blob::MemoryStore::new());
    let log = Arc::new(LocalWalVolumeLog::in_memory());
    let clock = Arc::new(ManualClock::new(10_000));
    let cfg = VolumeServiceConfig {
        max_session_dedup_entries: 4,
        ..VolumeServiceConfig::default()
    };
    let svc = VolumeService::open(store, log, clock, None, cfg).unwrap();

    let vol_id = 777u64;
    svc.create_volume(vol_id, VolumeConfig::default()).unwrap();
    let j = job(42);
    let inst_a = 0x1111_2222_3333_4444u64;
    let inst_b = 0x5555_6666_7777_8888u64;

    let (s1, _, _) = svc
        .open_session_with_instance(vol_id, 0, j, PlacementEpoch(1), inst_a, vec![])
        .unwrap();

    // Commit Create (seq 1), Rename (seq 2), Unlink (seq 3).
    let created = match call(
        &svc,
        s1,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "a.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("expected Attr, got {other:?}"),
    };
    let renamed = match call(
        &svc,
        s1,
        2,
        VolumeRequest::Rename {
            old_parent: ROOT_INODE,
            old_name: "a.txt".into(),
            new_parent: ROOT_INODE,
            new_name: "b.txt".into(),
        },
    )
    .unwrap()
    {
        VolumeResponse::Renamed {
            attr,
            replaced_inode,
        } => {
            assert_eq!(replaced_inode, None);
            attr
        }
        other => panic!("expected Renamed, got {other:?}"),
    };
    assert_eq!(renamed.inode, created.inode);
    assert_eq!(
        call(
            &svc,
            s1,
            3,
            VolumeRequest::Unlink {
                parent: ROOT_INODE,
                name: "b.txt".into(),
                is_dir: false,
            },
        )
        .unwrap(),
        VolumeResponse::Unlinked {
            deleted_inode: created.inode,
        }
    );

    // 1. Reopen with SAME client_instance and SAME placement_epoch -> keeps applied_seqs!
    let (s2, _, _) = svc
        .open_session_with_instance(vol_id, 0, j, PlacementEpoch(1), inst_a, vec![])
        .unwrap();
    assert_ne!(s2, s1);
    assert_eq!(
        call(
            &svc,
            s2,
            1,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "a.txt".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        )
        .unwrap(),
        VolumeResponse::Attr {
            attr: created.clone()
        }
    );
    assert_eq!(
        call(
            &svc,
            s2,
            2,
            VolumeRequest::Rename {
                old_parent: ROOT_INODE,
                old_name: "a.txt".into(),
                new_parent: ROOT_INODE,
                new_name: "b.txt".into(),
            },
        )
        .unwrap(),
        VolumeResponse::Renamed {
            attr: renamed.clone(),
            replaced_inode: None,
        }
    );
    assert_eq!(
        call(
            &svc,
            s2,
            3,
            VolumeRequest::Unlink {
                parent: ROOT_INODE,
                name: "b.txt".into(),
                is_dir: false,
            },
        )
        .unwrap(),
        VolumeResponse::Unlinked {
            deleted_inode: created.inode,
        }
    );

    // 2. Eviction past max_session_dedup_entries (4): push seqs 4, 5 so seq 1 is evicted
    //    while seqs 2..=5 stay cached across another same-instance same-epoch reopen.
    let f4 = match call(
        &svc,
        s2,
        4,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "keep4.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("expected Attr, got {other:?}"),
    };
    let _ = call(
        &svc,
        s2,
        5,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "keep5.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap();
    let (s3, _, _) = svc
        .open_session_with_instance(vol_id, 0, j, PlacementEpoch(1), inst_a, vec![])
        .unwrap();
    // Seq 4 is still cached; seq 1 was evicted so replaying seq 1 re-executes and creates a new inode!
    assert_eq!(
        call(
            &svc,
            s3,
            4,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "keep4.txt".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        )
        .unwrap(),
        VolumeResponse::Attr { attr: f4.clone() }
    );
    let evicted_reexec = match call(
        &svc,
        s3,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "a.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("expected Attr on evicted seq re-execution, got {other:?}"),
    };
    assert_ne!(
        evicted_reexec.inode, created.inode,
        "evicted seq must execute anew rather than returning stale cached reply"
    );

    // 3. Reopen with DIFFERENT client_instance at SAME placement_epoch -> starts empty!
    let (s4, _, _) = svc
        .open_session_with_instance(vol_id, 0, j, PlacementEpoch(1), inst_b, vec![])
        .unwrap();
    let err_diff_inst = call(
        &svc,
        s4,
        4,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "keep4.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap_err();
    assert!(
        matches!(err_diff_inst, VolumeError::AlreadyExists(_)),
        "different client_instance must start with empty applied_seqs, got {err_diff_inst:?}"
    );

    // 4. Reopen with SAME client_instance at NEWER placement_epoch -> starts empty!
    let _ = call(
        &svc,
        s4,
        10,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "epoch1.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap();
    let (s5, _, _) = svc
        .open_session_with_instance(vol_id, 0, j, PlacementEpoch(2), inst_b, vec![])
        .unwrap();
    let err_new_epoch = call(
        &svc,
        s5,
        10,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "epoch1.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap_err();
    assert!(
        matches!(err_new_epoch, VolumeError::AlreadyExists(_)),
        "newer placement_epoch must start with empty applied_seqs, got {err_new_epoch:?}"
    );

    // 5. Reopen with client_instance == 0 never inherits applied_seqs even at same epoch.
    let (s6, _, _) = svc
        .open_session_with_instance(vol_id, 0, j, PlacementEpoch(2), 0, vec![])
        .unwrap();
    let _ = call(
        &svc,
        s6,
        20,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "zero_inst.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap();
    let (s7, _, _) = svc
        .open_session_with_instance(vol_id, 0, j, PlacementEpoch(2), 0, vec![])
        .unwrap();
    let err_zero_inst = call(
        &svc,
        s7,
        20,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "zero_inst.txt".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap_err();
    assert!(
        matches!(err_zero_inst, VolumeError::AlreadyExists(_)),
        "client_instance == 0 must not inherit applied_seqs, got {err_zero_inst:?}"
    );
}

#[test]
fn pause_ends_on_newer_epoch_open_session_keeps_same_epoch_and_prunes_on_tick() {
    use rvisor_infra_volume::Clock;
    let store = Arc::new(rvisor_blob::MemoryStore::new());
    let log = Arc::new(LocalWalVolumeLog::in_memory());
    let clock = Arc::new(ManualClock::new(10_000));
    let cfg = VolumeServiceConfig::default();
    let silence_ms = cfg.recall_silence_ms;
    let svc =
        VolumeService::open(store.clone(), log.clone(), clock.clone(), None, cfg.clone()).unwrap();

    let vol_id = 778u64;
    svc.create_volume(vol_id, VolumeConfig::default()).unwrap();
    let job_a = job(101);
    let job_b = job(102);
    let job_c = job(103);
    let job_d = job(104);

    let (sess_a1, _, _) = svc
        .open_session(vol_id, 0, job_a, PlacementEpoch(2), vec![])
        .unwrap();
    let (sess_b, _, _) = svc
        .open_session(vol_id, 0, job_b, PlacementEpoch(1), vec![])
        .unwrap();

    let f1 = match call(
        &svc,
        sess_a1,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "pause_file1.bin".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("expected Attr, got {other:?}"),
    };
    let f2 = match call(
        &svc,
        sess_a1,
        2,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "pause_file2.bin".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("expected Attr, got {other:?}"),
    };

    // Job A holds Exclusive lease on f1 and announces a 60s pause under epoch 2.
    assert!(matches!(
        call(
            &svc,
            sess_a1,
            3,
            VolumeRequest::AcquireLease {
                inode: f1.inode,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));
    call(
        &svc,
        sess_a1,
        4,
        VolumeRequest::AnnouncePause {
            job_id: job_a,
            until_unix_ms: 10_000 + 60_000,
        },
    )
    .unwrap();
    assert_eq!(svc.pause_entry(job_a), Some((70_000, PlacementEpoch(2))));

    // 1. OpenSession at the SAME epoch (2) MUST keep the pause.
    let (_sess_a2, _, _) = svc
        .open_session(vol_id, 0, job_a, PlacementEpoch(2), vec![])
        .unwrap();
    assert_eq!(svc.pause_entry(job_a), Some((70_000, PlacementEpoch(2))));

    // Contender Job B triggers recall on f1 at t = 10_000. Because Job A is paused until 70_000,
    // advancing past normal recall_silence_ms still does NOT revoke the lease.
    assert!(matches!(
        call(
            &svc,
            sess_b,
            1,
            VolumeRequest::AcquireLease {
                inode: f1.inode,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { holder_job_id } if holder_job_id == job_a
    ));
    clock.advance_ms(silence_ms + 100);
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        0,
        "active pause kept across same-epoch reopen must excuse recall past normal silence deadline"
    );

    // 2. OpenSession at a NEWER epoch (3 > 2) clears the pause AND grants the resumed job one
    //    normal recall interval from the resume time (not immediate revocation and not pause_until).
    let (sess_a3, _, _) = svc
        .open_session(vol_id, 0, job_a, PlacementEpoch(3), vec![])
        .unwrap();
    assert_eq!(
        svc.pause_entry(job_a),
        None,
        "newer-epoch OpenSession must clear job_a's pause"
    );
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        0,
        "resumed job must retain pending recall at the resume tick"
    );
    clock.advance_ms(silence_ms - 1);
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        0,
        "resumed job must retain pending recall until resume + recall_silence_ms"
    );
    clock.advance_ms(1);
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        1,
        "clearing pause on resume must expire pending recall at resume + recall_silence_ms (not pause_until)"
    );

    // 3. After clearing the pause, a fresh contender recall on f2 uses the normal silence deadline
    //    (not the cleared pause deadline).
    let now_after = clock.now_unix_ms();
    assert!(matches!(
        call(
            &svc,
            sess_a3,
            1,
            VolumeRequest::AcquireLease {
                inode: f2.inode,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));
    // Announce another long pause under epoch 3, then immediately resume at epoch 4.
    call(
        &svc,
        sess_a3,
        2,
        VolumeRequest::AnnouncePause {
            job_id: job_a,
            until_unix_ms: now_after + 120_000,
        },
    )
    .unwrap();
    assert_eq!(
        svc.pause_entry(job_a),
        Some((now_after + 120_000, PlacementEpoch(3)))
    );
    let (_sess_a4, _, _) = svc
        .open_session(vol_id, 0, job_a, PlacementEpoch(4), vec![])
        .unwrap();
    assert_eq!(svc.pause_entry(job_a), None);

    assert!(matches!(
        call(
            &svc,
            sess_b,
            2,
            VolumeRequest::AcquireLease {
                inode: f2.inode,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { holder_job_id } if holder_job_id == job_a
    ));
    clock.advance_ms(silence_ms - 1);
    assert_eq!(svc.tick_timeouts().unwrap(), 0);
    clock.advance_ms(1);
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        1,
        "contender recall after pause cleared must expire at normal recall_silence_ms"
    );

    // 4. Expired pause entries are pruned via replicated tick command and persist across WAL replay.
    let t_base = clock.now_unix_ms();
    let (sess_c, _, _) = svc
        .open_session(vol_id, 0, job_c, PlacementEpoch(1), vec![])
        .unwrap();
    let (sess_d, _, _) = svc
        .open_session(vol_id, 0, job_d, PlacementEpoch(2), vec![])
        .unwrap();
    call(
        &svc,
        sess_c,
        1,
        VolumeRequest::AnnouncePause {
            job_id: job_c,
            until_unix_ms: t_base + 5_000,
        },
    )
    .unwrap();
    call(
        &svc,
        sess_d,
        1,
        VolumeRequest::AnnouncePause {
            job_id: job_d,
            until_unix_ms: t_base + 20_000,
        },
    )
    .unwrap();
    assert_eq!(svc.pause_count(), 2);

    clock.advance_ms(4_999);
    assert_eq!(svc.tick_timeouts().unwrap(), 0);
    assert_eq!(svc.pause_count(), 2);

    clock.advance_ms(1);
    assert_eq!(svc.tick_timeouts().unwrap(), 0);
    assert_eq!(svc.pause_entry(job_c), None);
    assert_eq!(
        svc.pause_entry(job_d),
        Some((t_base + 20_000, PlacementEpoch(2)))
    );

    // Reopen from WAL: pruned job_c stays absent and job_d retains its announced_epoch.
    drop(svc);
    let reopened = VolumeService::open(store, log, clock, None, cfg).unwrap();
    assert_eq!(reopened.pause_entry(job_c), None);
    assert_eq!(
        reopened.pause_entry(job_d),
        Some((t_base + 20_000, PlacementEpoch(2)))
    );
}

#[test]
fn resumed_paused_job_gets_one_recall_interval_from_resume() {
    use rvisor_infra_volume::Clock;

    let store = Arc::new(rvisor_blob::MemoryStore::new());
    let log = Arc::new(LocalWalVolumeLog::in_memory());
    let t0 = 10_000u64;
    let clock = Arc::new(ManualClock::new(t0));
    let cfg = VolumeServiceConfig::default();
    let silence_ms = cfg.recall_silence_ms;
    let svc =
        VolumeService::open(store.clone(), log.clone(), clock.clone(), None, cfg.clone()).unwrap();

    let vol_id = 779u64;
    svc.create_volume(vol_id, VolumeConfig::default()).unwrap();
    let job_a = job(201);
    let job_b = job(202);
    let job_c = job(203);

    let (sess_a1, _, _) = svc
        .open_session(vol_id, 0, job_a, PlacementEpoch(2), vec![])
        .unwrap();
    let (sess_b, _, _) = svc
        .open_session(vol_id, 0, job_b, PlacementEpoch(1), vec![])
        .unwrap();

    let create_file = |sess: SessionId, seq: u64, name: &str| -> InodeId {
        match call(
            &svc,
            sess,
            seq,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: name.into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        )
        .unwrap()
        {
            VolumeResponse::Attr { attr } => attr.inode,
            other => panic!("expected Attr, got {other:?}"),
        }
    };

    let f_timeout = create_file(sess_a1, 1, "resume_timeout.bin");
    let f_progress = create_file(sess_a1, 2, "resume_progress.bin");
    let f_release = create_file(sess_a1, 3, "resume_release.bin");
    let f_no_pause = create_file(sess_a1, 4, "no_pause_reopen.bin");

    let acquire_excl = |sess: SessionId, seq: u64, inode: InodeId| -> u64 {
        match call(
            &svc,
            sess,
            seq,
            VolumeRequest::AcquireLease {
                inode,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap()
        {
            VolumeResponse::LeaseGranted { epoch, .. } => epoch,
            other => panic!("expected LeaseGranted, got {other:?}"),
        }
    };

    let e_timeout = acquire_excl(sess_a1, 5, f_timeout);
    let e_progress = acquire_excl(sess_a1, 6, f_progress);
    let e_release = acquire_excl(sess_a1, 7, f_release);

    // At t0: Job B contends on all three leases -> recalls issued with silence_deadline = t0 + S.
    for (seq, inode) in [(1, f_timeout), (2, f_progress), (3, f_release)] {
        assert!(matches!(
            call(
                &svc,
                sess_b,
                seq,
                VolumeRequest::AcquireLease {
                    inode,
                    mode: LeaseMode::Exclusive,
                },
            )
            .unwrap(),
            VolumeResponse::LeasePendingRecall { holder_job_id } if holder_job_id == job_a
        ));
    }

    // Job A announces a pause until T (far later) under epoch 2.
    let pause_until = t0 + 60_000;
    call(
        &svc,
        sess_a1,
        8,
        VolumeRequest::AnnouncePause {
            job_id: job_a,
            until_unix_ms: pause_until,
        },
    )
    .unwrap();
    assert_eq!(
        svc.pause_entry(job_a),
        Some((pause_until, PlacementEpoch(2)))
    );

    // Time advances past t0 + S to t1 (still well before T).
    clock.advance_ms(silence_ms + 10_000);
    let t1 = clock.now_unix_ms();
    assert!(t1 > t0 + silence_ms);
    assert!(t1 + silence_ms < pause_until);
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        0,
        "pause must keep leases alive while paused past t0 + S"
    );

    // At t1, Job A opens a session at a newer epoch (3 > 2), re-presenting all three leases.
    let held = vec![
        HeldLease::File {
            inode: f_timeout,
            mode: LeaseMode::Exclusive,
            epoch: e_timeout,
        },
        HeldLease::File {
            inode: f_progress,
            mode: LeaseMode::Exclusive,
            epoch: e_progress,
        },
        HeldLease::File {
            inode: f_release,
            mode: LeaseMode::Exclusive,
            epoch: e_release,
        },
    ];
    let (sess_a2, _, revoked) = svc
        .open_session(vol_id, 0, job_a, PlacementEpoch(3), held)
        .unwrap();
    assert!(
        revoked.is_empty(),
        "re-presented leases must still be valid on resume OpenSession"
    );
    assert_eq!(
        svc.pause_entry(job_a),
        None,
        "newer-epoch OpenSession must clear job_a's pause"
    );

    // Tick at t1: leases MUST still be held (not immediately revoked).
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        0,
        "resumed job must retain recalled leases at t1"
    );

    // Advance to t1 + S - 1: leases MUST still be held.
    clock.advance_ms(silence_ms - 1);
    assert_eq!(clock.now_unix_ms(), t1 + silence_ms - 1);
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        0,
        "resumed job must retain recalled leases at t1 + S - 1"
    );

    // Within [t1, t1 + S), ReportRecallProgress on f_progress and ReleaseLease on f_release work.
    assert_eq!(
        call(
            &svc,
            sess_a2,
            1,
            VolumeRequest::ReportRecallProgress {
                inode: f_progress,
                epoch: e_progress,
                bytes_remaining: 4096,
            },
        )
        .unwrap(),
        VolumeResponse::Unit
    );
    assert_eq!(
        call(
            &svc,
            sess_a2,
            2,
            VolumeRequest::ReleaseLease {
                inode: f_release,
                epoch: e_release,
            },
        )
        .unwrap(),
        VolumeResponse::Unit
    );
    // B can immediately acquire the released lease.
    assert!(matches!(
        call(
            &svc,
            sess_b,
            4,
            VolumeRequest::AcquireLease {
                inode: f_release,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));

    // Advance 1 ms to t1 + S (still well before T): f_timeout is revoked, f_progress is kept.
    clock.advance_ms(1);
    assert_eq!(clock.now_unix_ms(), t1 + silence_ms);
    assert!(clock.now_unix_ms() < pause_until);
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        1,
        "without progress or release, f_timeout must be revoked at t1 + S (not T)"
    );
    // B can now acquire f_timeout, while f_progress is still held by A (extended by progress).
    assert!(matches!(
        call(
            &svc,
            sess_b,
            5,
            VolumeRequest::AcquireLease {
                inode: f_timeout,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));
    assert!(matches!(
        call(
            &svc,
            sess_b,
            6,
            VolumeRequest::AcquireLease {
                inode: f_progress,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { holder_job_id } if holder_job_id == job_a
    ));

    // f_progress expires at (t1 + S - 1) + S = t1 + 2*S - 1.
    clock.advance_ms(silence_ms - 2);
    assert_eq!(svc.tick_timeouts().unwrap(), 0);
    clock.advance_ms(1);
    assert_eq!(svc.tick_timeouts().unwrap(), 1);

    // An OpenSession for a job with NO pause must NOT extend its pending recall deadline.
    let (sess_c1, _, _) = svc
        .open_session(vol_id, 0, job_c, PlacementEpoch(1), vec![])
        .unwrap();
    let e_no_pause = acquire_excl(sess_c1, 1, f_no_pause);
    assert!(matches!(
        call(
            &svc,
            sess_b,
            7,
            VolumeRequest::AcquireLease {
                inode: f_no_pause,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { holder_job_id } if holder_job_id == job_c
    ));
    clock.advance_ms(silence_ms - 100);
    let (_sess_c2, _, revoked_c) = svc
        .open_session(
            vol_id,
            0,
            job_c,
            PlacementEpoch(2),
            vec![HeldLease::File {
                inode: f_no_pause,
                mode: LeaseMode::Exclusive,
                epoch: e_no_pause,
            }],
        )
        .unwrap();
    assert!(revoked_c.is_empty());
    clock.advance_ms(100);
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        1,
        "OpenSession without a pause must not extend pending recall deadlines"
    );

    // Directory lease pending recall gets the same one-interval extension when a pause ends.
    let d_resume = match call(
        &svc,
        sess_a2,
        3,
        VolumeRequest::Mkdir {
            parent: ROOT_INODE,
            name: "resume_dir".into(),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("expected Attr, got {other:?}"),
    };
    let ep_d = match call(
        &svc,
        sess_a2,
        4,
        VolumeRequest::AcquireDirLease {
            dir_inode: d_resume,
            reserved_ino_count: 8,
        },
    )
    .unwrap()
    {
        VolumeResponse::DirLeaseGranted { epoch, .. } => epoch,
        other => panic!("expected DirLeaseGranted, got {other:?}"),
    };
    assert!(matches!(
        call(
            &svc,
            sess_b,
            8,
            VolumeRequest::AcquireDirLease {
                dir_inode: d_resume,
                reserved_ino_count: 8,
            },
        ),
        Ok(VolumeResponse::DirLeasePendingRecall { holder_job_id }) if holder_job_id == job_a
    ));
    let dir_pause_until = clock.now_unix_ms() + 60_000;
    call(
        &svc,
        sess_a2,
        5,
        VolumeRequest::AnnouncePause {
            job_id: job_a,
            until_unix_ms: dir_pause_until,
        },
    )
    .unwrap();
    clock.advance_ms(silence_ms + 5_000);
    assert_eq!(svc.tick_timeouts().unwrap(), 0);
    let (_sess_a3, _, revoked_d) = svc
        .open_session(
            vol_id,
            0,
            job_a,
            PlacementEpoch(4),
            vec![HeldLease::Dir {
                dir_inode: d_resume,
                epoch: ep_d,
            }],
        )
        .unwrap();
    assert!(revoked_d.is_empty());
    assert_eq!(svc.tick_timeouts().unwrap(), 0);
    clock.advance_ms(silence_ms - 1);
    assert_eq!(svc.tick_timeouts().unwrap(), 0);
    clock.advance_ms(1);
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        1,
        "dir lease recall must expire at resume + recall_silence_ms"
    );
}

struct DropAfterApplyServiceTransport {
    svc: Arc<VolumeService>,
    state: std::sync::Mutex<DropAfterApplyState>,
}

struct DropAfterApplyState {
    drop_after_apply_pause: usize,
    sent: Vec<rvisor_warden_volume::VolumeRequestEnvelope>,
}

impl DropAfterApplyServiceTransport {
    fn new(svc: Arc<VolumeService>) -> Self {
        Self {
            svc,
            state: std::sync::Mutex::new(DropAfterApplyState {
                drop_after_apply_pause: 0,
                sent: Vec::new(),
            }),
        }
    }

    fn set_drop_after_apply_pause(&self, n: usize) {
        self.state.lock().unwrap().drop_after_apply_pause = n;
    }

    fn sent_len(&self) -> usize {
        self.state.lock().unwrap().sent.len()
    }

    fn sent_since(&self, start: usize) -> Vec<rvisor_warden_volume::VolumeRequestEnvelope> {
        self.state.lock().unwrap().sent[start..].to_vec()
    }
}

impl rvisor_warden_volume::VolumeTransport for DropAfterApplyServiceTransport {
    fn send_request(
        &self,
        envelope: rvisor_warden_volume::VolumeRequestEnvelope,
    ) -> Result<rvisor_warden_volume::VolumeResponse, rvisor_warden_volume::VolumeClientError> {
        let is_pause = matches!(
            envelope.request,
            rvisor_warden_volume::VolumeRequest::AnnouncePause { .. }
        );
        self.state.lock().unwrap().sent.push(envelope.clone());

        let frame = rvisor_warden_volume::VolumeMessage::Request(envelope)
            .encode_frame(1)
            .unwrap();
        let (_, srv_msg) = VolumeMessage::decode_frame(&frame).unwrap();
        let srv_env = match srv_msg {
            VolumeMessage::Request(env) => env,
            other => panic!("expected Request, got {other:?}"),
        };
        let srv_res = self
            .svc
            .execute(srv_env)
            .map_err(|e| WireVolumeError::from(&e));

        if is_pause {
            let mut st = self.state.lock().unwrap();
            if st.drop_after_apply_pause > 0 {
                st.drop_after_apply_pause -= 1;
                return Err(rvisor_warden_volume::VolumeClientError::Disconnected(
                    "injected lost AnnouncePause reply after service apply".into(),
                ));
            }
        }

        let resp_frame = VolumeMessage::Response(srv_res).encode_frame(1).unwrap();
        let (_, cli_msg) = rvisor_warden_volume::VolumeMessage::decode_frame(&resp_frame).unwrap();
        match cli_msg {
            rvisor_warden_volume::VolumeMessage::Response(Ok(resp)) => Ok(resp),
            rvisor_warden_volume::VolumeMessage::Response(Err(err)) => Err(
                rvisor_warden_volume::VolumeClientError::from_wire_error(err),
            ),
            other => panic!("expected Response, got {other:?}"),
        }
    }
}

#[test]
fn announce_pause_lost_reply_not_replayed_on_newer_epoch_reconnect() {
    use rvisor_infra_volume::Clock;

    let dir = TempDir::new("announce-pause-no-replay");
    let clock = Arc::new(ManualClock::new(10_000));
    let cfg = VolumeServiceConfig::default();
    let silence_ms = cfg.recall_silence_ms;
    let (_store, _log, svc) = make_service(&dir, clock.clone(), None, cfg);

    let vol_id = 401;
    svc.create_volume(vol_id, VolumeConfig::default()).unwrap();

    let job_a = job(1);
    let job_b = job(2);
    let transport = Arc::new(DropAfterApplyServiceTransport::new(svc.clone()));

    let (session, revoked) = rvisor_warden_volume::VolumeSession::open_with_retries(
        vol_id,
        job_a,
        PlacementEpoch(1),
        vec![],
        Arc::clone(&transport),
        1,
    )
    .unwrap();
    assert!(revoked.is_empty());

    let (sess_b, _, _) = svc
        .open_session(vol_id, 0, job_b, PlacementEpoch(1), vec![])
        .unwrap();

    // Job A creates a file and acquires an Exclusive lease; Job B triggers a recall.
    let f1 = match session
        .call(rvisor_warden_volume::VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "pause_no_replay.bin".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: false,
        })
        .unwrap()
    {
        rvisor_warden_volume::VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("expected Attr, got {other:?}"),
    };
    let lease_epoch = match session
        .call(rvisor_warden_volume::VolumeRequest::AcquireLease {
            inode: f1,
            mode: rvisor_warden_volume::LeaseMode::Exclusive,
        })
        .unwrap()
    {
        rvisor_warden_volume::VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("expected LeaseGranted, got {other:?}"),
    };
    session.track_file_lease(f1, rvisor_warden_volume::LeaseMode::Exclusive, lease_epoch);

    assert!(matches!(
        call(
            &svc,
            sess_b,
            1,
            VolumeRequest::AcquireLease {
                inode: f1,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { holder_job_id } if holder_job_id == job_a
    ));

    // AnnouncePause(T) is applied at epoch 1, but replies are lost until retries are exhausted.
    let t_pause = clock.now_unix_ms() + silence_ms + 60_000;
    transport.set_drop_after_apply_pause(2);
    let err = session.announce_pause(t_pause).unwrap_err();
    assert!(
        err.is_transient_disconnect(),
        "expected transient disconnect, got {err:?}"
    );
    assert_eq!(
        svc.pause_entry(job_a),
        Some((t_pause, PlacementEpoch(1))),
        "service must have applied the epoch-1 pause before the reply was lost"
    );
    assert!(
        session.pending_unacked_seqs().is_empty(),
        "failed announce_pause must not stay in pending_unacked"
    );

    // While still paused at epoch 1, silence is excused past normal recall_silence_ms.
    clock.advance_ms(silence_ms + 5_000);
    assert_eq!(svc.tick_timeouts().unwrap(), 0);

    // Reconnect at epoch 2 opens a new session (ending the pause) and must NOT replay AnnouncePause.
    let sent_before_reconnect = transport.sent_len();
    let outcome = session.reconnect(PlacementEpoch(2)).unwrap();
    assert!(
        outcome.replayed.is_empty(),
        "reconnect(E+1) must not replay AnnouncePause: {:?}",
        outcome.replayed
    );
    let sent_after = transport.sent_since(sent_before_reconnect);
    assert!(
        !sent_after.iter().any(|env| matches!(
            env.request,
            rvisor_warden_volume::VolumeRequest::AnnouncePause { .. }
        )),
        "no AnnouncePause may be sent on the new session after reconnect: {sent_after:?}"
    );
    assert_eq!(
        svc.pause_entry(job_a),
        None,
        "service must have no pause for job_a after reconnect(E+1)"
    );

    // The recalled lease now expires at resume + recall_silence_ms, not at t_pause.
    assert_eq!(svc.tick_timeouts().unwrap(), 0);
    clock.advance_ms(silence_ms - 1);
    assert_eq!(svc.tick_timeouts().unwrap(), 0);
    clock.advance_ms(1);
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        1,
        "recalled lease must expire at resume + recall_silence_ms once pause is cleared"
    );
}

#[test]
fn announce_pause_lowering_deadline_reschedules_pending_recalls() {
    use rvisor_infra_volume::Clock;

    let dir = TempDir::new("announce-pause-lower-deadline");
    let clock = Arc::new(ManualClock::new(10_000));
    let cfg = VolumeServiceConfig::default();
    let silence_ms = cfg.recall_silence_ms;
    let (_store, _log, svc) = make_service(&dir, clock.clone(), None, cfg);

    let vol1 = 501;
    let vol2 = 502;
    svc.create_volume(vol1, VolumeConfig::default()).unwrap();
    svc.create_volume(vol2, VolumeConfig::default()).unwrap();

    let job_a = job(1);
    let job_b = job(2);

    // Multi-volume resume transition: vol1 moves to epoch 2 while vol2 still has an active
    // session at epoch 1.
    let (_sess_a_v1_e1, _, _) = svc
        .open_session(vol1, 0, job_a, PlacementEpoch(1), vec![])
        .unwrap();
    let (sess_a_v2_e1, _, _) = svc
        .open_session(vol2, 0, job_a, PlacementEpoch(1), vec![])
        .unwrap();
    let (sess_a_v1_e2, _, _) = svc
        .open_session(vol1, 0, job_a, PlacementEpoch(2), vec![])
        .unwrap();
    let (sess_b_v1, _, _) = svc
        .open_session(vol1, 0, job_b, PlacementEpoch(1), vec![])
        .unwrap();

    // Job A acquires both a file lease and a directory lease on vol1.
    let f1 = match call(
        &svc,
        sess_a_v1_e2,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "lowered_pause.bin".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: false,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("expected Attr, got {other:?}"),
    };
    let d1 = match call(
        &svc,
        sess_a_v1_e2,
        2,
        VolumeRequest::Mkdir {
            parent: ROOT_INODE,
            name: "lowered_pause_dir".into(),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("expected Attr, got {other:?}"),
    };
    assert!(matches!(
        call(
            &svc,
            sess_a_v1_e2,
            3,
            VolumeRequest::AcquireLease {
                inode: f1,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));
    assert!(matches!(
        call(
            &svc,
            sess_a_v1_e2,
            4,
            VolumeRequest::AcquireDirLease {
                dir_inode: d1,
                reserved_ino_count: 8,
            },
        )
        .unwrap(),
        VolumeResponse::DirLeaseGranted { .. }
    ));

    // Epoch-1 session on vol2 announces a long pause T_long, then Job B triggers recalls on
    // vol1 so both recall expiries enter recall_heap at T_long.
    let t0 = clock.now_unix_ms();
    let t_long = t0 + silence_ms + 60_000;
    let t_short = t0 + silence_ms + 5_000;

    call(
        &svc,
        sess_a_v2_e1,
        0,
        VolumeRequest::AnnouncePause {
            job_id: job_a,
            until_unix_ms: t_long,
        },
    )
    .unwrap();
    assert_eq!(svc.pause_entry(job_a), Some((t_long, PlacementEpoch(1))));

    assert!(matches!(
        call(
            &svc,
            sess_b_v1,
            1,
            VolumeRequest::AcquireLease {
                inode: f1,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { holder_job_id } if holder_job_id == job_a
    ));
    assert!(matches!(
        call(
            &svc,
            sess_b_v1,
            2,
            VolumeRequest::AcquireDirLease {
                dir_inode: d1,
                reserved_ino_count: 8,
            },
        )
        .unwrap(),
        VolumeResponse::DirLeasePendingRecall { holder_job_id } if holder_job_id == job_a
    ));

    // Past the base silence deadline, T_long excuses both recalls.
    clock.advance_ms(silence_ms + 1_000);
    assert_eq!(svc.tick_timeouts().unwrap(), 0);

    // Epoch-2 session on vol1 announces a shorter pause T_short < T_long.
    call(
        &svc,
        sess_a_v1_e2,
        0,
        VolumeRequest::AnnouncePause {
            job_id: job_a,
            until_unix_ms: t_short,
        },
    )
    .unwrap();
    assert_eq!(svc.pause_entry(job_a), Some((t_short, PlacementEpoch(2))));

    // An older-epoch announcement (epoch 1 < epoch 2) is ignored.
    call(
        &svc,
        sess_a_v2_e1,
        0,
        VolumeRequest::AnnouncePause {
            job_id: job_a,
            until_unix_ms: t_long + 10_000,
        },
    )
    .unwrap();
    assert_eq!(svc.pause_entry(job_a), Some((t_short, PlacementEpoch(2))));

    // Both recalls must now expire at T_short (not wait until T_long).
    let to_before_short = (t_short - 1) - clock.now_unix_ms();
    clock.advance_ms(to_before_short);
    assert_eq!(svc.tick_timeouts().unwrap(), 0);

    clock.advance_ms(1);
    assert_eq!(clock.now_unix_ms(), t_short);
    assert_eq!(
        svc.tick_timeouts().unwrap(),
        2,
        "lowering pause via newer-epoch AnnouncePause must reschedule pending file and dir recalls to T_short"
    );

    // Raising a pause at the same epoch keeps the later deadline without premature revocation.
    assert!(matches!(
        call(
            &svc,
            sess_a_v1_e2,
            5,
            VolumeRequest::AcquireLease {
                inode: f1,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));
    let t_base = clock.now_unix_ms();
    let t_mid = t_base + silence_ms + 5_000;
    let t_far = t_base + silence_ms + 20_000;
    call(
        &svc,
        sess_a_v1_e2,
        0,
        VolumeRequest::AnnouncePause {
            job_id: job_a,
            until_unix_ms: t_mid,
        },
    )
    .unwrap();
    assert!(matches!(
        call(
            &svc,
            sess_b_v1,
            3,
            VolumeRequest::AcquireLease {
                inode: f1,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { holder_job_id } if holder_job_id == job_a
    ));
    call(
        &svc,
        sess_a_v1_e2,
        0,
        VolumeRequest::AnnouncePause {
            job_id: job_a,
            until_unix_ms: t_far,
        },
    )
    .unwrap();
    assert_eq!(svc.pause_entry(job_a), Some((t_far, PlacementEpoch(2))));
    clock.advance_ms(t_mid - clock.now_unix_ms());
    assert_eq!(svc.tick_timeouts().unwrap(), 0);
    clock.advance_ms((t_far - 1) - clock.now_unix_ms());
    assert_eq!(svc.tick_timeouts().unwrap(), 0);
    clock.advance_ms(1);
    assert_eq!(svc.tick_timeouts().unwrap(), 1);
}

fn refused_import_error_after_replay_check(keys: &[&str], max_inodes: u64) -> VolumeError {
    let dir = TempDir::new("atomic-import");
    let clock = Arc::new(ManualClock::new(10));
    let (store, log, svc) = make_service(&dir, clock.clone(), None, VolumeServiceConfig::default());
    svc.create_volume(
        1,
        VolumeConfig {
            max_inodes,
            ..VolumeConfig::default()
        },
    )
    .unwrap();
    let before = log.last_index();
    let result = call(
        &svc,
        0,
        0,
        VolumeRequest::ImportBucketPrefix {
            volume_id: 1,
            grant_id: 1,
            bucket: "bucket".into(),
            prefix: String::new(),
            target_dir: ROOT_INODE,
            eager: false,
            objects: keys
                .iter()
                .map(|key| rvisor_infra_volume::ImportedBucketObject {
                    key: (*key).into(),
                    size: 0,
                    pin: ExternalPin::ETag("empty".into()),
                    mtime_unix_ms: 10,
                })
                .collect(),
        },
    );
    let error = result.expect_err("import must be refused");
    assert_eq!(log.last_index(), before);
    drop((svc, log, store));
    let (_, _, svc) = make_service(&dir, clock, None, VolumeServiceConfig::default());
    let (sid, _, _) = svc
        .open_session(1, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();
    assert_eq!(
        call(&svc, sid, 1, VolumeRequest::Readdir { dir: ROOT_INODE }).unwrap(),
        VolumeResponse::Readdir { entries: vec![] }
    );
    error
}

#[test]
fn import_rejects_file_directory_conflicts_before_appending() {
    assert!(matches!(
        refused_import_error_after_replay_check(&["a", "a/b"], 0),
        VolumeError::NotDir(_)
    ));
    assert!(matches!(
        refused_import_error_after_replay_check(&["a/b", "a"], 0),
        VolumeError::IsDir(_)
    ));
}

#[test]
fn import_counts_intermediate_directories_before_appending() {
    assert!(matches!(
        refused_import_error_after_replay_check(&["a/b"], 2),
        VolumeError::QuotaExceeded {
            kind: QuotaKind::Inodes,
            used: 3,
            limit: 2
        }
    ));
}

fn assert_symlink_charge_refused(batch: bool, max_bytes: u64) {
    let dir = TempDir::new("link-quota");
    let (_, log, svc) = make_service(
        &dir,
        Arc::new(ManualClock::new(1)),
        None,
        VolumeServiceConfig::default(),
    );
    svc.create_volume(
        1,
        VolumeConfig {
            max_bytes,
            ..VolumeConfig::default()
        },
    )
    .unwrap();
    let (sid, _, _) = svc
        .open_session(1, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();
    let VolumeResponse::Attr { attr } = call(
        &svc,
        sid,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "sparse".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap() else {
        panic!("expected attr")
    };
    call(
        &svc,
        sid,
        2,
        VolumeRequest::Setattr {
            inode: attr.inode,
            size: Some(u64::MAX),
            mode: None,
            uid: None,
            gid: None,
            atime_unix_ms: None,
            mtime_unix_ms: None,
        },
    )
    .unwrap();
    let request = if batch {
        let VolumeResponse::DirLeaseGranted {
            epoch, ino_start, ..
        } = call(
            &svc,
            sid,
            3,
            VolumeRequest::AcquireDirLease {
                dir_inode: ROOT_INODE,
                reserved_ino_count: 1,
            },
        )
        .unwrap()
        else {
            panic!("expected lease")
        };
        VolumeRequest::PublishDirBatch {
            dir_inode: ROOT_INODE,
            epoch,
            ops: vec![DirBatchOp::Symlink {
                parent: ROOT_INODE,
                inode: ino_start,
                name: "link".into(),
                mode: 0o777,
                uid: 1,
                gid: 2,
                target: vec![1],
                mtime_unix_ms: 1,
            }],
        }
    } else {
        VolumeRequest::Symlink {
            parent: ROOT_INODE,
            name: "link".into(),
            mode: 0o777,
            uid: 1,
            gid: 2,
            target: vec![1],
        }
    };
    let before = log.last_index();
    assert!(matches!(
        call(&svc, sid, 4, request),
        Err(VolumeError::QuotaExceeded {
            kind: QuotaKind::Bytes,
            ..
        })
    ));
    assert_eq!(log.last_index(), before);
    assert!(matches!(
        call(
            &svc,
            sid,
            5,
            VolumeRequest::Lookup {
                parent: ROOT_INODE,
                name: "link".into()
            }
        ),
        Err(VolumeError::NotFound(_))
    ));
}

#[test]
fn symlink_charge_rejects_byte_counter_overflow() {
    for limit in [u64::MAX, 0] {
        assert_symlink_charge_refused(false, limit);
    }
}

#[test]
fn leased_symlink_charge_rejects_byte_counter_overflow() {
    for limit in [u64::MAX, 0] {
        assert_symlink_charge_refused(true, limit);
    }
}

#[test]
fn replay_rejects_flushed_roots_with_unsupported_tree_payloads() {
    let dir = TempDir::new("flushed-root-version");
    let clock = Arc::new(ManualClock::new(1));
    let (store, log, svc) = make_service(&dir, clock.clone(), None, VolumeServiceConfig::default());
    svc.create_volume(1, VolumeConfig::default()).unwrap();
    let root = svc.flush_volume(1).unwrap();
    drop(svc);
    let mut index = store.get_index(&root).unwrap();
    index.payload[..2].copy_from_slice(&1u16.to_le_bytes());
    let (old, _) = store.put_index(&index).unwrap();
    let mut record = 6u16.to_le_bytes().to_vec();
    record.push(9); // RootFlushed
    record.extend(1u64.to_le_bytes());
    record.extend(old.to_bytes());
    record.extend(log.last_index().to_le_bytes());
    log.append(&record).unwrap();
    drop(log);
    let log = Arc::new(LocalWalVolumeLog::open(dir.path().join("state")).unwrap());
    assert!(matches!(
        VolumeService::open(store, log, clock, None, VolumeServiceConfig::default()),
        Err(VolumeError::Wire(WireError::UnsupportedVersion(1)))
    ));
}

#[test]
fn eager_import_rejects_symlink_ancestor_before_staging_data() {
    let dir = TempDir::new("import-eager-collision");
    let bucket = Arc::new(InMemoryBucketStore::new());
    bucket.create_bucket("b", false);
    bucket
        .put_object("b", "link/child", b"twelve bytes", 1)
        .unwrap();
    let (store, log, svc) = make_service(
        &dir,
        Arc::new(ManualClock::new(10)),
        Some(bucket),
        VolumeServiceConfig::default(),
    );
    svc.create_volume(1, VolumeConfig::default()).unwrap();
    let (sid, _, _) = svc
        .open_session(1, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();
    call(
        &svc,
        sid,
        1,
        VolumeRequest::Symlink {
            parent: ROOT_INODE,
            name: "link".into(),
            target: b"s".to_vec(),
            mode: 0o777,
            uid: 0,
            gid: 0,
        },
    )
    .unwrap();
    let before = log.last_index();
    for objects in [
        vec![],
        vec![rvisor_infra_volume::ImportedBucketObject {
            key: "link/child".into(),
            size: 12,
            pin: ExternalPin::ETag("invalid-if-fetched".into()),
            mtime_unix_ms: 1,
        }],
    ] {
        assert!(matches!(
            call(
                &svc,
                0,
                0,
                VolumeRequest::ImportBucketPrefix {
                    volume_id: 1,
                    grant_id: 1,
                    bucket: "b".into(),
                    prefix: String::new(),
                    target_dir: ROOT_INODE,
                    eager: true,
                    objects
                }
            ),
            Err(VolumeError::NotDir(_))
        ));
    }
    assert_eq!(log.last_index(), before);
    assert_eq!(
        store
            .list(Some(rvisor_protocol::BlobClass::Data))
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn rename_directory_updates_parent_nlink_across_all_four_cases() {
    let dir = TempDir::new("rename-dir-nlink");
    let clock = Arc::new(ManualClock::new(100));
    let (_store, _log, svc) = make_service(&dir, clock, None, VolumeServiceConfig::default());
    let vol = 1u64;
    svc.create_volume(vol, VolumeConfig::default()).unwrap();
    let (sid, _, _) = svc
        .open_session(vol, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();

    let mut seq = 0u64;
    let mkdir = |seq: &mut u64, parent: InodeId, name: &str| -> InodeId {
        *seq += 1;
        match call(
            &svc,
            sid,
            *seq,
            VolumeRequest::Mkdir {
                parent,
                name: name.into(),
                mode: 0o755,
                uid: 0,
                gid: 0,
            },
        )
        .unwrap()
        {
            VolumeResponse::Attr { attr } => attr.inode,
            other => panic!("expected Attr from Mkdir, got {other:?}"),
        }
    };
    let nlink_of = |seq: &mut u64, inode: InodeId| -> u32 {
        *seq += 1;
        match call(&svc, sid, *seq, VolumeRequest::Getattr { inode }).unwrap() {
            VolumeResponse::Getattr { attr, .. } => attr.nlink,
            other => panic!("expected Getattr, got {other:?}"),
        }
    };

    let p1 = mkdir(&mut seq, ROOT_INODE, "p1");
    let p2 = mkdir(&mut seq, ROOT_INODE, "p2");
    assert_eq!(nlink_of(&mut seq, p1), 2);
    assert_eq!(nlink_of(&mut seq, p2), 2);

    let a = mkdir(&mut seq, p1, "a");
    let b = mkdir(&mut seq, p1, "b");
    let c = mkdir(&mut seq, p1, "c");
    let d = mkdir(&mut seq, p1, "d");
    let e = mkdir(&mut seq, p2, "e");
    assert_eq!(nlink_of(&mut seq, p1), 6); // `.` + `..` + a, b, c, d
    assert_eq!(nlink_of(&mut seq, p2), 3); // `.` + `..` + e

    // 0. Same-parent, same-name no-op: parent nlink unchanged.
    seq += 1;
    call(
        &svc,
        sid,
        seq,
        VolumeRequest::Rename {
            old_parent: p1,
            old_name: "a".into(),
            new_parent: p1,
            new_name: "a".into(),
        },
    )
    .unwrap();
    assert_eq!(nlink_of(&mut seq, p1), 6);

    // 1. Same-parent rename to a fresh name: parent nlink unchanged.
    seq += 1;
    call(
        &svc,
        sid,
        seq,
        VolumeRequest::Rename {
            old_parent: p1,
            old_name: "a".into(),
            new_parent: p1,
            new_name: "a_renamed".into(),
        },
    )
    .unwrap();
    assert_eq!(nlink_of(&mut seq, p1), 6);

    // 2. Same-parent rename onto an empty directory: parent nlink decremented by 1.
    seq += 1;
    call(
        &svc,
        sid,
        seq,
        VolumeRequest::Rename {
            old_parent: p1,
            old_name: "a_renamed".into(),
            new_parent: p1,
            new_name: "b".into(),
        },
    )
    .unwrap();
    assert_eq!(nlink_of(&mut seq, p1), 5);
    seq += 1;
    assert!(matches!(
        call(&svc, sid, seq, VolumeRequest::Getattr { inode: b }),
        Err(VolumeError::NotFound(_))
    ));
    seq += 1;
    match call(
        &svc,
        sid,
        seq,
        VolumeRequest::Lookup {
            parent: p1,
            name: "b".into(),
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => assert_eq!(attr.inode, a),
        other => panic!("expected Attr from Lookup, got {other:?}"),
    }

    // 3. Cross-parent rename to a fresh name: old parent -1, new parent +1.
    seq += 1;
    call(
        &svc,
        sid,
        seq,
        VolumeRequest::Rename {
            old_parent: p1,
            old_name: "c".into(),
            new_parent: p2,
            new_name: "c_moved".into(),
        },
    )
    .unwrap();
    assert_eq!(nlink_of(&mut seq, p1), 4);
    assert_eq!(nlink_of(&mut seq, p2), 4);
    seq += 1;
    match call(
        &svc,
        sid,
        seq,
        VolumeRequest::Lookup {
            parent: p2,
            name: "c_moved".into(),
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => {
            assert_eq!(attr.inode, c);
            assert_eq!(attr.parent, p2);
        }
        other => panic!("expected Attr from Lookup, got {other:?}"),
    }

    // 4. Cross-parent rename onto an empty directory: old parent -1, new parent unchanged.
    seq += 1;
    call(
        &svc,
        sid,
        seq,
        VolumeRequest::Rename {
            old_parent: p1,
            old_name: "d".into(),
            new_parent: p2,
            new_name: "e".into(),
        },
    )
    .unwrap();
    assert_eq!(nlink_of(&mut seq, p1), 3);
    assert_eq!(nlink_of(&mut seq, p2), 4);
    seq += 1;
    assert!(matches!(
        call(&svc, sid, seq, VolumeRequest::Getattr { inode: e }),
        Err(VolumeError::NotFound(_))
    ));
    seq += 1;
    match call(
        &svc,
        sid,
        seq,
        VolumeRequest::Lookup {
            parent: p2,
            name: "e".into(),
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => {
            assert_eq!(attr.inode, d);
            assert_eq!(attr.parent, p2);
        }
        other => panic!("expected Attr from Lookup, got {other:?}"),
    }
}

#[test]
fn poll_recalls_is_idempotent_until_lease_released_downgraded_or_revoked() {
    let dir = TempDir::new("poll-recalls-idempotent");
    let clock = Arc::new(ManualClock::new(1_000));
    let cfg = VolumeServiceConfig::default();
    let (_store, _log, svc) = make_service(&dir, clock.clone(), None, cfg.clone());
    let vol = 1u64;
    svc.create_volume(vol, VolumeConfig::default()).unwrap();

    let (sess_a, _, _) = svc
        .open_session(vol, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();
    let (sess_b, _, _) = svc
        .open_session(vol, 0, job(2), PlacementEpoch(1), vec![])
        .unwrap();

    let poll_rpc = |session_id: SessionId, job_id: JobId| -> Vec<RecallNotice> {
        match call(
            &svc,
            session_id,
            0,
            VolumeRequest::PollRecalls {
                volume_id: vol,
                job_id,
            },
        )
        .unwrap()
        {
            VolumeResponse::Recalls { notices } => notices,
            other => panic!("expected Recalls, got {other:?}"),
        }
    };

    let file_ino = match call(
        &svc,
        sess_a,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "f.bin".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: false,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("expected Attr, got {other:?}"),
    };
    let dir_ino = match call(
        &svc,
        sess_a,
        2,
        VolumeRequest::Mkdir {
            parent: ROOT_INODE,
            name: "d".into(),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("expected Attr, got {other:?}"),
    };

    // Job A acquires both an Exclusive file lease and a directory lease.
    let file_ep = match call(
        &svc,
        sess_a,
        3,
        VolumeRequest::AcquireLease {
            inode: file_ino,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("expected LeaseGranted, got {other:?}"),
    };
    let dir_ep = match call(
        &svc,
        sess_a,
        4,
        VolumeRequest::AcquireDirLease {
            dir_inode: dir_ino,
            reserved_ino_count: 8,
        },
    )
    .unwrap()
    {
        VolumeResponse::DirLeaseGranted { epoch, .. } => epoch,
        other => panic!("expected DirLeaseGranted, got {other:?}"),
    };
    assert!(poll_rpc(sess_a, job(1)).is_empty());

    // Job B triggers recalls on both the file lease and the directory lease.
    assert_eq!(
        call(
            &svc,
            sess_b,
            1,
            VolumeRequest::AcquireLease {
                inode: file_ino,
                mode: LeaseMode::SharedWrite,
            },
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall {
            holder_job_id: job(1),
        }
    );
    assert!(matches!(
        call(&svc, sess_b, 2, VolumeRequest::Readdir { dir: dir_ino }),
        Err(VolumeError::DirLeasePendingRecall { dir_inode, .. }) if dir_inode == dir_ino
    ));

    let expected_file = RecallNotice::FileRecall {
        volume_id: vol,
        inode: file_ino,
        epoch: file_ep,
        reason: RecallReason::WriteConflict,
    };
    let expected_dir = RecallNotice::DirRecall {
        volume_id: vol,
        dir_inode: dir_ino,
        epoch: dir_ep,
        reason: RecallReason::DirLookup,
    };
    let expected_both = vec![expected_file.clone(), expected_dir.clone()];

    // Calling PollRecalls (and poll_recalls) multiple times before releasing returns the exact
    // same deterministic list each time (simulating a lost first reply).
    assert_eq!(poll_rpc(sess_a, job(1)), expected_both);
    assert_eq!(poll_rpc(sess_a, job(1)), expected_both);
    assert_eq!(svc.poll_recalls(vol, job(1)), expected_both);
    assert_eq!(svc.poll_recalls(vol, job(1)), expected_both);

    // Releasing the file lease clears only the file recall; the dir recall stays idempotent.
    call(
        &svc,
        sess_a,
        5,
        VolumeRequest::ReleaseLease {
            inode: file_ino,
            epoch: file_ep,
        },
    )
    .unwrap();
    assert_eq!(poll_rpc(sess_a, job(1)), vec![expected_dir.clone()]);
    assert_eq!(poll_rpc(sess_a, job(1)), vec![expected_dir]);

    // Releasing the directory lease clears the remaining recall.
    call(
        &svc,
        sess_a,
        6,
        VolumeRequest::ReleaseDirLease {
            dir_inode: dir_ino,
            epoch: dir_ep,
        },
    )
    .unwrap();
    assert!(poll_rpc(sess_a, job(1)).is_empty());

    // Downgrading a recalled Exclusive file lease to SharedWrite clears its recall.
    let file_ep2 = match call(
        &svc,
        sess_a,
        7,
        VolumeRequest::AcquireLease {
            inode: file_ino,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("expected LeaseGranted, got {other:?}"),
    };
    assert_eq!(
        call(
            &svc,
            sess_b,
            3,
            VolumeRequest::AcquireLease {
                inode: file_ino,
                mode: LeaseMode::SharedWrite,
            },
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall {
            holder_job_id: job(1),
        }
    );
    assert_eq!(poll_rpc(sess_a, job(1)).len(), 1);
    let _downgraded_ep = match call(
        &svc,
        sess_a,
        8,
        VolumeRequest::AcquireLease {
            inode: file_ino,
            mode: LeaseMode::SharedWrite,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => {
            assert_ne!(epoch, file_ep2);
            epoch
        }
        other => panic!("expected downgraded LeaseGranted, got {other:?}"),
    };
    assert!(poll_rpc(sess_a, job(1)).is_empty());

    // Revocation on timeout clears pending file and directory recalls.
    let dir_ep2 = match call(
        &svc,
        sess_a,
        9,
        VolumeRequest::AcquireDirLease {
            dir_inode: dir_ino,
            reserved_ino_count: 4,
        },
    )
    .unwrap()
    {
        VolumeResponse::DirLeaseGranted { epoch, .. } => epoch,
        other => panic!("expected DirLeaseGranted, got {other:?}"),
    };
    assert!(matches!(
        call(&svc, sess_b, 4, VolumeRequest::Readdir { dir: dir_ino }),
        Err(VolumeError::DirLeasePendingRecall { dir_inode, .. }) if dir_inode == dir_ino
    ));
    let expected_dir2 = vec![RecallNotice::DirRecall {
        volume_id: vol,
        dir_inode: dir_ino,
        epoch: dir_ep2,
        reason: RecallReason::DirLookup,
    }];
    assert_eq!(poll_rpc(sess_a, job(1)), expected_dir2);
    assert_eq!(poll_rpc(sess_a, job(1)), expected_dir2);

    clock.advance_ms(cfg.recall_silence_ms + 1);
    assert!(poll_rpc(sess_a, job(1)).is_empty());
}

#[test]
fn get_extents_pagination_and_inline_page_budget_on_service() {
    let dir = TempDir::new("get-extents-page");
    let clock = Arc::new(ManualClock::new(1_000));
    let (store, _log, svc) = make_service(&dir, clock, None, VolumeServiceConfig::default());
    let vol = 799;
    svc.create_volume(vol, VolumeConfig::default()).unwrap();
    let (sess, _, _) = svc
        .open_session(vol, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();

    let ino = match call(
        &svc,
        sess,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "sparse_paged.bin".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };
    let ep = match call(
        &svc,
        sess,
        2,
        VolumeRequest::AcquireLease {
            inode: ino,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };

    let (blob_id, _) = store.put_data(&[0xAA; 4096]).unwrap();
    let total_extents = 2_000usize;
    let mut seq = 3u64;
    for chunk_start in (0..total_extents).step_by(500) {
        let chunk_end = (chunk_start + 500).min(total_extents);
        let deltas: Vec<ExtentDelta> = (chunk_start..chunk_end)
            .map(|i| ExtentDelta {
                file_offset: (i as u64) * 8192,
                len: 4096,
                backing: ExtentBacking::Blob(BlobSlice {
                    blob_id,
                    offset: 0,
                    len: 4096,
                }),
            })
            .collect();
        call(
            &svc,
            sess,
            seq,
            VolumeRequest::Publish {
                inode: ino,
                lease_epoch: ep,
                deltas,
                mtime_unix_ms: 100,
                expected_base_versions: None,
            },
        )
        .unwrap();
        seq += 1;
    }

    // 1. Getattr paginates automatically within DEFAULT_EXTENT_PAGE_BYTES (112 KiB).
    let (mut collected, mut has_more) =
        match call(&svc, sess, seq, VolumeRequest::Getattr { inode: ino }).unwrap() {
            VolumeResponse::Getattr {
                extents,
                has_more_extents,
                ..
            } => {
                assert!(has_more_extents);
                assert!(extents.len() < total_extents);
                (extents, has_more_extents)
            }
            other => panic!("unexpected: {other:?}"),
        };
    seq += 1;
    while has_more {
        let after = collected.last().unwrap().file_offset;
        match call(
            &svc,
            sess,
            seq,
            VolumeRequest::GetExtents {
                inode: ino,
                after_offset: Some(after),
                max_bytes: 0,
            },
        )
        .unwrap()
        {
            VolumeResponse::Extents {
                extents,
                has_more: more,
                ..
            } => {
                collected.extend(extents);
                has_more = more;
            }
            other => panic!("unexpected: {other:?}"),
        }
        seq += 1;
    }
    assert_eq!(collected.len(), total_extents);
    for (i, ext) in collected.iter().enumerate() {
        assert_eq!(ext.file_offset, (i as u64) * 8192);
    }

    // 2. Explicit small `max_bytes` on GetExtents returns tightly bounded pages (2 * 66 = 132 B).
    match call(
        &svc,
        sess,
        seq,
        VolumeRequest::GetExtents {
            inode: ino,
            after_offset: None,
            max_bytes: 132,
        },
    )
    .unwrap()
    {
        VolumeResponse::Extents {
            extents, has_more, ..
        } => {
            assert_eq!(extents.len(), 2);
            assert!(has_more);
            assert_eq!(extents[0].file_offset, 0);
            assert_eq!(extents[1].file_offset, 8192);
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn contended_lock_attempts_do_not_append_to_volume_log() {
    let dir = TempDir::new("contended-lock-no-log");
    let clock = Arc::new(ManualClock::new(1_000));
    let (store, _log, svc) = make_service(&dir, clock, None, VolumeServiceConfig::default());

    let vol = 790;
    svc.create_volume(vol, VolumeConfig::default()).unwrap();
    let (sess_a, _, _) = svc
        .open_session(vol, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();
    let (sess_b, _, _) = svc
        .open_session(vol, 0, job(2), PlacementEpoch(1), vec![])
        .unwrap();

    let ino = match call(
        &svc,
        sess_a,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "lockfile.db".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };
    let ep = match call(
        &svc,
        sess_a,
        2,
        VolumeRequest::AcquireLease {
            inode: ino,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };
    let (blob_id, _) = store.put_data(&[0x42; 4096]).unwrap();
    call(
        &svc,
        sess_a,
        3,
        VolumeRequest::Publish {
            inode: ino,
            lease_epoch: ep,
            deltas: vec![ExtentDelta {
                file_offset: 0,
                len: 4096,
                backing: ExtentBacking::Blob(BlobSlice {
                    blob_id,
                    offset: 0,
                    len: 4096,
                }),
            }],
            mtime_unix_ms: 10,
            expected_base_versions: None,
        },
    )
    .unwrap();
    call(
        &svc,
        sess_a,
        4,
        VolumeRequest::ReleaseLease {
            inode: ino,
            epoch: ep,
        },
    )
    .unwrap();

    // Job A acquires Exclusive lock on [0, 100).
    assert!(matches!(
        call(
            &svc,
            sess_a,
            5,
            VolumeRequest::Lock {
                inode: ino,
                owner: 10,
                kind: LockKind::Exclusive,
                start: 0,
                len: 100,
            },
        )
        .unwrap(),
        VolumeResponse::Lock {
            result: LockResult::Acquired,
            ..
        }
    ));

    let log_idx_before = svc.last_applied_index();

    // Repeated contended Lock calls from Job B and from a second owner in Job A must NOT append
    // any entries to the WAL/Raft log, while still returning accurate revalidated metadata.
    for i in 0..25u64 {
        let resp = call(
            &svc,
            sess_b,
            1 + i,
            VolumeRequest::Lock {
                inode: ino,
                owner: 1,
                kind: if i % 2 == 0 {
                    LockKind::Exclusive
                } else {
                    LockKind::Shared
                },
                start: 50,
                len: 20,
            },
        )
        .unwrap();
        match resp {
            VolumeResponse::Lock {
                result,
                revalidated_size,
                extent_versions,
                extent_versions_truncated,
            } => {
                assert_eq!(result, LockResult::Contended);
                assert_eq!(revalidated_size, 4096);
                assert_eq!(extent_versions, vec![(0, 1)]);
                assert!(!extent_versions_truncated);
            }
            other => panic!("expected Contended Lock, got {other:?}"),
        }
    }
    assert!(matches!(
        call(
            &svc,
            sess_a,
            6,
            VolumeRequest::Lock {
                inode: ino,
                owner: 11,
                kind: LockKind::Shared,
                start: 0,
                len: 10,
            },
        )
        .unwrap(),
        VolumeResponse::Lock {
            result: LockResult::Contended,
            ..
        }
    ));
    assert_eq!(
        svc.last_applied_index(),
        log_idx_before,
        "contended Lock attempts must not append any volume log entries"
    );

    // Job A unlocks [0, 100); retrying Job B's previously contended seq (1) now succeeds and logs.
    call(
        &svc,
        sess_a,
        7,
        VolumeRequest::Lock {
            inode: ino,
            owner: 10,
            kind: LockKind::Unlock,
            start: 0,
            len: 100,
        },
    )
    .unwrap();
    let idx_after_unlock = svc.last_applied_index();
    assert_eq!(idx_after_unlock, log_idx_before + 1);

    assert!(matches!(
        call(
            &svc,
            sess_b,
            1,
            VolumeRequest::Lock {
                inode: ino,
                owner: 1,
                kind: LockKind::Exclusive,
                start: 50,
                len: 20,
            },
        )
        .unwrap(),
        VolumeResponse::Lock {
            result: LockResult::Acquired,
            ..
        }
    ));
    assert_eq!(svc.last_applied_index(), idx_after_unlock + 1);
}
