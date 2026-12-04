use crate::harness::*;

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn exclusive_lease_writes_and_local_locks_zero_rpcs() {
    let srv = MockVolumeServer::new(1);
    let blobs = MockBlobStore::new();

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(1, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(1, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let attr = mount_a
        .create(ROOT_INODE, "sqlite.db", 0o644, 0, 0)
        .unwrap();
    let h_a = mount_a.open(attr.inode, OpenFlags::READ_WRITE).unwrap();
    assert_eq!(
        mount_a.file_lease(attr.inode).map(|(m, _)| m),
        Some(LeaseMode::Exclusive)
    );

    // Baseline RPC count right after acquiring the Exclusive lease.
    let rpcs_before = srv.rpc_count();

    // Perform multiple writes + local POSIX byte-range lock/conflict/unlock transactions:
    // MUST execute with ZERO service RPCs!
    assert_eq!(
        mount_a
            .lock(attr.inode, 101, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );
    assert_eq!(
        mount_a
            .lock(attr.inode, 202, LockKind::Shared, 0, 4096)
            .unwrap(),
        LockResult::Contended
    );
    let payload_a = vec![0xABu8; 6000];
    assert_eq!(mount_a.write(h_a, 0, &payload_a).unwrap(), 6000);
    assert_eq!(mount_a.read(h_a, 0, 6000).unwrap(), payload_a);

    // Unlock locally, re-lock with a second local process owner, overwrite a sub-range.
    mount_a.unlock(attr.inode, 101, 0, 4096).unwrap();
    assert_eq!(
        mount_a
            .lock(attr.inode, 202, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );
    assert_eq!(mount_a.write(h_a, 100, b"patched").unwrap(), 7);
    mount_a.unlock(attr.inode, 202, 0, 4096).unwrap();

    // ASSERT ZERO SERVICE RPCs DURING ALL WRITES, READS, LOCKS, AND UNLOCKS!
    assert_eq!(
        srv.rpc_count(),
        rpcs_before,
        "expected ZERO service RPCs while holding Exclusive lease"
    );

    // Close publishes dirty extents and releases the lease cleanly.
    mount_a.close(h_a).unwrap();
    assert!(mount_a.file_lease(attr.inode).is_none());
    assert_eq!(mount_a.dirty_bytes(attr.inode), 0);

    // Mount B opens and reads exact published bytes.
    let h_b = mount_b.open(attr.inode, OpenFlags::READ_ONLY).unwrap();
    let read_b = mount_b.read(h_b, 0, 6000).unwrap();
    let mut expected = payload_a;
    expected[100..107].copy_from_slice(b"patched");
    assert_eq!(read_b, expected);
    mount_b.close(h_b).unwrap();
}

#[test]
fn unlock_publishes_without_fsync_under_local_only_f14_1() {
    let srv = MockVolumeServer::new(2);
    let blobs = MockBlobStore::new();

    // Both sandboxes use LocalOnly fsync mode (simulating PRAGMA synchronous = OFF).
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(2, JobId::new(0, 10), PlacementEpoch(1))
            .with_fsync_mode(VolumeFsyncMode::LocalOnly),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(2, JobId::new(0, 20), PlacementEpoch(1))
            .with_fsync_mode(VolumeFsyncMode::LocalOnly),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let attr = mount_a
        .create(ROOT_INODE, "shared.db", 0o644, 0, 0)
        .unwrap();
    let h_a = mount_a.open(attr.inode, OpenFlags::SHARED_WRITE).unwrap();
    let h_b = mount_b.open(attr.inode, OpenFlags::SHARED_WRITE).unwrap();
    assert_eq!(
        mount_a.file_lease(attr.inode).map(|(m, _)| m),
        Some(LeaseMode::SharedWrite)
    );

    // Sandbox A acquires exclusive byte-range lock, writes dirty bytes, calls fsync (LocalOnly:
    // does NOT publish remotely!), then calls unlock.
    assert_eq!(
        mount_a
            .lock(attr.inode, 1, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );
    mount_a.write(h_a, 0, b"sqlite-commit-v1").unwrap();
    mount_a.fsync(h_a).unwrap();
    assert_eq!(
        blobs.upload_count(),
        0,
        "LocalOnly fsync must not force remote upload"
    );
    assert_eq!(
        blobs.sync_durable_count(),
        0,
        "LocalOnly fsync must not force remote sync_durable"
    );
    assert!(mount_a.dirty_bytes(attr.inode) > 0);

    let log_len_before_unlock = srv.rpc_log().len();
    mount_a.unlock(attr.inode, 1, 0, 4096).unwrap();

    // Verify Publish RPC arrived STRICTLY BEFORE Lock(Unlock) on the service!
    let log = srv.rpc_log();
    let unlock_slice = &log[log_len_before_unlock..];
    let publish_idx = unlock_slice
        .iter()
        .position(
            |r| matches!(r.request, VolumeRequest::Publish { inode, .. } if inode == attr.inode),
        )
        .expect("Publish RPC must occur on unlock even under LocalOnly");
    let unlock_idx = unlock_slice
        .iter()
        .position(|r| {
            matches!(
                r.request,
                VolumeRequest::Lock {
                    inode,
                    kind: LockKind::Unlock,
                    ..
                } if inode == attr.inode
            )
        })
        .expect("Lock(Unlock) RPC must follow Publish");
    assert!(
        publish_idx < unlock_idx,
        "Publish (idx {publish_idx}) must precede Unlock (idx {unlock_idx})"
    );
    assert_eq!(mount_a.dirty_bytes(attr.inode), 0);

    // Sandbox B acquires lock (revalidates!) and reads exact bytes committed by Sandbox A.
    assert_eq!(
        mount_b
            .lock(attr.inode, 2, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );
    assert_eq!(mount_b.read(h_b, 0, 64).unwrap(), b"sqlite-commit-v1");

    // Sandbox B writes transaction v2 WITHOUT calling fsync at all, then unlocks.
    mount_b.write(h_b, 0, b"sqlite-commit-v2-extended").unwrap();
    mount_b.unlock(attr.inode, 2, 0, 4096).unwrap();

    // Sandbox A re-locks and immediately reads v2!
    assert_eq!(
        mount_a
            .lock(attr.inode, 1, LockKind::Shared, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );
    assert_eq!(
        mount_a.read(h_a, 0, 64).unwrap(),
        b"sqlite-commit-v2-extended"
    );
    mount_a.unlock(attr.inode, 1, 0, 4096).unwrap();
    mount_a.close(h_a).unwrap();
    mount_b.close(h_b).unwrap();
}

#[test]
fn writable_shared_mmap_gate_sqlite_wal_safety_f14_3() {
    let srv = MockVolumeServer::new(3);
    let blobs = MockBlobStore::new();

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(3, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(3, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let attr = mount_a.create(ROOT_INODE, "wal.shm", 0o644, 0, 0).unwrap();

    // 1. No lease -> refused loudly!
    assert_eq!(
        mount_a.mmap_shared_writable(attr.inode),
        Err(VolumeClientError::SharedMmapRefused)
    );

    // 2. SharedWrite lease -> refused loudly!
    let h_sw = mount_a.open(attr.inode, OpenFlags::SHARED_WRITE).unwrap();
    assert_eq!(
        mount_a.mmap_shared_writable(attr.inode),
        Err(VolumeClientError::SharedMmapRefused)
    );
    mount_a.close(h_sw).unwrap();

    // 3. Exclusive lease -> allowed!
    let h_ex = mount_a
        .open(attr.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, ex_epoch) = mount_a.file_lease(attr.inode).unwrap();
    assert_eq!(mount_a.mmap_shared_writable(attr.inode), Ok(()));
    assert!(mount_a.has_writable_shared_mmap(attr.inode));

    // msync publishes immediately while mapping remains open.
    mount_a.write(h_ex, 0, b"wal-frame-1").unwrap();
    mount_a.msync(attr.inode).unwrap();
    assert_eq!(mount_a.dirty_bytes(attr.inode), 0);

    // Write more dirty data, then recall Exclusive lease under default RevokeAfterPublish:
    // publishes dirty data, revokes shared mapping cleanly, releases lease.
    mount_a.write(h_ex, 0, b"wal-frame-2").unwrap();
    let outcome = mount_a.handle_file_recall(attr.inode, ex_epoch).unwrap();
    assert!(matches!(
        outcome,
        FileRecallOutcome::Released {
            shared_mmap_revoked: true,
            ..
        }
    ));
    assert!(!mount_a.has_writable_shared_mmap(attr.inode));
    assert!(mount_a.was_shared_mmap_revoked(attr.inode));
    assert_eq!(
        mount_a.mmap_shared_writable(attr.inode),
        Err(VolumeClientError::SharedMmapRefused)
    );

    // Mount B reads published wal-frame-2.
    let h_b = mount_b.open(attr.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(h_b, 0, 64).unwrap(), b"wal-frame-2");
    mount_b.close(h_b).unwrap();
    mount_a.close(h_ex).unwrap();

    // 4. RefuseDowngrade policy: refuses recall while writable shared mapping is active.
    let mount_strict = SharedVolumeMount::mount(
        MountConfig::new(3, JobId::new(0, 3), PlacementEpoch(1))
            .with_shared_mmap_recall_policy(SharedMmapRecallPolicy::RefuseDowngrade),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let h_s = mount_strict
        .open(attr.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, s_epoch) = mount_strict.file_lease(attr.inode).unwrap();
    mount_strict.mmap_shared_writable(attr.inode).unwrap();
    mount_strict.write(h_s, 0, b"wal-frame-3").unwrap();
    assert_eq!(
        mount_strict.handle_file_recall(attr.inode, s_epoch),
        Err(VolumeClientError::SharedMmapRefused)
    );
    // Dirty data was still published before refusing downgrade, and munmap_shared cleans up.
    assert_eq!(mount_strict.dirty_bytes(attr.inode), 0);
    mount_strict.munmap_shared(attr.inode).unwrap();
    assert!(!mount_strict.has_writable_shared_mmap(attr.inode));
    mount_strict.close(h_s).unwrap();
}

#[test]
fn recall_large_dirty_set_progress_heartbeats_and_lock_handover_f16_3() {
    let srv = MockVolumeServer::new(4);
    let blobs = MockBlobStore::new();

    let chunk_bytes = 16 * 1024; // 16 KiB chunks
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(4, JobId::new(0, 1), PlacementEpoch(1))
            .with_recall_chunk_bytes(chunk_bytes),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(4, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let attr = mount_a.create(ROOT_INODE, "big.bin", 0o644, 0, 0).unwrap();
    let h_a = mount_a
        .open(attr.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, epoch) = mount_a.file_lease(attr.inode).unwrap();

    let rpcs_before = srv.rpc_count();

    // Write 128 KiB (32 pages -> 8 chunks of 16 KiB) + acquire 2 local locks: ZERO RPCs!
    let total_len = 128 * 1024usize;
    let payload: Vec<u8> = (0..total_len).map(|i| ((i * 31) & 0xFF) as u8).collect();
    mount_a.write(h_a, 0, &payload).unwrap();
    assert_eq!(
        mount_a
            .lock(attr.inode, 11, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );
    assert_eq!(
        mount_a
            .lock(attr.inode, 22, LockKind::Shared, 8192, 0)
            .unwrap(),
        LockResult::Acquired
    );
    assert_eq!(srv.rpc_count(), rpcs_before);

    // Queue recall from server and process via `poll_and_handle_recalls(true)`.
    srv.queue_recall(
        JobId::new(0, 1),
        RecallNotice::FileRecall {
            volume_id: 4,
            inode: attr.inode,
            epoch,
            reason: RecallReason::ExclusiveConflict,
        },
    );
    let log_start = srv.rpc_log().len();
    let outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes,
        vec![RecallOutcome::File(FileRecallOutcome::Released {
            inode: attr.inode,
            epoch,
            chunks_published: 8,
            bytes_published: total_len as u64,
            progress_reports_sent: 8,
            locks_handed_over: 2,
            shared_mmap_revoked: false,
        })]
    );

    // Verify ReportRecallProgress heartbeats had strictly decreasing `bytes_remaining` -> 0.
    let log = srv.rpc_log();
    let slice = &log[log_start..];
    let progress_values: Vec<u64> = slice
        .iter()
        .filter_map(|r| match r.request {
            VolumeRequest::ReportRecallProgress {
                inode,
                epoch: ep,
                bytes_remaining,
            } if inode == attr.inode && ep == epoch => Some(bytes_remaining),
            _ => None,
        })
        .collect();
    assert_eq!(
        progress_values,
        vec![
            112 * 1024,
            96 * 1024,
            80 * 1024,
            64 * 1024,
            48 * 1024,
            32 * 1024,
            16 * 1024,
            0,
        ]
    );
    for pair in progress_values.windows(2) {
        assert!(
            pair[0] > pair[1],
            "bytes_remaining must strictly decrease: {progress_values:?}"
        );
    }

    // Verify HandoverLocks occurred strictly before ReleaseLease.
    let handover_idx = slice
        .iter()
        .position(|r| matches!(r.request, VolumeRequest::HandoverLocks { .. }))
        .expect("HandoverLocks must be sent on recall");
    let release_idx = slice
        .iter()
        .position(|r| matches!(r.request, VolumeRequest::ReleaseLease { .. }))
        .expect("ReleaseLease must follow HandoverLocks");
    assert!(handover_idx < release_idx);

    // Verify handed-over locks are live on the service and Mount A seamlessly uses service RPCs now!
    assert!(mount_a.local_locks(attr.inode).is_empty());
    assert_eq!(srv.server_locks(attr.inode).len(), 2);
    assert_eq!(
        mount_b
            .lock(attr.inode, 99, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Contended
    );
    mount_a.unlock(attr.inode, 11, 0, 4096).unwrap();
    assert_eq!(
        mount_b
            .lock(attr.inode, 99, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );

    // Mount B reads all 128 KiB intact!
    let h_b = mount_b.open(attr.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(h_b, 0, total_len).unwrap(), payload);
    mount_b.unlock(attr.inode, 99, 0, 4096).unwrap();
    mount_b.close(h_b).unwrap();
    mount_a.close(h_a).unwrap();
}

#[test]
fn opposed_cross_directory_renames_no_deadlock_f15_2() {
    let srv = MockVolumeServer::new(7);
    srv.set_rename_delay(Some(Duration::from_millis(2)));
    let blobs = MockBlobStore::new();

    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(7, JobId::new(0, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    let dir_a = mount.mkdir(ROOT_INODE, "dir_a", 0o755, 0, 0).unwrap().inode;
    let dir_b = mount.mkdir(ROOT_INODE, "dir_b", 0o755, 0, 0).unwrap().inode;

    mount.acquire_dir_lease(dir_a).unwrap();
    mount.acquire_dir_lease(dir_b).unwrap();

    let count = 16usize;
    for i in 0..count {
        mount.create(dir_a, &format!("a_{i}"), 0o644, 0, 0).unwrap();
        mount.create(dir_b, &format!("b_{i}"), 0o644, 0, 0).unwrap();
    }

    // Launch two threads concurrently issuing opposed cross-directory renames
    // (dir_a -> dir_b and dir_b -> dir_a) plus a third thread creating/flushing concurrently.
    let m1 = Arc::clone(&mount);
    let t1 = thread::spawn(move || {
        for i in 0..count {
            m1.rename(dir_a, &format!("a_{i}"), dir_b, &format!("from_a_{i}"))
                .unwrap();
        }
    });

    let m2 = Arc::clone(&mount);
    let t2 = thread::spawn(move || {
        for i in 0..count {
            m2.rename(dir_b, &format!("b_{i}"), dir_a, &format!("from_b_{i}"))
                .unwrap();
        }
    });

    let m3 = Arc::clone(&mount);
    let t3 = thread::spawn(move || {
        for i in 0..count {
            m3.create(dir_a, &format!("extra_a_{i}"), 0o644, 0, 0)
                .unwrap();
            m3.create(dir_b, &format!("extra_b_{i}"), 0o644, 0, 0)
                .unwrap();
            let _ = m3.flush_dir_batch(dir_a).unwrap();
            let _ = m3.flush_dir_batch(dir_b).unwrap();
        }
    });

    t1.join().expect("rename A->B thread panicked");
    t2.join().expect("rename B->A thread panicked");
    t3.join()
        .expect("concurrent creator/flusher thread panicked");

    mount.flush_dir_batch(dir_a).unwrap();
    mount.flush_dir_batch(dir_b).unwrap();

    let entries_a = mount.readdir(dir_a).unwrap();
    let entries_b = mount.readdir(dir_b).unwrap();
    assert_eq!(entries_a.len(), count * 2);
    assert_eq!(entries_b.len(), count * 2);
    for i in 0..count {
        assert!(entries_a.iter().any(|e| e.name == format!("from_b_{i}")));
        assert!(entries_b.iter().any(|e| e.name == format!("from_a_{i}")));
    }
}

#[test]
fn review_fixes_dir_lease_lookup_fresh_size_and_unlock_releases_idle_lease() {
    let srv = MockVolumeServer::new(15);
    let blobs = MockBlobStore::new();

    let mount = SharedVolumeMount::mount(
        MountConfig::new(15, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // 1. File created under an active directory lease and written locally MUST report its
    //    up-to-date size via `lookup()` (not stale `size: 0` from creation time).
    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let f = mount.create(ROOT_INODE, "sized.bin", 0o644, 0, 0).unwrap();
    let h = mount.open(f.inode, OpenFlags::READ_WRITE).unwrap();
    mount.write(h, 0, &[0x5Au8; 1234]).unwrap();
    let looked_up = mount.lookup(ROOT_INODE, "sized.bin").unwrap();
    assert_eq!(
        looked_up.size, 1234,
        "lookup under dir lease must reflect latest written local_size"
    );
    mount.close(h).unwrap();
    mount.flush_dir_batch(ROOT_INODE).unwrap();
    let looked_up_after_flush = mount.lookup(ROOT_INODE, "sized.bin").unwrap();
    assert_eq!(looked_up_after_flush.size, 1234);

    // 2. When a write handle is closed while holding a local exclusive byte-range lock, the
    //    Exclusive lease stays held until `unlock()`, and `unlock()` releases the now-idle lease!
    let h2 = mount.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    assert_eq!(
        mount.lock(f.inode, 77, LockKind::Exclusive, 0, 0).unwrap(),
        LockResult::Acquired
    );
    mount.write(h2, 0, b"locked-payload").unwrap();
    mount.close(h2).unwrap();
    assert!(
        mount.file_lease(f.inode).is_some(),
        "lease must remain held while local lock is still active"
    );
    mount.unlock(f.inode, 77, 0, 0).unwrap();
    assert!(
        mount.file_lease(f.inode).is_none(),
        "releasing the final local lock after close must release the idle Exclusive lease"
    );
}

#[test]
fn handover_locks_timeout_during_poll_recall_retries_and_does_not_wedge() {
    let srv = MockVolumeServer::new(216);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(216, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(216, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount_a
        .create(ROOT_INODE, "locked_recall.txt", 0o644, 0, 0)
        .unwrap();
    let hw = mount_a
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, e1) = mount_a.file_lease(file.inode).unwrap();
    mount_a.write(hw, 0, b"locked-data").unwrap();
    assert_eq!(
        mount_a
            .lock(file.inode, 42, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );

    // Mount B contends, queuing FileRecall(file.inode, e1) on the service.
    assert!(matches!(
        mount_b.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { .. })
    ));

    // Inject one Timeout before apply on HandoverLocks.
    transport_a
        .state
        .lock()
        .unwrap()
        .handover_locks_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));

    // First poll drains FileRecall from the service, publishes dirty bytes, and fails on HandoverLocks.
    assert_eq!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::Timeout)
    );
    assert!(srv.has_file_lease(file.inode, job_a));

    // Next poll retries the re-deferred FileRecall (service will NOT re-send it), hands over the
    // lock, releases E1, and stops polling.
    let outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert!(matches!(
        outcomes.as_slice(),
        [RecallOutcome::File(FileRecallOutcome::Released {
            inode,
            epoch,
            locks_handed_over: 1,
            ..
        })] if *inode == file.inode && *epoch == e1
    ));
    assert!(mount_a.file_lease(file.inode).is_none());
    assert!(!srv.has_file_lease(file.inode, job_a));

    // The handed-over lock reached the service and contends with Mount B.
    let srv_locks = srv.server_locks(file.inode);
    assert_eq!(srv_locks.len(), 1);
    assert_eq!(srv_locks[0].owner, 42);
    assert_eq!(
        mount_b
            .lock(file.inode, 99, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Contended
    );

    // Polling stops once the recall completes.
    let polls_after = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_after);

    // Inode is NOT wedged: write and open for write succeed afterwards.
    mount_a.write(hw, 0, b"after-handover-retry").unwrap();
    let hw2 = mount_a.open(file.inode, OpenFlags::READ_WRITE).unwrap();
    mount_a.close(hw2).unwrap();
    mount_a.close(hw).unwrap();
    mount_a.unlock(file.inode, 42, 0, 4096).unwrap();

    // Termination check: if HandoverLocks fails and the service revokes the lease before retry,
    // the next poll returns RevokedPreservedDirty and stops polling (never re-defers forever).
    let hw3 = mount_a
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, e3) = mount_a.file_lease(file.inode).unwrap();
    assert_eq!(
        mount_a
            .lock(file.inode, 43, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );
    srv.queue_recall(
        job_a,
        RecallNotice::FileRecall {
            volume_id: 216,
            inode: file.inode,
            epoch: e3,
            reason: RecallReason::ExclusiveConflict,
        },
    );
    transport_a
        .state
        .lock()
        .unwrap()
        .handover_locks_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::Timeout)
    );
    srv.force_revoke_file_lease(file.inode, job_a);

    let revoked = mount_a.poll_and_handle_recalls(true).unwrap();
    assert!(matches!(
        revoked.as_slice(),
        [RecallOutcome::File(FileRecallOutcome::RevokedPreservedDirty { inode, epoch, .. })]
            if *inode == file.inode && *epoch == e3
    ));
    let polls_done = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_done);
    mount_a.close(hw3).unwrap();
}

#[test]
fn deferred_recall_blocks_new_conflicting_acquires_until_handled() {
    let srv = MockVolumeServer::new(226);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(226, job_a, PlacementEpoch(1)),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(226, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // --- Part 1: DirRecall deferred behind an in-flight acquire of an unrelated directory ---
    let dir1 = mount_b.mkdir(ROOT_INODE, "wait_d1", 0o755, 0, 0).unwrap();
    let dir2 = mount_b.mkdir(ROOT_INODE, "wait_d2", 0o755, 0, 0).unwrap();
    let dir3 = mount_b.mkdir(ROOT_INODE, "wait_d3", 0o755, 0, 0).unwrap();

    let d1 = mount_a.acquire_dir_lease(dir1.inode).unwrap();
    mount_a
        .create(dir1.inode, "batched_wait.txt", 0o644, 0, 0)
        .unwrap();
    assert_eq!(mount_a.pending_dir_ops(dir1.inode), 1);

    // Mount B contends on dir1, queuing DirRecall(dir1, d1) on the mock.
    assert_eq!(
        mount_b.lookup(dir1.inode, "batched_wait.txt"),
        Err(VolumeClientError::DirLeasePendingRecall {
            dir_inode: dir1.inode,
            holder_job_id: job_a,
        })
    );

    // While acquire_dir_lease(dir2) is in flight, poll_and_handle_recalls(true) defers
    // DirRecall(dir1, d1). A new acquire_dir_lease(dir3) started while it waits MUST get
    // DirLeasePendingRecall (both during dir2's acquire and after dir2 finishes before poll).
    let mount_a_hook = Arc::clone(&mount_a);
    let dir3_ino = dir3.inode;
    let dir3_during_hook = Arc::new(Mutex::new(None));
    let dir3_during_hook_clone = Arc::clone(&dir3_during_hook);
    transport_a.state.lock().unwrap().on_after_acquire_dir = Some(Box::new(move |_| {
        assert!(
            mount_a_hook
                .poll_and_handle_recalls(true)
                .unwrap()
                .is_empty()
        );
        *dir3_during_hook_clone.lock().unwrap() = Some(mount_a_hook.acquire_dir_lease(dir3_ino));
    }));

    let d2 = mount_a.acquire_dir_lease(dir2.inode).unwrap();
    let res_during = dir3_during_hook
        .lock()
        .unwrap()
        .take()
        .expect("on_after_acquire_dir hook must run");
    assert_eq!(
        res_during,
        Err(VolumeClientError::DirLeasePendingRecall {
            dir_inode: dir3.inode,
            holder_job_id: job_a,
        }),
        "acquire_dir_lease(dir3) while DirRecall(dir1) waits behind dir2 must be refused"
    );

    // After dir2's acquire completes (no acquire in flight), a new acquire_dir_lease(dir3)
    // before the next poll MUST STILL be refused so DirRecall(dir1) wins next.
    assert_eq!(
        mount_a.acquire_dir_lease(dir3.inode),
        Err(VolumeClientError::DirLeasePendingRecall {
            dir_inode: dir3.inode,
            holder_job_id: job_a,
        }),
        "acquire_dir_lease(dir3) while DirRecall(dir1) is waiting must be refused"
    );

    // Next poll runs the waiting DirRecall(dir1, d1) and flushes its batched create to the mock.
    let dir_outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        dir_outcomes,
        vec![RecallOutcome::Dir(DirRecallOutcome::Released {
            dir_inode: dir1.inode,
            epoch: d1,
            ops_flushed: 1,
        })]
    );
    assert!(mount_a.dir_lease(dir1.inode).is_none());
    assert!(!srv.has_dir_lease(dir1.inode, job_a));
    assert!(mount_b.lookup(dir1.inode, "batched_wait.txt").is_ok());
    assert_eq!(
        mount_a.debug_recall_state_counts(),
        (0, 0, 0, 0, 0),
        "waiting_recalls and all recall guards must be empty after waiting DirRecall completes"
    );

    // After the waiting recall completes, directory acquires succeed again.
    let d3 = mount_a.acquire_dir_lease(dir3.inode).unwrap();
    assert_eq!(mount_a.dir_lease(dir3.inode), Some(d3));
    mount_a.handle_dir_recall(dir2.inode, d2).unwrap();
    mount_a.handle_dir_recall(dir3.inode, d3).unwrap();

    // --- Part 2: FileRecall deferred behind an in-flight open of the same inode ---
    let file = mount_b
        .create(ROOT_INODE, "wait_file.txt", 0o644, 0, 0)
        .unwrap();
    let h1 = mount_a.open(file.inode, OpenFlags::SHARED_WRITE).unwrap();
    let (_, e1) = mount_a.file_lease(file.inode).unwrap();
    mount_a.write(h1, 0, b"before-file-wait").unwrap();

    // Mount B contends for Exclusive, queuing FileRecall(file, e1) on the mock.
    assert_eq!(
        mount_b.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall {
            inode: file.inode,
            holder_job_id: job_a,
        })
    );

    let mount_a_hook = Arc::clone(&mount_a);
    let file_ino = file.inode;
    let open3_during_hook = Arc::new(Mutex::new(None));
    let open3_during_hook_clone = Arc::clone(&open3_during_hook);
    transport_a.state.lock().unwrap().on_after_acquire_file = Some(Box::new(move |_| {
        assert!(
            mount_a_hook
                .poll_and_handle_recalls(true)
                .unwrap()
                .is_empty()
        );
        *open3_during_hook_clone.lock().unwrap() =
            Some(mount_a_hook.open(file_ino, OpenFlags::SHARED_WRITE));
    }));

    let h2 = mount_a.open(file.inode, OpenFlags::SHARED_WRITE).unwrap();
    let open3_res = open3_during_hook
        .lock()
        .unwrap()
        .take()
        .expect("on_after_acquire_file hook must run");
    assert_eq!(
        open3_res,
        Err(VolumeClientError::LeasePendingRecall {
            inode: file.inode,
            holder_job_id: job_a,
        }),
        "new open(SHARED_WRITE) while FileRecall waits behind in-flight open must be refused"
    );

    // After h2's open completes, a new open before the next poll must still be refused.
    assert_eq!(
        mount_a.open(file.inode, OpenFlags::SHARED_WRITE),
        Err(VolumeClientError::LeasePendingRecall {
            inode: file.inode,
            holder_job_id: job_a,
        }),
        "new open(SHARED_WRITE) while FileRecall is waiting must be refused"
    );

    // Next poll runs the waiting FileRecall, publishing dirty bytes and releasing e1.
    let file_outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert!(matches!(
        file_outcomes.as_slice(),
        [RecallOutcome::File(FileRecallOutcome::Released { inode, epoch, .. })]
            if *inode == file.inode && *epoch == e1
    ));
    assert!(mount_a.file_lease(file.inode).is_none());
    assert!(!srv.has_file_lease(file.inode, job_a));
    assert_eq!(
        mount_a.debug_recall_state_counts(),
        (0, 0, 0, 0, 0),
        "waiting_recalls and all recall guards must be empty after waiting FileRecall completes"
    );

    let hb_ro = mount_b.open(file.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(hb_ro, 0, 64).unwrap(), b"before-file-wait");
    mount_b.close(hb_ro).unwrap();

    // After the waiting recall completes, opening the file for write succeeds again.
    let h3 = mount_a.open(file.inode, OpenFlags::SHARED_WRITE).unwrap();
    let (_, e2) = mount_a.file_lease(file.inode).unwrap();
    assert!(e2 > e1);
    mount_a.close(h1).unwrap();
    mount_a.close(h2).unwrap();
    mount_a.close(h3).unwrap();
}

#[test]
fn failed_redeferred_recall_does_not_block_new_acquires() {
    let srv = MockVolumeServer::new(227);
    let blobs = MockBlobStore::new();
    let uploader = FailingBlobUploader::new(Arc::clone(&blobs));
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(227, job_a, PlacementEpoch(1)).with_recall_retry_limit(5),
        Arc::clone(&srv),
        Arc::clone(&uploader),
        Arc::clone(&blobs),
    )
    .unwrap();

    let dir1 = mount_a.mkdir(ROOT_INODE, "fail_d1", 0o755, 0, 0).unwrap();
    let dir2 = mount_a.mkdir(ROOT_INODE, "fail_d2", 0o755, 0, 0).unwrap();
    let f1 = mount_a
        .create(ROOT_INODE, "fail_f1.txt", 0o644, 0, 0)
        .unwrap();
    let f2 = mount_a
        .create(ROOT_INODE, "fail_f2.txt", 0o644, 0, 0)
        .unwrap();

    // 1. Failing DirRecall on dir1 re-defers on BlobIo; acquiring dir2 must still succeed.
    let d1 = mount_a.acquire_dir_lease(dir1.inode).unwrap();
    let batched = mount_a
        .create(dir1.inode, "dirty_batched.txt", 0o644, 0, 0)
        .unwrap();
    let h_batched = mount_a
        .open(batched.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(h_batched, 0, b"needs-upload").unwrap();

    uploader.set_fail_uploads(true);
    srv.queue_recall(
        job_a,
        RecallNotice::DirRecall {
            volume_id: 227,
            dir_inode: dir1.inode,
            epoch: d1,
            reason: RecallReason::DirMutation,
        },
    );
    assert!(matches!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::BlobIo(_))
    ));
    assert_eq!(
        mount_a.debug_recall_state_counts().2,
        0,
        "failed re-deferred DirRecall must not set waiting_recalls"
    );

    // A new directory acquire on dir2 MUST NOT be blocked by dir1's failed re-deferred recall.
    let d2 = mount_a.acquire_dir_lease(dir2.inode).unwrap();
    assert_eq!(mount_a.dir_lease(dir2.inode), Some(d2));

    // 2. Failing FileRecall on f1 re-defers on BlobIo; opening f2 (and f1 SHARED_WRITE) must
    //    not be blocked.
    let h_f1 = mount_a.open(f1.inode, OpenFlags::SHARED_WRITE).unwrap();
    let (_, e1) = mount_a.file_lease(f1.inode).unwrap();
    mount_a.write(h_f1, 0, b"dirty-f1").unwrap();
    srv.queue_recall(
        job_a,
        RecallNotice::FileRecall {
            volume_id: 227,
            inode: f1.inode,
            epoch: e1,
            reason: RecallReason::ExclusiveConflict,
        },
    );
    assert!(matches!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::BlobIo(_))
    ));
    assert_eq!(
        mount_a.debug_recall_state_counts().2,
        0,
        "failed re-deferred FileRecall must not set waiting_recalls"
    );

    let h_f2 = mount_a.open(f2.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let h_f1_second = mount_a.open(f1.inode, OpenFlags::SHARED_WRITE).unwrap();

    // Restore uploads and verify both re-deferred recalls finish cleanly on the next poll.
    uploader.set_fail_uploads(false);
    let outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(outcomes.len(), 2);
    mount_a.handle_dir_recall(dir2.inode, d2).unwrap();
    mount_a.close(h_batched).unwrap();
    mount_a.close(h_f2).unwrap();
    mount_a.close(h_f1).unwrap();
    mount_a.close(h_f1_second).unwrap();
}

#[test]
fn review2_unlinked_open_size_only_dir_lease_file_unlock_before_flush() {
    // Mount `unlock` after `lock` on an open, locally unlinked size-only file under an intact
    // directory lease must NOT fail in `publish_inode_internal` with "directory lease loss":
    // like on `main`, `publish_inode_internal` succeeds and `unlock` reaches `VolumeRequest::Lock`
    // (which returns `NotFound` because CreateFile is still batched); then batch flush commits
    // CreateFile + Unlink and close succeeds.
    let srv = MockVolumeServer::new(451);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(451, JobId::new(1, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(451, JobId::new(1, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let f = mount_a
        .create(ROOT_INODE, "unlinked_unlock.bin", 0o644, 0, 0)
        .unwrap();
    let ha = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount_a.truncate(f.inode, 4096).unwrap();
    mount_a
        .unlink(ROOT_INODE, "unlinked_unlock.bin", false)
        .unwrap();

    // `lock` has no dir-lease fast path and hits the service while CreateFile is still batched.
    assert!(matches!(
        mount_a.lock(f.inode, 77, LockKind::Exclusive, 0, 4096),
        Err(VolumeClientError::NotFound(_))
    ));

    let unlock_res = mount_a.unlock(f.inode, 77, 0, 4096);
    assert!(
        matches!(unlock_res, Err(VolumeClientError::NotFound(_))),
        "unlock must pass publish_inode_internal cleanly and reach Lock RPC (NotFound), not fail with dir-lease loss; got: {unlock_res:?}"
    );
    assert!(
        srv.rpc_log().iter().any(|r| matches!(
            r.request,
            VolumeRequest::Lock { inode, owner: 77, kind: LockKind::Unlock, .. } if inode == f.inode
        )),
        "unlock must reach VolumeRequest::Lock(Unlock) instead of aborting in publish_inode_internal"
    );
    assert!(
        mount_a.has_unpublished_state(f.inode),
        "unpublished_size marker must stay intact until the batch commits"
    );

    assert_eq!(mount_a.sync_mount().unwrap(), 2);
    assert!(!mount_a.has_unpublished_state(f.inode));
    mount_a.close(ha).unwrap();
    mount_a.flush_all_and_release_idle().unwrap();
    assert!(matches!(
        mount_b.lookup(ROOT_INODE, "unlinked_unlock.bin"),
        Err(VolumeClientError::NotFound(_))
    ));
    assert!(matches!(
        mount_b.getattr(f.inode),
        Err(VolumeClientError::NotFound(_))
    ));
}

#[test]
fn unlock_waits_for_in_flight_handover_locks_during_file_recall() {
    let srv = MockVolumeServer::new(480);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(480, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(480, JobId::new(2, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let f = mount_a
        .create(ROOT_INODE, "locked.txt", 0o644, 0, 0)
        .unwrap();
    let _h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, ep) = mount_a.file_lease(f.inode).unwrap();
    assert_eq!(
        mount_a
            .lock(f.inode, 77, LockKind::Exclusive, 0, 64)
            .unwrap(),
        LockResult::Acquired
    );

    let handover_entered = SyncTestLatch::new();
    let allow_handover = SyncTestLatch::new();
    {
        let entered = Arc::clone(&handover_entered);
        let allow = Arc::clone(&allow_handover);
        transport_a.state.lock().unwrap().on_before_handover_locks = Some(Box::new(move || {
            entered.signal();
            allow.wait("allow HandoverLocks to proceed");
        }));
    }

    let mount_a_recall = Arc::clone(&mount_a);
    let recall_thread = thread::spawn(move || mount_a_recall.handle_file_recall(f.inode, ep));

    handover_entered.wait("handle_file_recall paused before HandoverLocks");

    let unlock_finished = Arc::new(AtomicBool::new(false));
    let unlock_finished_bg = Arc::clone(&unlock_finished);
    let mount_a_unlock = Arc::clone(&mount_a);
    let unlock_thread = thread::spawn(move || {
        let res = mount_a_unlock.unlock(f.inode, 77, 0, 64);
        unlock_finished_bg.store(true, Ordering::Release);
        res
    });

    // Give `unlock` time to reach `recall_done_cv.wait(...)` and verify it does NOT
    // send `Lock(Unlock)` ahead of the in-flight `HandoverLocks`.
    thread::sleep(Duration::from_millis(25));
    assert!(
        !unlock_finished.load(Ordering::Acquire),
        "unlock must wait for active recall (in-flight HandoverLocks) to finish"
    );

    allow_handover.signal();

    let recall_outcome = recall_thread.join().unwrap().unwrap();
    assert!(matches!(
        recall_outcome,
        FileRecallOutcome::Released {
            locks_handed_over: 1,
            ..
        }
    ));
    unlock_thread.join().unwrap().unwrap();

    assert!(
        srv.server_locks(f.inode).is_empty(),
        "service must have zero locks remaining after HandoverLocks + Unlock"
    );
    assert_eq!(
        mount_b
            .lock(f.inode, 88, LockKind::Exclusive, 0, 64)
            .unwrap(),
        LockResult::Acquired,
        "another mount must immediately acquire an exclusive lock on the unlocked range"
    );
}

#[test]
fn lock_extent_versions_truncated_triggers_paginated_getattr_refresh() {
    let srv = MockVolumeServer::new(493);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(493, JobId::new(1, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(493, JobId::new(2, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let f = mount_a
        .create(ROOT_INODE, "lock_trunc.bin", 0o644, 0, 0)
        .unwrap();
    let hwa = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    for i in 0..6usize {
        mount_a
            .write(hwa, (i as u64) * 8192, &[0x11; 4096])
            .unwrap();
    }
    mount_a.publish_dirty(f.inode).unwrap();
    mount_a.close(hwa).unwrap();
    mount_a.release_idle_leases().unwrap();

    // mount_b caches old bytes via READ_ONLY open.
    let hrb = mount_b.open(f.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(hrb, 5 * 8192, 4096).unwrap(), vec![0x11; 4096]);

    // mount_a updates the tail extent without changing file size.
    let hwa2 = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount_a.write(hwa2, 5 * 8192, &[0x99; 4096]).unwrap();
    mount_a.publish_dirty(f.inode).unwrap();
    mount_a.close(hwa2).unwrap();
    mount_a.release_idle_leases().unwrap();

    // Force Lock to report `extent_versions_truncated = true` AND paginate Getattr at 2 extents/page.
    {
        let mut st = srv.state.lock().unwrap();
        st.force_lock_extent_versions_truncated = true;
        st.max_extents_per_page = Some(2);
    }
    assert_eq!(
        mount_b
            .lock(f.inode, 1, LockKind::Shared, 0, 0)
            .expect("lock with truncated extent_versions"),
        LockResult::Acquired
    );
    // mount_b must have refreshed all 6 extents via paginated Getattr + GetExtents and see 0x99!
    assert_eq!(mount_b.read(hrb, 5 * 8192, 4096).unwrap(), vec![0x99; 4096]);
    mount_b.unlock(f.inode, 1, 0, 0).unwrap();
    mount_b.close(hrb).unwrap();
}
