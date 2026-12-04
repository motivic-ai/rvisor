use std::sync::Arc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use rvisor_blob::{BlobSlice, BlobStore};
use rvisor_infra_volume::{
    ByteRangeLock, ExtentBacking, ExtentDelta, LeaseMode, LockKind, LockResult, ManualClock,
    OwnershipMap, ROOT_INODE, RecallNotice, RecallReason, VolumeConfig, VolumeError, VolumeRequest,
    VolumeResponse, VolumeServiceConfig, VolumeTreeSnapshot, walk_reachable_blobs,
};
use rvisor_protocol::PlacementEpoch;

use crate::harness::{call, job, make_service, put_extent, temp_dir};

#[test]
fn advisory_locks_split_merge_handover_and_monotonic_publish_size() {
    let dir = temp_dir("sqlite-locks");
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
    let dir = temp_dir("snap-gc");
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
fn quiesce_barrier_blocks_new_leases_until_snapshot_completes() {
    let dir = temp_dir("quiesce-barrier");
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
    let dir = temp_dir("quota-reclaim");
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
fn contended_lock_attempts_do_not_append_to_volume_log() {
    let dir = temp_dir("contended-lock-no-log");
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
