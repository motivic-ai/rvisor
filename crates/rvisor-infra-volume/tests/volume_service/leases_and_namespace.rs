use std::sync::Arc;
use std::thread;

use rvisor_blob::{BlobSlice, BlobStore};
use rvisor_infra_volume::{
    DirBatchOp, ExtentBacking, ExtentDelta, ExternalObjectStore, ExternalPin, InMemoryBucketStore,
    InodeId, LeaseMode, ManualClock, QuotaKind, ROOT_INODE, RecallNotice, RecallReason,
    VolumeConfig, VolumeError, VolumeLog, VolumeRequest, VolumeResponse, VolumeService,
    VolumeServiceConfig, VolumeTreeSnapshot,
};
use rvisor_protocol::{LeaderTerm, PlacementEpoch, WireError};

use crate::harness::{call, job, make_service, put_extent, temp_dir};

// ---------------------------------------------------------------------------
// 1. Multi-job close-to-open, exclusive lease recall, stale epoch fencing,
//    expected_base_versions, and writable shared mmap refusal (Demos 1, 3, 7)
// ---------------------------------------------------------------------------

#[test]
fn close_to_open_recall_stale_epoch_and_shared_mmap_rules() {
    let dir = temp_dir("cto");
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
    let dir = temp_dir("dirlease");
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
fn opposed_renames_under_two_dir_leases_and_cross_volume_safe_export() {
    let dir = temp_dir("opposed-and-xvol");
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
fn symlink_target_bounds_ownership_quota_snapshot_and_wal_replay() {
    let dir = temp_dir("symlink-wal");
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
fn rename_returns_moved_inode_attr_across_normal_noop_dedupe_and_wal_replay() {
    let dir = temp_dir("rename-attr-reply");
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

fn assert_symlink_charge_refused(batch: bool, max_bytes: u64) {
    let dir = temp_dir("link-quota");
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
fn rename_directory_updates_parent_nlink_across_all_four_cases() {
    let dir = temp_dir("rename-dir-nlink");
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
fn get_extents_pagination_and_inline_page_budget_on_service() {
    let dir = temp_dir("get-extents-page");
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
