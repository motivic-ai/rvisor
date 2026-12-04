use crate::harness::*;

#[test]
fn stale_lease_epoch_on_recall_preserves_dirty_data_and_base_versions() {
    let srv = MockVolumeServer::new(5);
    let blobs = MockBlobStore::new();

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(5, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(5, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Seed file at version 1.
    let attr = mount_a.create(ROOT_INODE, "doc.txt", 0o644, 0, 0).unwrap();
    let h0 = mount_a
        .open(attr.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(h0, 0, b"initial-v1").unwrap();
    mount_a.close(h0).unwrap();

    // Mount A opens exclusively and writes dirty data based on version 1.
    let h_a = mount_a
        .open(attr.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, epoch_a) = mount_a.file_lease(attr.inode).unwrap();
    mount_a.write(h_a, 0, b"partitioned-write-from-a").unwrap();

    // Simulate partition: server revokes Mount A's lease and lets Mount B write version 2!
    srv.force_revoke_file_lease(attr.inode, JobId::new(0, 1));
    let h_b = mount_b
        .open(attr.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_b.write(h_b, 0, b"authoritative-v2-from-b").unwrap();
    mount_b.close(h_b).unwrap();

    // Mount A tries to handle recall -> server rejects Publish with StaleLeaseEpoch!
    let outcome = mount_a.handle_file_recall(attr.inode, epoch_a).unwrap();
    assert!(outcome.is_revoked());
    assert_eq!(
        outcome,
        FileRecallOutcome::RevokedPreservedDirty {
            inode: attr.inode,
            epoch: epoch_a,
            preserved_dirty_bytes: 24,
            preserved_dirty_pages: 1,
        }
    );
    assert!(mount_a.is_lease_revoked(attr.inode));
    assert!(mount_a.file_lease(attr.inode).is_none());
    assert_eq!(mount_a.dirty_bytes(attr.inode), 24);
    assert_eq!(
        mount_a.read(h_a, 0, 64).unwrap(),
        b"partitioned-write-from-a"
    );

    // Subsequent publish attempt MUST NOT clobber Mount B's v2 — fails with ExtentVersionConflict!
    let err = mount_a.publish_dirty(attr.inode).unwrap_err();
    assert!(
        matches!(
            err,
            VolumeClientError::ExtentVersionConflict {
                inode,
                file_offset: 0,
                expected: 1,
                actual: 2,
            } if inode == attr.inode
        ),
        "expected ExtentVersionConflict(1 vs 2), got {err:?}"
    );

    // Mount B's data on the service remains completely intact!
    let h_b2 = mount_b.open(attr.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(
        mount_b.read(h_b2, 0, 64).unwrap(),
        b"authoritative-v2-from-b"
    );
    mount_b.close(h_b2).unwrap();
}

#[test]
fn flush_all_and_release_idle_flushes_dirs_publishes_dirty_and_releases_leases() {
    let srv = MockVolumeServer::new(105);
    let blobs = MockBlobStore::new();
    let cfg = MountConfig::new(105, JobId::new(0, 1), PlacementEpoch(1))
        .with_fsync_mode(VolumeFsyncMode::LocalOnly);
    let mount_a = SharedVolumeMount::mount(
        cfg,
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Create a subdirectory and hold directory leases on both root and subdir.
    let sub = mount_a.mkdir(ROOT_INODE, "sub", 0o755, 0, 0).unwrap();
    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let root_file = mount_a.create(ROOT_INODE, "root.txt", 0o644, 0, 0).unwrap();
    let hr = mount_a
        .open(root_file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(hr, 0, b"from-root-lease").unwrap();
    mount_a.close(hr).unwrap();

    mount_a.acquire_dir_lease(sub.inode).unwrap();
    let sub_file = mount_a.create(sub.inode, "sub.txt", 0o644, 0, 0).unwrap();
    let hs = mount_a
        .open(sub_file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(hs, 0, b"from-sub-lease").unwrap();
    mount_a.close(hs).unwrap();

    // Also create a standalone file outside a dir lease so it holds a file write lease + dirty data.
    let extra = mount_a
        .create(ROOT_INODE, "extra.txt", 0o644, 0, 0)
        .unwrap();
    mount_a.flush_dir_batch(ROOT_INODE).unwrap();
    let he = mount_a
        .open(extra.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(he, 0, b"extra-dirty").unwrap();
    mount_a.close(he).unwrap();

    let before = mount_a.export_mount_state();
    assert_eq!(before.held_dir_leases.len(), 2);
    assert!(!before.dirty_inodes.is_empty());

    mount_a.flush_all_and_release_idle().unwrap();

    let after = mount_a.export_mount_state();
    assert!(after.held_dir_leases.is_empty(), "{after:?}");
    assert!(after.held_file_leases.is_empty(), "{after:?}");
    assert!(after.dirty_inodes.is_empty(), "{after:?}");
    assert!(after.open_handles.is_empty(), "{after:?}");

    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(105, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    for (parent, name, expected) in [
        (ROOT_INODE, "root.txt", b"from-root-lease".as_slice()),
        (sub.inode, "sub.txt", b"from-sub-lease".as_slice()),
        (ROOT_INODE, "extra.txt", b"extra-dirty".as_slice()),
    ] {
        let attr = mount_b.lookup(parent, name).unwrap();
        let h = mount_b.open(attr.inode, OpenFlags::READ_ONLY).unwrap();
        let got = mount_b.read(h, 0, expected.len()).unwrap();
        mount_b.close(h).unwrap();
        assert_eq!(got, expected);
    }
}

#[test]
fn release_idle_leases_reports_rpc_failure_and_retries_pending() {
    use std::sync::atomic::AtomicBool;

    struct FailReleaseTransport {
        inner: Arc<MockVolumeServer>,
        fail_release_dir: AtomicBool,
        fail_publish: AtomicBool,
        fail_release_file: AtomicBool,
    }

    impl VolumeTransport for FailReleaseTransport {
        fn send_request(
            &self,
            envelope: VolumeRequestEnvelope,
        ) -> Result<VolumeResponse, VolumeClientError> {
            if matches!(envelope.request, VolumeRequest::ReleaseDirLease { .. })
                && self.fail_release_dir.load(Ordering::Relaxed)
            {
                return Err(VolumeClientError::Remote {
                    code: rvisor_warden_volume::wire_code::IO,
                    message: "injected release-dir failure".into(),
                });
            }
            if matches!(envelope.request, VolumeRequest::Publish { .. })
                && self.fail_publish.load(Ordering::Relaxed)
            {
                return Err(VolumeClientError::Remote {
                    code: rvisor_warden_volume::wire_code::IO,
                    message: "injected publish failure".into(),
                });
            }
            if matches!(envelope.request, VolumeRequest::ReleaseLease { .. })
                && self.fail_release_file.load(Ordering::Relaxed)
            {
                return Err(VolumeClientError::Remote {
                    code: rvisor_warden_volume::wire_code::IO,
                    message: "injected release-file failure".into(),
                });
            }
            self.inner.send_request(envelope)
        }
    }

    let srv = MockVolumeServer::new(106);
    let blobs = MockBlobStore::new();
    let transport = Arc::new(FailReleaseTransport {
        inner: Arc::clone(&srv),
        fail_release_dir: AtomicBool::new(true),
        fail_publish: AtomicBool::new(false),
        fail_release_file: AtomicBool::new(false),
    });
    let cfg = MountConfig::new(106, JobId::new(0, 1), PlacementEpoch(1))
        .with_fsync_mode(VolumeFsyncMode::LocalOnly);
    let mount = SharedVolumeMount::mount(
        cfg,
        Arc::clone(&transport),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let f = mount.create(ROOT_INODE, "a.txt", 0o644, 0, 0).unwrap();
    let h = mount.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount.write(h, 0, b"abc").unwrap();
    mount.close(h).unwrap();

    // Flush the dir batch first so only the empty dir lease remains for `release_idle_leases`.
    mount.sync_mount().unwrap();
    let err = mount.release_idle_leases().unwrap_err();
    assert!(matches!(err, VolumeClientError::Remote { .. }), "{err:?}");
    // Unconfirmed release must be retained in pending_releases, not forgotten.
    assert_eq!(mount.debug_recall_state_counts().4, 1);

    transport.fail_release_dir.store(false, Ordering::Relaxed);
    mount.release_idle_leases().unwrap();
    assert!(mount.export_mount_state().held_dir_leases.is_empty());
    assert_eq!(mount.debug_recall_state_counts().4, 0);

    // Leave a closed file with dirty data + held file lease by failing Publish on close,
    // publish it via sync_mount while ReleaseLease fails, then verify release_idle_leases
    // reports the pending ReleaseLease failure and confirms it on retry.
    let h2 = mount.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount.write(h2, 0, b"xyz").unwrap();
    transport.fail_publish.store(true, Ordering::Relaxed);
    assert!(mount.close(h2).is_err());
    transport.fail_publish.store(false, Ordering::Relaxed);
    transport.fail_release_file.store(true, Ordering::Relaxed);

    mount.sync_mount().unwrap();
    let err = mount.release_idle_leases().unwrap_err();
    assert!(matches!(err, VolumeClientError::Remote { .. }), "{err:?}");
    assert_eq!(mount.debug_recall_state_counts().4, 1);

    transport.fail_release_file.store(false, Ordering::Relaxed);
    mount.release_idle_leases().unwrap();
    let state = mount.export_mount_state();
    assert!(state.held_file_leases.is_empty());
    assert!(state.dirty_inodes.is_empty());
    assert_eq!(mount.debug_recall_state_counts().4, 0);
}

#[test]
fn poll_recalls_skipped_when_no_leases_held_and_active_while_leased() {
    struct DrainCountingTransport {
        inner: Arc<MockVolumeServer>,
        drain_calls: AtomicUsize,
        pushed: Mutex<Vec<RecallNotice>>,
    }

    impl VolumeTransport for DrainCountingTransport {
        fn send_request(
            &self,
            envelope: VolumeRequestEnvelope,
        ) -> Result<VolumeResponse, VolumeClientError> {
            self.inner.send_request(envelope)
        }

        fn drain_recalls(&self) -> Result<Vec<RecallNotice>, VolumeClientError> {
            self.drain_calls.fetch_add(1, Ordering::AcqRel);
            Ok(std::mem::take(&mut *self.pushed.lock().unwrap()))
        }
    }

    let count_poll_recalls = |srv: &MockVolumeServer| -> usize {
        srv.rpc_log()
            .iter()
            .filter(|r| matches!(r.request, VolumeRequest::PollRecalls { .. }))
            .count()
    };

    let srv = MockVolumeServer::new(105);
    let blobs = MockBlobStore::new();
    let transport = Arc::new(DrainCountingTransport {
        inner: Arc::clone(&srv),
        drain_calls: AtomicUsize::new(0),
        pushed: Mutex::new(Vec::new()),
    });
    let job = JobId::new(0, 1);

    let mount = SharedVolumeMount::mount(
        MountConfig::new(105, job, PlacementEpoch(1)),
        Arc::clone(&transport),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // 1. No leases held: poll_and_handle_recalls(true) sends ZERO PollRecalls RPCs,
    //    while still draining transport-pushed notices.
    transport
        .pushed
        .lock()
        .unwrap()
        .push(RecallNotice::FileRecall {
            volume_id: 105,
            inode: 9999,
            epoch: 1,
            reason: RecallReason::ExclusiveConflict,
        });
    let drained_outcomes = mount.poll_and_handle_recalls(true).unwrap();
    assert_eq!(count_poll_recalls(&srv), 0);
    assert_eq!(transport.drain_calls.load(Ordering::Acquire), 1);
    assert_eq!(
        drained_outcomes,
        vec![RecallOutcome::File(FileRecallOutcome::AlreadyReleased {
            inode: 9999,
            epoch: 1,
        })]
    );

    // Create a file and perform read-only open/read/close: still zero leases -> zero PollRecalls.
    let file = mount.create(ROOT_INODE, "idle.txt", 0o644, 0, 0).unwrap();
    let hr = mount.open(file.inode, OpenFlags::READ_ONLY).unwrap();
    assert!(mount.read(hr, 0, 64).unwrap().is_empty());
    mount.close(hr).unwrap();
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), 0);
    assert_eq!(transport.drain_calls.load(Ordering::Acquire), 2);

    // 2. Exclusive file lease: polls PollRecalls and handles pending recall; stops after release.
    let hw = mount.open(file.inode, OpenFlags::READ_WRITE).unwrap();
    let (mode, ex_epoch) = mount.file_lease(file.inode).expect("exclusive lease held");
    assert_eq!(mode, LeaseMode::Exclusive);

    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), 1);

    // Queue a pending file recall and confirm poll_and_handle_recalls(true) handles it.
    mount.write(hw, 0, b"dirty-before-recall").unwrap();
    srv.queue_recall(
        job,
        RecallNotice::FileRecall {
            volume_id: 105,
            inode: file.inode,
            epoch: ex_epoch,
            reason: RecallReason::ExclusiveConflict,
        },
    );
    let outcomes = mount.poll_and_handle_recalls(true).unwrap();
    assert_eq!(count_poll_recalls(&srv), 2);
    assert!(matches!(
        outcomes.as_slice(),
        [RecallOutcome::File(FileRecallOutcome::Released { inode, epoch, .. })]
            if *inode == file.inode && *epoch == ex_epoch
    ));
    assert!(mount.file_lease(file.inode).is_none());

    // After the file lease was released by recall, polling stops.
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), 2);
    mount.close(hw).unwrap();

    // 3. SharedWrite file lease: polls while held, stops after idle release on close.
    let hsw = mount.open(file.inode, OpenFlags::SHARED_WRITE).unwrap();
    assert_eq!(
        mount.file_lease(file.inode).map(|(m, _)| m),
        Some(LeaseMode::SharedWrite)
    );
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), 3);

    mount.close(hsw).unwrap();
    assert!(mount.file_lease(file.inode).is_none());
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), 3);

    // 4. Directory lease: polls while held, handles DirRecall, stops after release.
    let dir_epoch = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), 4);

    let _batched = mount
        .create(ROOT_INODE, "under_dir_lease.txt", 0o644, 0, 0)
        .unwrap();
    srv.queue_recall(
        job,
        RecallNotice::DirRecall {
            volume_id: 105,
            dir_inode: ROOT_INODE,
            epoch: dir_epoch,
            reason: RecallReason::DirLookup,
        },
    );
    let dir_outcomes = mount.poll_and_handle_recalls(true).unwrap();
    assert_eq!(count_poll_recalls(&srv), 5);
    assert!(matches!(
        dir_outcomes.as_slice(),
        [RecallOutcome::Dir(DirRecallOutcome::Released { dir_inode, epoch, ops_flushed: 1 })]
            if *dir_inode == ROOT_INODE && *epoch == dir_epoch
    ));
    assert!(mount.dir_lease(ROOT_INODE).is_none());

    // After the directory lease was released, polling stops.
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), 5);

    // 5. Restored mount from snapshot: restore_resume keeps polling for surviving leases,
    //    while restore_clone strips leases and sends zero PollRecalls.
    let _hw_snap = mount.open(file.inode, OpenFlags::READ_WRITE).unwrap();
    let snap = mount.export_mount_state();

    let cloned = SharedVolumeMount::restore_clone(
        &snap,
        JobId::new(0, 99),
        PlacementEpoch(2),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let polls_before_clone = count_poll_recalls(&srv);
    assert!(cloned.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), polls_before_clone);

    let (resumed, revoked) = SharedVolumeMount::restore_resume(
        &snap,
        PlacementEpoch(2),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    assert!(revoked.is_empty());
    let polls_before_resume = count_poll_recalls(&srv);
    assert!(resumed.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), polls_before_resume + 1);
}

#[test]
fn poll_recalls_still_polls_while_lease_acquire_is_in_flight() {
    struct AcquireHookTransport {
        inner: Arc<MockVolumeServer>,
        on_acquire_file: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        on_acquire_dir: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        on_publish: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        fail_next_release: Mutex<bool>,
    }

    impl VolumeTransport for AcquireHookTransport {
        fn send_request(
            &self,
            envelope: VolumeRequestEnvelope,
        ) -> Result<VolumeResponse, VolumeClientError> {
            match envelope.request {
                VolumeRequest::AcquireLease { .. } => {
                    if let Some(hook) = self.on_acquire_file.lock().unwrap().take() {
                        hook();
                    }
                }
                VolumeRequest::AcquireDirLease { .. } => {
                    if let Some(hook) = self.on_acquire_dir.lock().unwrap().take() {
                        hook();
                    }
                }
                VolumeRequest::Publish { .. } => {
                    if let Some(hook) = self.on_publish.lock().unwrap().take() {
                        hook();
                    }
                }
                VolumeRequest::ReleaseLease { .. } => {
                    let mut flag = self.fail_next_release.lock().unwrap();
                    if *flag {
                        *flag = false;
                        return Err(VolumeClientError::Timeout);
                    }
                }
                _ => {}
            }
            self.inner.send_request(envelope)
        }
    }

    let count_poll_recalls = |srv: &MockVolumeServer| -> usize {
        srv.rpc_log()
            .iter()
            .filter(|r| matches!(r.request, VolumeRequest::PollRecalls { .. }))
            .count()
    };

    let srv = MockVolumeServer::new(106);
    let blobs = MockBlobStore::new();
    let hooked = Arc::new(AcquireHookTransport {
        inner: Arc::clone(&srv),
        on_acquire_file: Mutex::new(None),
        on_acquire_dir: Mutex::new(None),
        on_publish: Mutex::new(None),
        fail_next_release: Mutex::new(false),
    });

    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(106, JobId::new(0, 1), PlacementEpoch(1)),
            Arc::clone(&hooked),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let file = mount
        .create(ROOT_INODE, "inflight.txt", 0o644, 0, 0)
        .unwrap();

    // Baseline: idle mount does not poll.
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), 0);

    // While AcquireLease is in flight, a concurrent poll_and_handle_recalls(true) MUST poll.
    let mount_for_file = Arc::clone(&mount);
    *hooked.on_acquire_file.lock().unwrap() = Some(Box::new(move || {
        mount_for_file.poll_and_handle_recalls(true).unwrap();
    }));
    let hw = mount.open(file.inode, OpenFlags::READ_WRITE).unwrap();
    assert_eq!(count_poll_recalls(&srv), 1);

    // While a lease is marked `recalling == true` (during recall publish before ReleaseLease),
    // poll_and_handle_recalls(true) MUST still poll.
    mount.write(hw, 0, b"recalling-data").unwrap();
    let (_, ex_epoch) = mount.file_lease(file.inode).unwrap();
    let mount_for_recall = Arc::clone(&mount);
    *hooked.on_publish.lock().unwrap() = Some(Box::new(move || {
        mount_for_recall.poll_and_handle_recalls(true).unwrap();
    }));
    // Also fail ReleaseLease once with Timeout: local usability is dropped immediately,
    // and the next poll_and_handle_recalls(true) retries the pending release so polling stops.
    *hooked.fail_next_release.lock().unwrap() = true;
    assert!(matches!(
        mount.handle_file_recall(file.inode, ex_epoch),
        Err(VolumeClientError::Timeout)
    ));
    assert_eq!(count_poll_recalls(&srv), 2);
    assert!(mount.file_lease(file.inode).is_none());
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), 2);
    mount.close(hw).unwrap();

    // After release, idle again -> zero new polls.
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), 2);

    // While AcquireDirLease is in flight, a concurrent poll_and_handle_recalls(true) MUST poll.
    let mount_for_dir = Arc::clone(&mount);
    *hooked.on_acquire_dir.lock().unwrap() = Some(Box::new(move || {
        mount_for_dir.poll_and_handle_recalls(true).unwrap();
    }));
    let dir_ep = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    assert_eq!(count_poll_recalls(&srv), 3);
    mount.handle_dir_recall(ROOT_INODE, dir_ep).unwrap();

    // After dir lease release, idle again -> zero new polls.
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), 3);
}

#[test]
fn file_recall_via_poll_timeout_retries_on_next_poll_and_stops() {
    let srv = MockVolumeServer::new(203);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(203, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(203, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount_a.create(ROOT_INODE, "rec.txt", 0o644, 0, 0).unwrap();
    let hw = mount_a
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(hw, 0, b"payload-before-recall").unwrap();

    // Contender B triggers a FileRecall on the service.
    assert!(matches!(
        mount_b.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { .. })
    ));

    // Inject Timeout before apply on ReleaseLease once.
    transport_a
        .state
        .lock()
        .unwrap()
        .release_file_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));

    // First poll_and_handle_recalls(true) drains the recall, publishes dirty bytes, and times out
    // on ReleaseLease. Local usability is dropped immediately, server still holds the lease.
    assert_eq!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::Timeout)
    );
    assert_eq!(count_poll_recalls_on(&srv), 1);
    assert!(mount_a.file_lease(file.inode).is_none());
    assert!(mount_a.session().held_leases().is_empty());
    assert!(srv.has_file_lease(file.inode, job_a));

    // Second poll_and_handle_recalls(true) retries ReleaseLease, completes it, and stops polling.
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert!(!srv.has_file_lease(file.inode, job_a));
    assert_eq!(count_poll_recalls_on(&srv), 1);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), 1);

    // Mount B can now acquire Exclusive immediately and read published bytes.
    let hb = mount_b
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    assert_eq!(mount_b.read(hb, 0, 64).unwrap(), b"payload-before-recall");
    mount_b.close(hb).unwrap();
    mount_a.close(hw).unwrap();
}

#[test]
fn publish_conflict_release_timeout_leaves_no_session_orphan_and_stops_polling() {
    let srv = MockVolumeServer::new(204);
    let blobs = MockBlobStore::new();

    let parent = SharedVolumeMount::mount(
        MountConfig::new(204, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = parent
        .create(ROOT_INODE, "conflict.bin", 0o644, 0, 0)
        .unwrap();
    let h0 = parent.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    parent.write(h0, 0, b"v1-base").unwrap();
    parent.close(h0).unwrap();

    // Parent dirties page 0 at base_version 1, snapshots, then publishes v2.
    let h1 = parent.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    parent.write(h1, 0, b"v2-from-parent").unwrap();
    let snap = parent.export_mount_state();
    parent.close(h1).unwrap();

    // Clone inherits strict dirty page (base_version=1) over server v2.
    let clone_job = JobId::new(0, 2);
    let transport_clone = FaultHookTransport::new(Arc::clone(&srv));
    let clone = SharedVolumeMount::restore_clone(
        &snap,
        clone_job,
        PlacementEpoch(1),
        Arc::clone(&transport_clone),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Fail the conflict-path ReleaseLease once with Timeout before apply.
    transport_clone
        .state
        .lock()
        .unwrap()
        .release_file_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));

    let err = clone.publish_dirty(file.inode).unwrap_err();
    assert!(matches!(
        err,
        VolumeClientError::ExtentVersionConflict {
            inode,
            file_offset: 0,
            expected: 1,
            actual: 2,
        } if inode == file.inode
    ));

    // No orphan in session.held_leases; server lease is released on next poll, then polling stops.
    assert!(
        clone.session().held_leases().is_empty(),
        "conflict path must not leave an orphan lease in session.held_leases"
    );
    assert!(srv.has_file_lease(file.inode, clone_job));

    let polls_before = count_poll_recalls_on(&srv);
    assert!(clone.poll_and_handle_recalls(true).unwrap().is_empty());
    assert!(!srv.has_file_lease(file.inode, clone_job));
    assert_eq!(count_poll_recalls_on(&srv), polls_before);
    assert!(clone.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_before);
}

#[test]
fn stale_epoch_and_reopen_revocation_for_old_epoch_preserve_newer_lease() {
    let srv = MockVolumeServer::new(205);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 1);

    let mount = SharedVolumeMount::mount(
        MountConfig::new(205, job, PlacementEpoch(1)),
        Arc::clone(&transport),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount.create(ROOT_INODE, "ep.txt", 0o644, 0, 0).unwrap();

    // Acquire and release E1, then acquire newer E2.
    let h1 = mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, e1) = mount.file_lease(file.inode).unwrap();
    mount.close(h1).unwrap();

    let h2 = mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, e2) = mount.file_lease(file.inode).unwrap();
    assert!(e2 > e1);

    // Acquire and release D1, then acquire newer D2.
    let d1 = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    mount.handle_dir_recall(ROOT_INODE, d1).unwrap();
    let d2 = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    assert!(d2 > d1);

    // 1. Stale-epoch recalls for old epochs E1 / D1 must not untrack or clear E2 / D2.
    assert_eq!(
        mount.handle_file_recall(file.inode, e1).unwrap(),
        FileRecallOutcome::AlreadyReleased {
            inode: file.inode,
            epoch: e1,
        }
    );
    assert_eq!(
        mount.handle_dir_recall(ROOT_INODE, d1).unwrap(),
        DirRecallOutcome::AlreadyReleased {
            dir_inode: ROOT_INODE,
            epoch: d1,
        }
    );
    assert_eq!(
        mount.file_lease(file.inode),
        Some((LeaseMode::Exclusive, e2))
    );
    assert!(!mount.is_lease_revoked(file.inode));
    assert_eq!(mount.dir_lease(ROOT_INODE), Some(d2));
    assert!(mount.session().held_leases().contains(&HeldLease::File {
        inode: file.inode,
        mode: LeaseMode::Exclusive,
        epoch: e2,
    }));
    assert!(mount.session().held_leases().contains(&HeldLease::Dir {
        dir_inode: ROOT_INODE,
        epoch: d2,
    }));

    // 2. Reopen-time revocation reporting old epochs E1 / D1 (both on explicit reconnect and
    //    automatic reopen) must not untrack or clear newer E2 / D2.
    transport
        .state
        .lock()
        .unwrap()
        .extra_open_session_revoked
        .extend([
            HeldLease::File {
                inode: file.inode,
                mode: LeaseMode::Exclusive,
                epoch: e1,
            },
            HeldLease::Dir {
                dir_inode: ROOT_INODE,
                epoch: d1,
            },
        ]);
    let rec = mount.reconnect(PlacementEpoch(2)).unwrap();
    assert_eq!(rec.revoked_leases.len(), 2);
    assert_eq!(
        mount.file_lease(file.inode),
        Some((LeaseMode::Exclusive, e2))
    );
    assert!(!mount.is_lease_revoked(file.inode));
    assert_eq!(mount.dir_lease(ROOT_INODE), Some(d2));
    assert!(mount.session().held_leases().contains(&HeldLease::File {
        inode: file.inode,
        mode: LeaseMode::Exclusive,
        epoch: e2,
    }));
    assert!(mount.session().held_leases().contains(&HeldLease::Dir {
        dir_inode: ROOT_INODE,
        epoch: d2,
    }));

    // Also verify automatic reopen_if_unchanged + reconcile_session_revocations.
    transport
        .state
        .lock()
        .unwrap()
        .extra_open_session_revoked
        .extend([
            HeldLease::File {
                inode: file.inode,
                mode: LeaseMode::Exclusive,
                epoch: e1,
            },
            HeldLease::Dir {
                dir_inode: ROOT_INODE,
                epoch: d1,
            },
        ]);
    srv.set_disconnect_before_apply(1);
    let _ = mount.lookup(ROOT_INODE, "ep.txt").unwrap();
    assert_eq!(
        mount.file_lease(file.inode),
        Some((LeaseMode::Exclusive, e2))
    );
    assert!(!mount.is_lease_revoked(file.inode));
    assert_eq!(mount.dir_lease(ROOT_INODE), Some(d2));
    assert!(mount.session().held_leases().contains(&HeldLease::File {
        inode: file.inode,
        mode: LeaseMode::Exclusive,
        epoch: e2,
    }));
    assert!(mount.session().held_leases().contains(&HeldLease::Dir {
        dir_inode: ROOT_INODE,
        epoch: d2,
    }));

    mount.close(h2).unwrap();
    mount.handle_dir_recall(ROOT_INODE, d2).unwrap();
}

#[test]
fn untracked_recall_notice_sends_release_without_in_flight_acquire() {
    let srv = MockVolumeServer::new(206);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(206, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(206, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount_a
        .create(ROOT_INODE, "orphan.txt", 0o644, 0, 0)
        .unwrap();

    // Create an orphan file lease directly on the server (untracked in mount_a's cache/session).
    let orphan_file_epoch = match mount_a
        .session()
        .call(VolumeRequest::AcquireLease {
            inode: file.inode,
            mode: LeaseMode::Exclusive,
        })
        .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected response: {other:?}"),
    };
    assert!(mount_a.file_lease(file.inode).is_none());
    assert!(srv.has_file_lease(file.inode, job_a));

    // Push recall for the untracked file lease with no acquire in flight -> must send ReleaseLease!
    transport_a
        .state
        .lock()
        .unwrap()
        .pushed_recalls
        .push(RecallNotice::FileRecall {
            volume_id: 206,
            inode: file.inode,
            epoch: orphan_file_epoch,
            reason: RecallReason::ExclusiveConflict,
        });
    let outcomes = mount_a.poll_and_handle_recalls(false).unwrap();
    assert!(matches!(
        outcomes.as_slice(),
        [RecallOutcome::File(FileRecallOutcome::Released { inode, epoch, .. })]
            if *inode == file.inode && *epoch == orphan_file_epoch
    ));
    assert!(!srv.has_file_lease(file.inode, job_a));
    let hb = mount_b
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_b.close(hb).unwrap();

    // Same for an untracked directory lease.
    let orphan_dir_epoch = match mount_a
        .session()
        .call(VolumeRequest::AcquireDirLease {
            dir_inode: ROOT_INODE,
            reserved_ino_count: 16,
        })
        .unwrap()
    {
        VolumeResponse::DirLeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected response: {other:?}"),
    };
    assert!(mount_a.dir_lease(ROOT_INODE).is_none());
    assert!(srv.has_dir_lease(ROOT_INODE, job_a));

    transport_a
        .state
        .lock()
        .unwrap()
        .pushed_recalls
        .push(RecallNotice::DirRecall {
            volume_id: 206,
            dir_inode: ROOT_INODE,
            epoch: orphan_dir_epoch,
            reason: RecallReason::ExclusiveConflict,
        });
    let dir_outcomes = mount_a.poll_and_handle_recalls(false).unwrap();
    assert!(matches!(
        dir_outcomes.as_slice(),
        [RecallOutcome::Dir(DirRecallOutcome::Released { dir_inode, epoch, ops_flushed: 0 })]
            if *dir_inode == ROOT_INODE && *epoch == orphan_dir_epoch
    ));
    assert!(!srv.has_dir_lease(ROOT_INODE, job_a));
    let d_b = mount_b.acquire_dir_lease(ROOT_INODE).unwrap();
    mount_b.handle_dir_recall(ROOT_INODE, d_b).unwrap();

    // Stale-epoch answer for a completely unknown recall is treated as success (AlreadyReleased)
    // and leaves no pending release.
    transport_a
        .state
        .lock()
        .unwrap()
        .pushed_recalls
        .push(RecallNotice::FileRecall {
            volume_id: 206,
            inode: file.inode,
            epoch: 99999,
            reason: RecallReason::ExclusiveConflict,
        });
    let stale_out = mount_a.poll_and_handle_recalls(false).unwrap();
    assert_eq!(
        stale_out,
        vec![RecallOutcome::File(FileRecallOutcome::AlreadyReleased {
            inode: file.inode,
            epoch: 99999,
        })]
    );
    let polls_before = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_before);
}

#[test]
fn recall_during_in_flight_acquire_is_deferred_and_handled_on_next_poll() {
    let srv = MockVolumeServer::new(207);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(207, job_a, PlacementEpoch(1)),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(207, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount_a
        .create(ROOT_INODE, "defer.txt", 0o644, 0, 0)
        .unwrap();

    // 1. File acquire: right after server grants AcquireLease (before mount_a installs entry.lease),
    //    queue a FileRecall and invoke poll_and_handle_recalls(true). It must defer the notice
    //    instead of discarding it or releasing prematurely.
    let mount_a_hook = Arc::clone(&mount_a);
    let srv_hook = Arc::clone(&srv);
    let file_ino = file.inode;
    transport_a.state.lock().unwrap().on_after_acquire_file = Some(Box::new(move |epoch| {
        srv_hook.queue_recall(
            job_a,
            RecallNotice::FileRecall {
                volume_id: 207,
                inode: file_ino,
                epoch,
                reason: RecallReason::ExclusiveConflict,
            },
        );
        let in_flight_out = mount_a_hook.poll_and_handle_recalls(true).unwrap();
        assert!(
            in_flight_out.is_empty(),
            "recall arriving while acquire is in flight must be deferred, got {in_flight_out:?}"
        );
    }));

    let hw = mount_a
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, ex_epoch) = mount_a
        .file_lease(file.inode)
        .expect("acquired lease must still be installed after deferred recall");
    assert!(srv.has_file_lease(file.inode, job_a));

    // Write dirty bytes before the next poll runs.
    mount_a.write(hw, 0, b"deferred-file-payload").unwrap();

    // Next poll_and_handle_recalls(true) handles the deferred notice, publishing dirty data and
    // releasing the lease cleanly; polling then stops.
    let outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert!(matches!(
        outcomes.as_slice(),
        [RecallOutcome::File(FileRecallOutcome::Released { inode, epoch, .. })]
            if *inode == file.inode && *epoch == ex_epoch
    ));
    assert!(mount_a.file_lease(file.inode).is_none());
    assert!(!srv.has_file_lease(file.inode, job_a));

    let hb = mount_b.open(file.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(hb, 0, 64).unwrap(), b"deferred-file-payload");
    mount_b.close(hb).unwrap();
    mount_a.close(hw).unwrap();

    let polls_after_file = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_after_file);

    // 2. Directory acquire: same interleaving for DirRecall.
    let mount_a_dir_hook = Arc::clone(&mount_a);
    let srv_dir_hook = Arc::clone(&srv);
    transport_a.state.lock().unwrap().on_after_acquire_dir = Some(Box::new(move |epoch| {
        srv_dir_hook.queue_recall(
            job_a,
            RecallNotice::DirRecall {
                volume_id: 207,
                dir_inode: ROOT_INODE,
                epoch,
                reason: RecallReason::ExclusiveConflict,
            },
        );
        let in_flight_out = mount_a_dir_hook.poll_and_handle_recalls(true).unwrap();
        assert!(
            in_flight_out.is_empty(),
            "dir recall arriving while acquire is in flight must be deferred, got {in_flight_out:?}"
        );
    }));

    let dir_ep = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    assert_eq!(mount_a.dir_lease(ROOT_INODE), Some(dir_ep));
    mount_a
        .create(ROOT_INODE, "under_deferred_dir.txt", 0o644, 0, 0)
        .unwrap();

    let dir_outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert!(matches!(
        dir_outcomes.as_slice(),
        [RecallOutcome::Dir(DirRecallOutcome::Released { dir_inode, epoch, ops_flushed: 1 })]
            if *dir_inode == ROOT_INODE && *epoch == dir_ep
    ));
    assert!(mount_a.dir_lease(ROOT_INODE).is_none());
    assert!(!srv.has_dir_lease(ROOT_INODE, job_a));
    assert!(mount_b.lookup(ROOT_INODE, "under_deferred_dir.txt").is_ok());

    let polls_after_dir = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_after_dir);
}

#[test]
fn acquire_over_pending_release_retries_release_first() {
    let srv = MockVolumeServer::new(209);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 1);

    let mount = SharedVolumeMount::mount(
        MountConfig::new(209, job, PlacementEpoch(1)),
        Arc::clone(&transport),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount.create(ROOT_INODE, "reacq.txt", 0o644, 0, 0).unwrap();

    // 1. File lease: fail idle release before apply -> pending release recorded for E1.
    let h1 = mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, e1) = mount.file_lease(file.inode).unwrap();
    transport
        .state
        .lock()
        .unwrap()
        .release_file_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    assert_eq!(mount.close(h1), Err(VolumeClientError::Timeout));
    assert!(srv.has_file_lease(file.inode, job));

    // If the retried release fails again, open() must fail with that error and NOT send AcquireLease.
    transport
        .state
        .lock()
        .unwrap()
        .release_file_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    let log_start = srv.rpc_log().len();
    assert_eq!(
        mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::Timeout)
    );
    assert!(
        !srv.rpc_log()[log_start..]
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::AcquireLease { .. })),
        "AcquireLease must not be sent while pending release retry still fails"
    );

    // Once the release succeeds, open() retries ReleaseLease(E1) FIRST, then AcquireLease gets E2 != E1.
    let log_start = srv.rpc_log().len();
    let h2 = mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, e2) = mount.file_lease(file.inode).unwrap();
    assert_ne!(
        e2, e1,
        "new acquire must not reuse pending-release epoch E1"
    );
    let slice = &srv.rpc_log()[log_start..];
    let rel_idx = slice
        .iter()
        .position(|r| {
            matches!(
                r.request,
                VolumeRequest::ReleaseLease { inode, epoch } if inode == file.inode && epoch == e1
            )
        })
        .expect("ReleaseLease(E1) must be retried before AcquireLease");
    let acq_idx = slice
        .iter()
        .position(|r| matches!(r.request, VolumeRequest::AcquireLease { inode, .. } if inode == file.inode))
        .expect("AcquireLease must follow successful pending release retry");
    assert!(rel_idx < acq_idx);
    mount.close(h2).unwrap();

    // 2. Directory lease: same rule for AcquireDirLease over pending ReleaseDirLease.
    let d1 = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    transport
        .state
        .lock()
        .unwrap()
        .release_dir_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    assert_eq!(
        mount.handle_dir_recall(ROOT_INODE, d1),
        Err(VolumeClientError::Timeout)
    );
    assert!(srv.has_dir_lease(ROOT_INODE, job));

    // Failing retry aborts AcquireDirLease without sending it.
    transport
        .state
        .lock()
        .unwrap()
        .release_dir_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    let log_start = srv.rpc_log().len();
    assert_eq!(
        mount.acquire_dir_lease(ROOT_INODE),
        Err(VolumeClientError::Timeout)
    );
    assert!(
        !srv.rpc_log()[log_start..]
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::AcquireDirLease { .. }))
    );

    // Succeeding retry sends ReleaseDirLease(D1) strictly before AcquireDirLease -> D2 != D1.
    let log_start = srv.rpc_log().len();
    let d2 = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    assert_ne!(d2, d1);
    let slice = &srv.rpc_log()[log_start..];
    let rel_idx = slice
        .iter()
        .position(|r| {
            matches!(
                r.request,
                VolumeRequest::ReleaseDirLease { dir_inode, epoch }
                    if dir_inode == ROOT_INODE && epoch == d1
            )
        })
        .expect("ReleaseDirLease(D1) must precede AcquireDirLease");
    let acq_idx = slice
        .iter()
        .position(|r| matches!(r.request, VolumeRequest::AcquireDirLease { dir_inode, .. } if dir_inode == ROOT_INODE))
        .expect("AcquireDirLease must follow pending release retry");
    assert!(rel_idx < acq_idx);
    mount.handle_dir_recall(ROOT_INODE, d2).unwrap();
}

#[test]
fn write_during_recall_in_progress_does_not_resurrect_lease() {
    let srv = MockVolumeServer::new(210);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 1);

    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(210, job, PlacementEpoch(1)),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    let file = mount
        .create(ROOT_INODE, "resurrect.txt", 0o644, 0, 0)
        .unwrap();
    let hw = mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, ex_epoch) = mount.file_lease(file.inode).unwrap();
    mount.write(hw, 0, b"before-recall").unwrap();

    // During recall publish (recalling == true, ReleaseLease not yet sent), a concurrent write
    // must NOT re-acquire the same epoch and clear `recalling`.
    let mount_hook = Arc::clone(&mount);
    let write_result = Arc::new(Mutex::new(None));
    let write_result_hook = Arc::clone(&write_result);
    transport.state.lock().unwrap().on_before_publish = Some(Box::new(move || {
        let res = mount_hook.write(hw, 0, b"during-recall-attempt");
        *write_result_hook.lock().unwrap() = Some(res);
    }));

    let log_start = srv.rpc_log().len();
    let outcome = mount.handle_file_recall(file.inode, ex_epoch).unwrap();
    assert!(matches!(
        outcome,
        FileRecallOutcome::Released { inode, epoch, .. }
            if inode == file.inode && epoch == ex_epoch
    ));

    let res = write_result
        .lock()
        .unwrap()
        .take()
        .expect("on_before_publish hook must have run");
    assert!(
        matches!(res, Err(VolumeClientError::LeasePendingRecall { inode, .. }) if inode == file.inode),
        "write during in-progress recall must be rejected with LeasePendingRecall, got {res:?}"
    );
    assert!(
        !srv.rpc_log()[log_start..]
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::AcquireLease { .. })),
        "write during recall must not issue AcquireLease"
    );
    assert!(mount.file_lease(file.inode).is_none());
    assert!(!srv.has_file_lease(file.inode, job));
    mount.close(hw).unwrap();
}

#[test]
fn concurrent_open_racing_release_lease_from_recall_gets_new_epoch() {
    let srv = MockVolumeServer::new(212);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 1);

    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(212, job, PlacementEpoch(1)),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    let file = mount
        .create(ROOT_INODE, "race_recall.txt", 0o644, 0, 0)
        .unwrap();
    let h1 = mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, e1) = mount.file_lease(file.inode).unwrap();

    // First, the recall's ReleaseLease(E1) times out BeforeApply, finishing the active recall
    // with PendingRelease::File(E1) recorded. Then Stage 1 of poll_and_handle_recalls retries
    // ReleaseLease(E1) while a concurrent open races it at on_before_release_file.
    transport
        .state
        .lock()
        .unwrap()
        .release_file_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    assert_eq!(
        mount.handle_file_recall(file.inode, e1),
        Err(VolumeClientError::Timeout)
    );

    let mount_hook = Arc::clone(&mount);
    let ino = file.inode;
    let hook_out = Arc::new(Mutex::new(None));
    let hook_out_clone = Arc::clone(&hook_out);
    transport.state.lock().unwrap().on_before_release_file = Some(Box::new(move || {
        let h2 = mount_hook.open(ino, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        let lease_after = mount_hook.file_lease(ino);
        *hook_out_clone.lock().unwrap() = Some((h2, lease_after));
    }));

    let log_start = srv.rpc_log().len();
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());

    let (h2, lease_after) = hook_out
        .lock()
        .unwrap()
        .take()
        .expect("on_before_release_file hook must have run");
    let (_, e2) = lease_after.expect("concurrent open must hold a lease");
    assert_ne!(
        e2, e1,
        "concurrent open racing ReleaseLease must flush E1 first and acquire a newer epoch"
    );
    assert!(e2 > e1);

    let slice = &srv.rpc_log()[log_start..];
    let first_rel_idx = slice
        .iter()
        .position(|r| {
            matches!(
                r.request,
                VolumeRequest::ReleaseLease { inode, epoch } if inode == file.inode && epoch == e1
            )
        })
        .expect("ReleaseLease(E1) must reach the service");
    let acq_idx = slice
        .iter()
        .position(|r| matches!(r.request, VolumeRequest::AcquireLease { inode, .. } if inode == file.inode))
        .expect("AcquireLease must follow the confirmed release");
    assert!(
        first_rel_idx < acq_idx,
        "ReleaseLease(E1) must be confirmed before AcquireLease is sent"
    );

    assert_eq!(
        mount.file_lease(file.inode),
        Some((LeaseMode::Exclusive, e2))
    );
    assert_eq!(
        srv.file_lease_epoch(file.inode, job),
        Some(e2),
        "service must still hold the newer epoch E2 after the racing ReleaseLease(E1) finishes"
    );

    mount.close(h1).unwrap();
    mount.close(h2).unwrap();
    assert!(!srv.has_file_lease(file.inode, job));
}

#[test]
fn deferred_recall_notices_deduplicate_on_insert() {
    let srv = MockVolumeServer::new(218);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 1);

    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(218, job, PlacementEpoch(1)),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    let file = mount.create(ROOT_INODE, "dedup.txt", 0o644, 0, 0).unwrap();
    let file_ino = file.inode;

    let mount_hook = Arc::clone(&mount);
    let transport_hook = Arc::clone(&transport);
    transport.state.lock().unwrap().on_after_acquire_file = Some(Box::new(move |epoch| {
        // Push three notices for the same (inode, epoch) while the acquire is in flight.
        {
            let mut st = transport_hook.state.lock().unwrap();
            st.pushed_recalls.push(RecallNotice::FileRecall {
                volume_id: 218,
                inode: file_ino,
                epoch,
                reason: RecallReason::ExclusiveConflict,
            });
            st.pushed_recalls.push(RecallNotice::FileRecall {
                volume_id: 218,
                inode: file_ino,
                epoch,
                reason: RecallReason::ExclusiveConflict,
            });
            st.pushed_recalls.push(RecallNotice::FileRecall {
                volume_id: 218,
                inode: file_ino,
                epoch,
                reason: RecallReason::WriteConflict,
            });
        }
        assert!(
            mount_hook
                .poll_and_handle_recalls(false)
                .unwrap()
                .is_empty()
        );

        // Deliver another duplicate on a second poll while still in flight.
        transport_hook
            .state
            .lock()
            .unwrap()
            .pushed_recalls
            .push(RecallNotice::FileRecall {
                volume_id: 218,
                inode: file_ino,
                epoch,
                reason: RecallReason::ExclusiveConflict,
            });
        assert!(
            mount_hook
                .poll_and_handle_recalls(false)
                .unwrap()
                .is_empty()
        );
    }));

    let hw = mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, epoch) = mount.file_lease(file.inode).unwrap();

    let log_start = srv.rpc_log().len();
    let outcomes = mount.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes.len(),
        1,
        "deferred recall list must deduplicate duplicate notices for the same target and epoch, got {outcomes:?}"
    );
    assert!(matches!(
        outcomes[0],
        RecallOutcome::File(FileRecallOutcome::Released { inode, epoch: ep, .. })
            if inode == file.inode && ep == epoch
    ));
    let release_count = srv.rpc_log()[log_start..]
        .iter()
        .filter(|r| matches!(r.request, VolumeRequest::ReleaseLease { .. }))
        .count();
    assert_eq!(
        release_count, 1,
        "deduplicated deferred recall must send ReleaseLease exactly once"
    );
    mount.close(hw).unwrap();
}

#[test]
fn acquire_and_recall_mutually_exclude_and_never_install_released_epoch() {
    let srv = MockVolumeServer::new(223);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 1);

    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(223, job, PlacementEpoch(1)),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    // --- (a) Untracked file lease recall vs concurrent open(EXCLUSIVE_WRITE) ---
    let f_a = mount
        .create(ROOT_INODE, "untracked_race.txt", 0o644, 0, 0)
        .unwrap();

    // (a1) Recall starts via poll_and_handle_recalls; concurrent open starts after recall began.
    let e_a1 = match mount
        .session()
        .call(VolumeRequest::AcquireLease {
            inode: f_a.inode,
            mode: LeaseMode::Exclusive,
        })
        .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected response: {other:?}"),
    };
    assert!(mount.file_lease(f_a.inode).is_none());
    transport
        .state
        .lock()
        .unwrap()
        .pushed_recalls
        .push(RecallNotice::FileRecall {
            volume_id: 223,
            inode: f_a.inode,
            epoch: e_a1,
            reason: RecallReason::ExclusiveConflict,
        });
    let mount_hook = Arc::clone(&mount);
    let f_a_ino = f_a.inode;
    let a1_res = Arc::new(Mutex::new(None));
    let a1_res_clone = Arc::clone(&a1_res);
    transport.state.lock().unwrap().on_before_release_file = Some(Box::new(move || {
        let res = mount_hook.open(f_a_ino, OpenFlags::EXCLUSIVE_WRITE);
        *a1_res_clone.lock().unwrap() = Some(res);
    }));
    let outcomes = mount.poll_and_handle_recalls(false).unwrap();
    assert!(matches!(
        outcomes.as_slice(),
        [RecallOutcome::File(FileRecallOutcome::Released { inode, epoch, .. })]
            if *inode == f_a.inode && *epoch == e_a1
    ));
    let open_a1 = a1_res.lock().unwrap().take().expect("hook must run");
    assert!(
        matches!(
            open_a1,
            Err(VolumeClientError::LeasePendingRecall { inode, .. }) if inode == f_a.inode
        ),
        "(a1) open during active untracked recall must return LeasePendingRecall, got {open_a1:?}"
    );
    assert_eq!(mount.file_lease(f_a.inode), None);
    assert_eq!(srv.file_lease_epoch(f_a.inode, job), None);

    // (a2) Untracked lease on server: open gets e_a2, recall fires before open installs locally.
    let e_a2 = match mount
        .session()
        .call(VolumeRequest::AcquireLease {
            inode: f_a.inode,
            mode: LeaseMode::Exclusive,
        })
        .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected response: {other:?}"),
    };
    let mount_hook = Arc::clone(&mount);
    let recall_a2_res = Arc::new(Mutex::new(None));
    let recall_a2_clone = Arc::clone(&recall_a2_res);
    transport.state.lock().unwrap().on_after_acquire_file = Some(Box::new(move |ep| {
        assert_eq!(ep, e_a2);
        let res = mount_hook.handle_file_recall(f_a_ino, e_a2);
        *recall_a2_clone.lock().unwrap() = Some(res);
    }));
    let h_a2 = mount.open(f_a.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let r_a2 = recall_a2_res.lock().unwrap().take().expect("hook must run");
    assert!(
        matches!(
            r_a2,
            Err(VolumeClientError::LeasePendingRecall { inode, .. }) if inode == f_a.inode
        ),
        "(a2) recall during in-flight open must not release e_a2 underneath open, got {r_a2:?}"
    );
    assert_eq!(
        mount.file_lease(f_a.inode),
        Some((LeaseMode::Exclusive, e_a2))
    );
    assert_eq!(
        srv.file_lease_epoch(f_a.inode, job),
        Some(e_a2),
        "(a2) local and mock must agree on who holds e_a2"
    );
    mount.close(h_a2).unwrap();
    assert_eq!(srv.file_lease_epoch(f_a.inode, job), None);

    // --- (b) Tracked SharedWrite lease recalled vs concurrent open(SHARED_WRITE) ---
    let f_b = mount
        .create(ROOT_INODE, "shared_race.txt", 0o644, 0, 0)
        .unwrap();
    let h_b1 = mount.open(f_b.inode, OpenFlags::SHARED_WRITE).unwrap();
    let (_, e_b1) = mount.file_lease(f_b.inode).unwrap();
    let f_b_ino = f_b.inode;

    // (b1) Recall active via poll_and_handle_recalls; concurrent open(SHARED_WRITE) starts.
    srv.queue_recall(
        job,
        RecallNotice::FileRecall {
            volume_id: 223,
            inode: f_b.inode,
            epoch: e_b1,
            reason: RecallReason::ExclusiveConflict,
        },
    );
    let mount_hook = Arc::clone(&mount);
    let b1_res = Arc::new(Mutex::new(None));
    let b1_res_clone = Arc::clone(&b1_res);
    transport.state.lock().unwrap().on_before_release_file = Some(Box::new(move || {
        let res = mount_hook.open(f_b_ino, OpenFlags::SHARED_WRITE);
        *b1_res_clone.lock().unwrap() = Some(res);
    }));
    let b1_outcomes = mount.poll_and_handle_recalls(true).unwrap();
    assert!(matches!(
        b1_outcomes.as_slice(),
        [RecallOutcome::File(FileRecallOutcome::Released { inode, epoch, .. })]
            if *inode == f_b.inode && *epoch == e_b1
    ));
    let open_b1 = b1_res.lock().unwrap().take().expect("hook must run");
    assert!(
        matches!(
            open_b1,
            Err(VolumeClientError::LeasePendingRecall { inode, .. }) if inode == f_b.inode
        ),
        "(b1) open(SHARED_WRITE) during active recall must return LeasePendingRecall, got {open_b1:?}"
    );
    assert_eq!(mount.file_lease(f_b.inode), None);
    assert_eq!(srv.file_lease_epoch(f_b.inode, job), None);

    // (b2) Tracked SharedWrite e_b2: second open(SHARED_WRITE) receives e_b2 and pauses before
    // installing; recall fires and must NOT release e_b2 while open is in flight.
    let h_b2 = mount.open(f_b.inode, OpenFlags::SHARED_WRITE).unwrap();
    let (_, e_b2) = mount.file_lease(f_b.inode).unwrap();
    let mount_hook = Arc::clone(&mount);
    let recall_b2_res = Arc::new(Mutex::new(None));
    let recall_b2_clone = Arc::clone(&recall_b2_res);
    transport.state.lock().unwrap().on_after_acquire_file = Some(Box::new(move |ep| {
        assert_eq!(ep, e_b2);
        let res = mount_hook.handle_file_recall(f_b_ino, e_b2);
        *recall_b2_clone.lock().unwrap() = Some(res);
    }));
    let h_b3 = mount.open(f_b.inode, OpenFlags::SHARED_WRITE).unwrap();
    let r_b2 = recall_b2_res.lock().unwrap().take().expect("hook must run");
    assert!(
        matches!(
            r_b2,
            Err(VolumeClientError::LeasePendingRecall { inode, .. }) if inode == f_b.inode
        ),
        "(b2) recall during in-flight SharedWrite open must not release e_b2, got {r_b2:?}"
    );
    assert_eq!(
        mount.file_lease(f_b.inode),
        Some((LeaseMode::SharedWrite, e_b2))
    );
    assert_eq!(
        srv.file_lease_epoch(f_b.inode, job),
        Some(e_b2),
        "(b2) local and mock must agree on e_b2"
    );
    mount.close(h_b1).unwrap();
    mount.close(h_b2).unwrap();
    mount.close(h_b3).unwrap();
    assert_eq!(srv.file_lease_epoch(f_b.inode, job), None);

    // --- (c) Directory recall vs concurrent acquire_dir_lease ---
    let sub_c = mount.mkdir(ROOT_INODE, "sub_c", 0o755, 0, 0).unwrap();
    let d_c1 = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    mount
        .create(ROOT_INODE, "dir_race_file.txt", 0o644, 0, 0)
        .unwrap();
    srv.queue_recall(
        job,
        RecallNotice::DirRecall {
            volume_id: 223,
            dir_inode: ROOT_INODE,
            epoch: d_c1,
            reason: RecallReason::DirMutation,
        },
    );

    // (c1) During PublishDirBatch (still tracked locally!) AND before ReleaseDirLease,
    // concurrent acquire_dir_lease on root or another dir must return DirLeasePendingRecall.
    let mount_hook1 = Arc::clone(&mount);
    let c1_batch_res = Arc::new(Mutex::new(None));
    let c1_batch_clone = Arc::clone(&c1_batch_res);
    transport.state.lock().unwrap().on_before_publish_dir_batch = Some(Box::new(move || {
        let res = mount_hook1.acquire_dir_lease(ROOT_INODE);
        *c1_batch_clone.lock().unwrap() = Some(res);
    }));
    let mount_hook2 = Arc::clone(&mount);
    let sub_c_ino = sub_c.inode;
    let c1_rel_res = Arc::new(Mutex::new(None));
    let c1_rel_clone = Arc::clone(&c1_rel_res);
    transport.state.lock().unwrap().on_before_release_dir = Some(Box::new(move || {
        let res = mount_hook2.acquire_dir_lease(sub_c_ino);
        *c1_rel_clone.lock().unwrap() = Some(res);
    }));
    let c1_outcomes = mount.poll_and_handle_recalls(true).unwrap();
    assert!(matches!(
        c1_outcomes.as_slice(),
        [RecallOutcome::Dir(DirRecallOutcome::Released { dir_inode, epoch, ops_flushed: 1 })]
            if *dir_inode == ROOT_INODE && *epoch == d_c1
    ));
    let acq_c1_batch = c1_batch_res
        .lock()
        .unwrap()
        .take()
        .expect("on_before_publish_dir_batch hook must run");
    assert!(
        matches!(
            acq_c1_batch,
            Err(VolumeClientError::DirLeasePendingRecall { dir_inode, .. })
                if dir_inode == ROOT_INODE
        ),
        "(c1) acquire_dir_lease during PublishDirBatch of active recall must return DirLeasePendingRecall, got {acq_c1_batch:?}"
    );
    let acq_c1_rel = c1_rel_res
        .lock()
        .unwrap()
        .take()
        .expect("on_before_release_dir hook must run");
    assert!(
        matches!(
            acq_c1_rel,
            Err(VolumeClientError::DirLeasePendingRecall { dir_inode, .. })
                if dir_inode == sub_c.inode
        ),
        "(c1) acquire_dir_lease(sub) during ReleaseDirLease of active recall must return DirLeasePendingRecall, got {acq_c1_rel:?}"
    );
    assert_eq!(mount.dir_lease(ROOT_INODE), None);
    assert_eq!(srv.dir_lease_epoch(ROOT_INODE, job), None);
    assert_eq!(mount.dir_lease(sub_c.inode), None);
    assert_eq!(srv.dir_lease_epoch(sub_c.inode, job), None);

    // (c2) Untracked dir lease on server: acquire_dir_lease receives d_c2 and pauses before
    // installing; recall fires and must NOT release d_c2 underneath acquire_dir_lease.
    let d_c2 = match mount
        .session()
        .call(VolumeRequest::AcquireDirLease {
            dir_inode: ROOT_INODE,
            reserved_ino_count: 16,
        })
        .unwrap()
    {
        VolumeResponse::DirLeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected response: {other:?}"),
    };
    let mount_hook = Arc::clone(&mount);
    let recall_c2_res = Arc::new(Mutex::new(None));
    let recall_c2_clone = Arc::clone(&recall_c2_res);
    transport.state.lock().unwrap().on_after_acquire_dir = Some(Box::new(move |ep| {
        assert_eq!(ep, d_c2);
        let res = mount_hook.handle_dir_recall(ROOT_INODE, d_c2);
        *recall_c2_clone.lock().unwrap() = Some(res);
    }));
    let got_d_c2 = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    assert_eq!(got_d_c2, d_c2);
    let r_c2 = recall_c2_res.lock().unwrap().take().expect("hook must run");
    assert!(
        matches!(
            r_c2,
            Err(VolumeClientError::DirLeasePendingRecall { dir_inode, .. })
                if dir_inode == ROOT_INODE
        ),
        "(c2) dir recall during in-flight acquire_dir_lease must not release d_c2, got {r_c2:?}"
    );
    assert_eq!(mount.dir_lease(ROOT_INODE), Some(d_c2));
    assert_eq!(
        srv.dir_lease_epoch(ROOT_INODE, job),
        Some(d_c2),
        "(c2) local and mock must agree on d_c2"
    );
    mount.handle_dir_recall(ROOT_INODE, d_c2).unwrap();
}

#[test]
fn direct_recall_handler_during_in_flight_acquire_returns_pending_recall_and_preserves_lease() {
    let srv = MockVolumeServer::new(224);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 1);

    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(224, job, PlacementEpoch(1)),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    // 1. Direct handle_file_recall while open() is in flight.
    let file = mount
        .create(ROOT_INODE, "direct_file.txt", 0o644, 0, 0)
        .unwrap();
    let file_ino = file.inode;
    let mount_hook = Arc::clone(&mount);
    let file_recall_res = Arc::new(Mutex::new(None));
    let file_recall_clone = Arc::clone(&file_recall_res);
    let log_before_file = srv.rpc_log().len();
    transport.state.lock().unwrap().on_after_acquire_file = Some(Box::new(move |ep| {
        let res = mount_hook.handle_file_recall(file_ino, ep);
        *file_recall_clone.lock().unwrap() = Some(res);
    }));

    let h = mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, ex_epoch) = mount.file_lease(file.inode).unwrap();
    let direct_file = file_recall_res
        .lock()
        .unwrap()
        .take()
        .expect("on_after_acquire_file hook must run");
    assert_eq!(
        direct_file,
        Err(VolumeClientError::LeasePendingRecall {
            inode: file.inode,
            holder_job_id: job,
        })
    );
    assert!(
        !srv.rpc_log()[log_before_file..]
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::ReleaseLease { .. })),
        "direct handle_file_recall during in-flight acquire must not send ReleaseLease"
    );
    assert_eq!(
        mount.file_lease(file.inode),
        Some((LeaseMode::Exclusive, ex_epoch))
    );
    assert_eq!(srv.file_lease_epoch(file.inode, job), Some(ex_epoch));
    mount.close(h).unwrap();

    // 2. Direct handle_dir_recall while acquire_dir_lease() is in flight (including nested dir).
    let sub = mount.mkdir(ROOT_INODE, "direct_sub", 0o755, 0, 0).unwrap();
    let mount_hook = Arc::clone(&mount);
    let dir_recall_same = Arc::new(Mutex::new(None));
    let dir_recall_same_clone = Arc::clone(&dir_recall_same);
    let dir_recall_root = Arc::new(Mutex::new(None));
    let dir_recall_root_clone = Arc::clone(&dir_recall_root);
    let sub_ino = sub.inode;
    let log_before_dir = srv.rpc_log().len();
    transport.state.lock().unwrap().on_after_acquire_dir = Some(Box::new(move |ep| {
        *dir_recall_same_clone.lock().unwrap() = Some(mount_hook.handle_dir_recall(sub_ino, ep));
        *dir_recall_root_clone.lock().unwrap() = Some(mount_hook.handle_dir_recall(ROOT_INODE, ep));
    }));

    let dir_ep = mount.acquire_dir_lease(sub.inode).unwrap();
    assert_eq!(
        dir_recall_same.lock().unwrap().take().unwrap(),
        Err(VolumeClientError::DirLeasePendingRecall {
            dir_inode: sub.inode,
            holder_job_id: job,
        })
    );
    assert_eq!(
        dir_recall_root.lock().unwrap().take().unwrap(),
        Err(VolumeClientError::DirLeasePendingRecall {
            dir_inode: ROOT_INODE,
            holder_job_id: job,
        })
    );
    assert!(
        !srv.rpc_log()[log_before_dir..]
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::ReleaseDirLease { .. })),
        "direct handle_dir_recall during in-flight acquire must not send ReleaseDirLease"
    );
    assert_eq!(mount.dir_lease(sub.inode), Some(dir_ep));
    assert_eq!(srv.dir_lease_epoch(sub.inode, job), Some(dir_ep));
    mount.handle_dir_recall(sub.inode, dir_ep).unwrap();

    // 3. Deferring a notice via process_recall_notices while an acquire is in flight must NOT
    //    count as a failed attempt toward recall_retry_limit.
    let srv_def = MockVolumeServer::new(225);
    let transport_def = FaultHookTransport::new(Arc::clone(&srv_def));
    let mount_def = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(225, job, PlacementEpoch(1)).with_recall_retry_limit(2),
            Arc::clone(&transport_def),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let f_def = mount_def
        .create(ROOT_INODE, "defer_no_count.txt", 0o644, 0, 0)
        .unwrap();
    let f_def_ino = f_def.inode;
    let mount_def_hook = Arc::clone(&mount_def);
    let transport_def_hook = Arc::clone(&transport_def);
    transport_def.state.lock().unwrap().on_after_acquire_file = Some(Box::new(move |ep| {
        transport_def_hook
            .state
            .lock()
            .unwrap()
            .pushed_recalls
            .push(RecallNotice::FileRecall {
                volume_id: 225,
                inode: f_def_ino,
                epoch: ep,
                reason: RecallReason::ExclusiveConflict,
            });
        // Defer the same notice 4 times (> recall_retry_limit == 2) while acquire is in flight.
        for _ in 0..4 {
            assert!(
                mount_def_hook
                    .poll_and_handle_recalls(false)
                    .unwrap()
                    .is_empty()
            );
        }
    }));
    let h_def = mount_def
        .open(f_def.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, ep_def) = mount_def.file_lease(f_def.inode).unwrap();
    mount_def.write(h_def, 0, b"deferred-not-failed").unwrap();

    let def_outcomes = mount_def.poll_and_handle_recalls(true).unwrap();
    assert!(matches!(
        def_outcomes.as_slice(),
        [RecallOutcome::File(FileRecallOutcome::Released { inode, epoch, .. })]
            if *inode == f_def.inode && *epoch == ep_def
    ));
    assert!(mount_def.file_lease(f_def.inode).is_none());
    assert!(!srv_def.has_file_lease(f_def.inode, job));
    mount_def.close(h_def).unwrap();
}

#[test]
fn multithreaded_lease_recall_and_fault_invariants() {
    const SEEDS: [u64; 8] = [
        0x1570_0001,
        0x1570_0002,
        0x243F_6A88_85A3_08D3,
        0x1319_8A2E_0370_7344,
        0xA409_3822_299F_31D0,
        0x082E_FA98_EC4E_6C89,
        0x4528_21E6_38D0_1377,
        0xBE54_66CF_34E9_0C6C,
    ];
    for (idx, &seed) in SEEDS.iter().enumerate() {
        run_multithreaded_invariant_seed(idx, seed);
    }
}

#[test]
fn acquire_file_lease_lost_reply_after_apply_keeps_polling_and_releases_orphan() {
    let srv = MockVolumeServer::new(320);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(320, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(320, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount_a
        .create(ROOT_INODE, "orphan.bin", 0o644, 0, 0)
        .unwrap();

    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_file_faults
        .push_back((FaultMode::AfterApply, VolumeClientError::Timeout));

    assert_eq!(
        mount_a.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::Timeout)
    );
    assert_eq!(mount_a.file_lease(file.inode), None);
    assert!(mount_a.session().held_leases().is_empty());
    assert!(mount_a.may_hold_any_lease());
    assert_eq!(mount_a.debug_possible_orphan_count(), 1);
    assert!(srv.has_file_lease(file.inode, job_a));
    let orphan_epoch = srv.file_lease_epoch(file.inode, job_a).unwrap();

    // Contender triggers recall of the orphaned lease.
    assert!(matches!(
        mount_b.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == file.inode && holder_job_id == job_a
    ));

    // ONE poll_and_handle_recalls(true) fetches the notice and releases the orphan.
    let outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes,
        vec![RecallOutcome::File(FileRecallOutcome::Released {
            inode: file.inode,
            epoch: orphan_epoch,
            chunks_published: 0,
            bytes_published: 0,
            progress_reports_sent: 0,
            locks_handed_over: 0,
            shared_mmap_revoked: false,
        })]
    );
    assert!(!srv.has_file_lease(file.inode, job_a));

    // Contender's acquire now succeeds.
    let h_b = mount_b
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_b.close(h_b).unwrap();

    // Orphan set is empty and next poll on mount_a sends no PollRecalls.
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());
    let polls_before = srv.count_poll_recalls_for_job(job_a);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(srv.count_poll_recalls_for_job(job_a), polls_before);
}

#[test]
fn upgrade_file_lease_lost_reply_recall_drops_superseded_epoch_and_preserves_strict_dirty() {
    let srv = MockVolumeServer::new(322);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(322, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(322, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let shared_flags = OpenFlags {
        read: true,
        write: true,
        truncate: false,
        append: false,
        requested_lease: Some(LeaseMode::SharedWrite),
    };

    // Case 1: contender modifies the extent after recall -> fsync fails closed with ExtentVersionConflict.
    let f_conflict = mount_a
        .create(ROOT_INODE, "upg_conflict.bin", 0o644, 0, 0)
        .unwrap();
    let h_a1 = mount_a.open(f_conflict.inode, shared_flags).unwrap();
    let (mode_e1, epoch_e1) = mount_a.file_lease(f_conflict.inode).unwrap();
    assert_eq!(mode_e1, LeaseMode::SharedWrite);
    mount_a.write(h_a1, 0, b"mount-a-dirty").unwrap();

    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_file_faults
        .push_back((FaultMode::AfterApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.open(f_conflict.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::Timeout)
    );
    assert_eq!(
        mount_a.file_lease(f_conflict.inode),
        Some((LeaseMode::SharedWrite, epoch_e1))
    );
    assert_eq!(mount_a.debug_possible_orphan_count(), 1);
    assert!(mount_a.may_hold_any_lease());
    let upgraded_e1 = srv.file_lease_epoch(f_conflict.inode, job_a).unwrap();
    assert!(upgraded_e1 > epoch_e1);

    assert!(matches!(
        mount_b.open(f_conflict.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == f_conflict.inode && holder_job_id == job_a
    ));

    let outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes,
        vec![RecallOutcome::File(FileRecallOutcome::Released {
            inode: f_conflict.inode,
            epoch: upgraded_e1,
            chunks_published: 0,
            bytes_published: 0,
            progress_reports_sent: 0,
            locks_handed_over: 0,
            shared_mmap_revoked: false,
        })]
    );
    assert!(!srv.has_file_lease(f_conflict.inode, job_a));
    assert_eq!(mount_a.file_lease(f_conflict.inode), None);
    assert!(mount_a.is_lease_revoked(f_conflict.inode));
    assert_eq!(mount_a.dirty_bytes(f_conflict.inode), 13);
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());

    // Mount B writes at offset 0 (advancing version 0 -> 1).
    let h_b1 = mount_b
        .open(f_conflict.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_b.write(h_b1, 0, b"mount-b-wins!").unwrap();
    mount_b.close(h_b1).unwrap();

    // Mount A's fsync MUST fail closed with ExtentVersionConflict (strict version check).
    assert_eq!(
        mount_a.fsync(h_a1),
        Err(VolumeClientError::ExtentVersionConflict {
            inode: f_conflict.inode,
            file_offset: 0,
            expected: 0,
            actual: 1,
        })
    );
    assert_eq!(mount_a.dirty_bytes(f_conflict.inode), 13);

    // Case 2: contender does NOT modify the extent -> fsync republishes cleanly under a new lease.
    let f_clean = mount_a
        .create(ROOT_INODE, "upg_clean.bin", 0o644, 0, 0)
        .unwrap();
    let h_a2 = mount_a.open(f_clean.inode, shared_flags).unwrap();
    let (_, epoch_e2) = mount_a.file_lease(f_clean.inode).unwrap();
    mount_a.write(h_a2, 0, b"republish-me").unwrap();

    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_file_faults
        .push_back((FaultMode::AfterApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.open(f_clean.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::Timeout)
    );
    assert_eq!(mount_a.debug_possible_orphan_count(), 1);
    assert!(mount_a.may_hold_any_lease());
    let upgraded_e2 = srv.file_lease_epoch(f_clean.inode, job_a).unwrap();
    assert!(upgraded_e2 > epoch_e2);

    assert!(matches!(
        mount_b.open(f_clean.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == f_clean.inode && holder_job_id == job_a
    ));
    let outcomes2 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes2,
        vec![RecallOutcome::File(FileRecallOutcome::Released {
            inode: f_clean.inode,
            epoch: upgraded_e2,
            chunks_published: 0,
            bytes_published: 0,
            progress_reports_sent: 0,
            locks_handed_over: 0,
            shared_mmap_revoked: false,
        })]
    );
    assert_eq!(mount_a.file_lease(f_clean.inode), None);
    assert_eq!(mount_a.dirty_bytes(f_clean.inode), 12);
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());

    let h_b2 = mount_b
        .open(f_clean.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_b.close(h_b2).unwrap();

    mount_a.fsync(h_a2).unwrap();
    assert_eq!(mount_a.dirty_bytes(f_clean.inode), 0);
    mount_a.close(h_a2).unwrap();

    let h_b2_ro = mount_b.open(f_clean.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(h_b2_ro, 0, 64).unwrap(), b"republish-me");
    mount_b.close(h_b2_ro).unwrap();

    // Case 3: upgrade reply lost, then local close sends ReleaseLease(E) -> StaleLeaseEpoch;
    // mount MUST keep polling until the newer epoch E+1 is recalled and released.
    let f_stale = mount_a
        .create(ROOT_INODE, "upg_stale.bin", 0o644, 0, 0)
        .unwrap();
    let h_a3 = mount_a.open(f_stale.inode, shared_flags).unwrap();
    let (_, epoch_e3) = mount_a.file_lease(f_stale.inode).unwrap();

    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_file_faults
        .push_back((FaultMode::AfterApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.open(f_stale.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::Timeout)
    );
    let upgraded_e3 = srv.file_lease_epoch(f_stale.inode, job_a).unwrap();
    assert!(upgraded_e3 > epoch_e3);

    // Close releases local epoch E -> StaleLeaseEpoch from server (which holds E+1).
    mount_a.close(h_a3).unwrap();
    assert_eq!(mount_a.file_lease(f_stale.inode), None);
    assert!(mount_a.session().held_leases().is_empty());
    assert_eq!(mount_a.debug_possible_orphan_count(), 1);
    assert!(mount_a.may_hold_any_lease());
    assert_eq!(
        srv.file_lease_epoch(f_stale.inode, job_a),
        Some(upgraded_e3)
    );

    assert!(matches!(
        mount_b.open(f_stale.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == f_stale.inode && holder_job_id == job_a
    ));
    let outcomes3 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes3,
        vec![RecallOutcome::File(FileRecallOutcome::Released {
            inode: f_stale.inode,
            epoch: upgraded_e3,
            chunks_published: 0,
            bytes_published: 0,
            progress_reports_sent: 0,
            locks_handed_over: 0,
            shared_mmap_revoked: false,
        })]
    );
    assert!(!srv.has_file_lease(f_stale.inode, job_a));
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());

    let polls_before = srv.count_poll_recalls_for_job(job_a);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(srv.count_poll_recalls_for_job(job_a), polls_before);
}

#[test]
fn refused_acquires_do_not_record_possible_orphan_and_keep_skipping_poll() {
    let srv = MockVolumeServer::new(323);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(323, job_a, PlacementEpoch(1)),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(323, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let f1 = mount_b
        .create(ROOT_INODE, "held_by_b.bin", 0o644, 0, 0)
        .unwrap();
    let d1 = mount_b
        .mkdir(ROOT_INODE, "held_dir_b", 0o755, 0, 0)
        .unwrap();
    let h_b = mount_b.open(f1.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount_b.acquire_dir_lease(d1.inode).unwrap();

    // Pending-recall refusals from the service do not put targets in possible_orphans.
    assert!(matches!(
        mount_a.open(f1.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { .. })
    ));
    assert!(matches!(
        mount_a.acquire_dir_lease(d1.inode),
        Err(VolumeClientError::DirLeasePendingRecall { .. })
    ));
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());
    let polls_before = srv.count_poll_recalls_for_job(job_a);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(srv.count_poll_recalls_for_job(job_a), polls_before);

    // PermissionDenied refusals do not put targets in possible_orphans.
    {
        let mut st = transport_a.state.lock().unwrap();
        st.acquire_file_faults.push_back((
            FaultMode::BeforeApply,
            VolumeClientError::PermissionDenied("denied".into()),
        ));
        st.acquire_dir_faults.push_back((
            FaultMode::BeforeApply,
            VolumeClientError::PermissionDenied("denied".into()),
        ));
    }
    assert!(matches!(
        mount_a.open(f1.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::PermissionDenied(_))
    ));
    assert!(matches!(
        mount_a.acquire_dir_lease(d1.inode),
        Err(VolumeClientError::PermissionDenied(_))
    ));
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());
    let polls_before = srv.count_poll_recalls_for_job(job_a);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(srv.count_poll_recalls_for_job(job_a), polls_before);

    mount_b.close(h_b).unwrap();

    // Local guard refusal (ActiveRecallGuard blocking InFlightAcquireGuard before anything is sent).
    let f2 = mount_a
        .create(ROOT_INODE, "local_guard.bin", 0o644, 0, 0)
        .unwrap();
    let h_a2 = mount_a.open(f2.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount_a.write(h_a2, 0, b"dirty").unwrap();
    let (_, ep2) = mount_a.file_lease(f2.inode).unwrap();

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    transport_a.state.lock().unwrap().on_before_publish = Some(Box::new(move || {
        entered_tx.send(()).unwrap();
        resume_rx.recv().unwrap();
    }));

    let m_a_recall = Arc::clone(&mount_a);
    let recall_t = thread::spawn(move || m_a_recall.handle_file_recall(f2.inode, ep2));
    entered_rx.recv().unwrap();

    // Refused locally by InFlightAcquireGuard before any RPC is sent.
    assert!(matches!(
        mount_a.open(f2.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == f2.inode && holder_job_id == job_a
    ));

    resume_tx.send(()).unwrap();
    assert!(matches!(
        recall_t.join().unwrap(),
        Ok(FileRecallOutcome::Released { .. })
    ));
    mount_a.close(h_a2).unwrap();

    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());
    let polls_before = srv.count_poll_recalls_for_job(job_a);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(srv.count_poll_recalls_for_job(job_a), polls_before);
}

#[test]
fn later_successful_acquire_clears_possible_orphan() {
    let srv = MockVolumeServer::new(324);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(324, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount_a
        .create(ROOT_INODE, "clear_file.bin", 0o644, 0, 0)
        .unwrap();
    let dir = mount_a.mkdir(ROOT_INODE, "clear_dir", 0o755, 0, 0).unwrap();

    // File: Timeout before apply records possible_orphan -> polls until cleared by later acquire.
    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_file_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::Timeout)
    );
    assert_eq!(mount_a.debug_possible_orphan_count(), 1);
    assert!(mount_a.may_hold_any_lease());
    let polls_before = srv.count_poll_recalls_for_job(job_a);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(srv.count_poll_recalls_for_job(job_a), polls_before + 1);

    // Later successful acquire clears the entry; closing releases the lease and stops polling.
    let h = mount_a
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    mount_a.close(h).unwrap();
    assert!(!mount_a.may_hold_any_lease());
    let polls_before = srv.count_poll_recalls_for_job(job_a);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(srv.count_poll_recalls_for_job(job_a), polls_before);

    // Dir: Timeout before apply records possible_orphan -> later successful acquire clears it.
    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_dir_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.acquire_dir_lease(dir.inode),
        Err(VolumeClientError::Timeout)
    );
    assert_eq!(mount_a.debug_possible_orphan_count(), 1);
    assert!(mount_a.may_hold_any_lease());
    let polls_before = srv.count_poll_recalls_for_job(job_a);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(srv.count_poll_recalls_for_job(job_a), polls_before + 1);

    let dir_ep = mount_a.acquire_dir_lease(dir.inode).unwrap();
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(matches!(
        mount_a.handle_dir_recall(dir.inode, dir_ep),
        Ok(DirRecallOutcome::Released { .. })
    ));
    assert!(!mount_a.may_hold_any_lease());
    let polls_before = srv.count_poll_recalls_for_job(job_a);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(srv.count_poll_recalls_for_job(job_a), polls_before);
}

#[test]
fn stale_queued_recall_after_uncertain_acquire_keeps_possible_orphan_and_releases_newer_epoch() {
    let srv = MockVolumeServer::new(325);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(325, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(325, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Directory lease sequence (deterministic reproduction of seed 0x13198a2e03707344):
    // 1. Mount A holds D1; Mount B contends, queueing DirRecall(dir, D1).
    let dir = mount_a.mkdir(ROOT_INODE, "stale_dir", 0o755, 0, 0).unwrap();
    let d1 = mount_a.acquire_dir_lease(dir.inode).unwrap();
    assert!(matches!(
        mount_b.lookup(dir.inode, "probe"),
        Err(VolumeClientError::DirLeasePendingRecall { dir_inode, holder_job_id })
            if dir_inode == dir.inode && holder_job_id == job_a
    ));

    // 2. Before polling the queued notice, Mount A releases D1 directly (local lease is None),
    //    leaving the stale DirRecall(dir, D1) sitting in the server's recall queue.
    assert!(matches!(
        mount_a.handle_dir_recall(dir.inode, d1),
        Ok(DirRecallOutcome::Released { dir_inode, epoch, .. })
            if dir_inode == dir.inode && epoch == d1
    ));
    assert_eq!(mount_a.dir_lease(dir.inode), None);

    // 3. Uncertain acquire grants D2 > D1 at the server and loses the reply.
    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_dir_faults
        .push_back((FaultMode::AfterApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.acquire_dir_lease(dir.inode),
        Err(VolumeClientError::Timeout)
    );
    let d2 = srv.dir_lease_epoch(dir.inode, job_a).unwrap();
    assert!(d2 > d1);
    assert_eq!(mount_a.debug_possible_orphan_count(), 1);
    assert!(mount_a.may_hold_any_lease());

    // 4. Poll answers the stale queued notice DirRecall(dir, D1) -> StaleLeaseEpoch.
    //    The possible_orphan entry MUST stay and mount_a MUST keep polling.
    let outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes,
        vec![RecallOutcome::Dir(DirRecallOutcome::AlreadyReleased {
            dir_inode: dir.inode,
            epoch: d1,
        })]
    );
    assert_eq!(srv.dir_lease_epoch(dir.inode, job_a), Some(d2));
    assert_eq!(
        mount_a.debug_possible_orphan_count(),
        1,
        "stale-epoch release for old dir notice D1 must not clear possible_orphan for live D2"
    );
    assert!(
        mount_a.may_hold_any_lease(),
        "mount_a must keep polling while D2 is still held at the service"
    );

    // 5. Mount B contends -> service queues DirRecall(dir, D2); next poll releases D2 with Unit.
    assert!(matches!(
        mount_b.lookup(dir.inode, "probe"),
        Err(VolumeClientError::DirLeasePendingRecall { dir_inode, holder_job_id })
            if dir_inode == dir.inode && holder_job_id == job_a
    ));
    let outcomes2 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes2,
        vec![RecallOutcome::Dir(DirRecallOutcome::Released {
            dir_inode: dir.inode,
            epoch: d2,
            ops_flushed: 0,
        })]
    );
    assert!(!srv.has_dir_lease(dir.inode, job_a));
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());
    assert!(mount_b.acquire_dir_lease(dir.inode).is_ok());

    // File lease sequence (same pattern):
    let file = mount_a
        .create(ROOT_INODE, "stale_file.bin", 0o644, 0, 0)
        .unwrap();
    let h_a = mount_a
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, e1) = mount_a.file_lease(file.inode).unwrap();
    assert!(matches!(
        mount_b.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == file.inode && holder_job_id == job_a
    ));
    mount_a.close(h_a).unwrap();
    assert_eq!(mount_a.file_lease(file.inode), None);

    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_file_faults
        .push_back((FaultMode::AfterApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::Timeout)
    );
    let e2 = srv.file_lease_epoch(file.inode, job_a).unwrap();
    assert!(e2 > e1);

    let file_outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        file_outcomes,
        vec![RecallOutcome::File(FileRecallOutcome::AlreadyReleased {
            inode: file.inode,
            epoch: e1,
        })]
    );
    assert_eq!(srv.file_lease_epoch(file.inode, job_a), Some(e2));
    assert_eq!(
        mount_a.debug_possible_orphan_count(),
        1,
        "stale-epoch release for old file notice E1 must not clear possible_orphan for live E2"
    );
    assert!(mount_a.may_hold_any_lease());

    assert!(matches!(
        mount_b.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == file.inode && holder_job_id == job_a
    ));
    let file_outcomes2 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        file_outcomes2,
        vec![RecallOutcome::File(FileRecallOutcome::Released {
            inode: file.inode,
            epoch: e2,
            chunks_published: 0,
            bytes_published: 0,
            progress_reports_sent: 0,
            locks_handed_over: 0,
            shared_mmap_revoked: false,
        })]
    );
    assert!(!srv.has_file_lease(file.inode, job_a));
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());
    let h_b = mount_b
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_b.close(h_b).unwrap();
}

#[test]
fn two_consecutive_uncertain_acquires_stale_middle_recall_keeps_possible_orphan_for_latest_epoch() {
    let srv = MockVolumeServer::new(326);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(326, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(326, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let shared_flags = OpenFlags {
        read: true,
        write: true,
        truncate: false,
        append: false,
        requested_lease: Some(LeaseMode::SharedWrite),
    };

    let file = mount_a
        .create(ROOT_INODE, "double_uncertain.bin", 0o644, 0, 0)
        .unwrap();
    let h_a = mount_a.open(file.inode, shared_flags).unwrap();
    let (_, e1) = mount_a.file_lease(file.inode).unwrap();

    // Acquire 1 (Exclusive): applies E2 > E1 at service, reply lost.
    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_file_faults
        .push_back((FaultMode::AfterApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::Timeout)
    );
    let e2 = srv.file_lease_epoch(file.inode, job_a).unwrap();
    assert!(e2 > e1);

    // Contender queues FileRecall(file, E2).
    assert!(matches!(
        mount_b.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == file.inode && holder_job_id == job_a
    ));

    // Before Mount A polls FileRecall(E2), Acquire 2 (SharedWrite) applies E3 > E2, reply lost.
    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_file_faults
        .push_back((FaultMode::AfterApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.open(file.inode, shared_flags),
        Err(VolumeClientError::Timeout)
    );
    let e3 = srv.file_lease_epoch(file.inode, job_a).unwrap();
    assert!(e3 > e2);

    // Mount A polls FileRecall(file, E2) -> sends ReleaseLease(E2) -> StaleLeaseEpoch (service holds E3).
    // Local E1 is dropped because E1 <= E2, so only possible_orphans keeps mount_a polling!
    let outcomes1 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes1,
        vec![RecallOutcome::File(FileRecallOutcome::AlreadyReleased {
            inode: file.inode,
            epoch: e2,
        })]
    );
    assert_eq!(mount_a.file_lease(file.inode), None);
    assert!(mount_a.session().held_leases().is_empty());
    assert_eq!(srv.file_lease_epoch(file.inode, job_a), Some(e3));
    assert_eq!(
        mount_a.debug_possible_orphan_count(),
        1,
        "stale-epoch answer for middle epoch E2 must not clear possible_orphan for live E3"
    );
    assert!(
        mount_a.may_hold_any_lease(),
        "mount_a must keep polling until live epoch E3 is recalled and released"
    );

    // Contender triggers FileRecall(file, E3); Mount A polls and releases E3 cleanly.
    assert!(matches!(
        mount_b.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == file.inode && holder_job_id == job_a
    ));
    let outcomes2 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes2,
        vec![RecallOutcome::File(FileRecallOutcome::Released {
            inode: file.inode,
            epoch: e3,
            chunks_published: 0,
            bytes_published: 0,
            progress_reports_sent: 0,
            locks_handed_over: 0,
            shared_mmap_revoked: false,
        })]
    );
    assert!(!srv.has_file_lease(file.inode, job_a));
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());

    let h_b = mount_b
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_b.close(h_b).unwrap();
    mount_a.close(h_a).unwrap();
}

#[test]
fn acquire_disconnected_after_apply_then_replayed_pending_recall_or_refusal_records_possible_orphan()
 {
    let srv = MockVolumeServer::new(327);
    // Model a reopen where the original seq is no longer in the service's dedup table
    // (evicted past `max_session_dedup_entries`), so the replay executes anew and may
    // receive `*PendingRecall` or a refusal even though attempt 0 already granted the lease.
    srv.set_max_session_dedup_entries(0);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(327, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(327, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Case 1a: File AcquireLease attempt 0 applies + Disconnected; attempt 1 returns LeasePendingRecall.
    let f1 = mount_a
        .create(ROOT_INODE, "disc_f1.bin", 0o644, 0, 0)
        .unwrap();
    {
        let mut st = transport_a.state.lock().unwrap();
        st.acquire_file_faults.push_back((
            FaultMode::AfterApply,
            VolumeClientError::Disconnected("lost after apply".into()),
        ));
        st.acquire_file_override_responses
            .push_back(VolumeResponse::LeasePendingRecall {
                holder_job_id: job_b,
            });
    }
    assert!(matches!(
        mount_a.open(f1.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == f1.inode && holder_job_id == job_b
    ));
    let e1 = srv.file_lease_epoch(f1.inode, job_a).unwrap();
    assert!(mount_a.session().pending_unacked_seqs().is_empty());
    assert_eq!(
        mount_a.debug_possible_orphan_count(),
        1,
        "replayed AcquireLease getting LeasePendingRecall after disconnect must record possible_orphan"
    );
    assert!(mount_a.may_hold_any_lease());

    assert!(matches!(
        mount_b.open(f1.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == f1.inode && holder_job_id == job_a
    ));
    let out1 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        out1,
        vec![RecallOutcome::File(FileRecallOutcome::Released {
            inode: f1.inode,
            epoch: e1,
            chunks_published: 0,
            bytes_published: 0,
            progress_reports_sent: 0,
            locks_handed_over: 0,
            shared_mmap_revoked: false,
        })]
    );
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());
    let hb1 = mount_b.open(f1.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount_b.close(hb1).unwrap();

    // Case 1b: File AcquireLease attempt 0 applies + Disconnected; attempt 1 returns QuiesceInProgress refusal.
    let f2 = mount_a
        .create(ROOT_INODE, "disc_f2.bin", 0o644, 0, 0)
        .unwrap();
    {
        let mut st = transport_a.state.lock().unwrap();
        st.acquire_file_faults.push_back((
            FaultMode::AfterApply,
            VolumeClientError::Disconnected("lost after apply".into()),
        ));
        st.acquire_file_faults.push_back((
            FaultMode::BeforeApply,
            VolumeClientError::Remote {
                code: wire_code::QUIESCE_IN_PROGRESS,
                message: "quiescing".into(),
            },
        ));
    }
    assert!(matches!(
        mount_a.open(f2.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::Remote { code, .. }) if code == wire_code::QUIESCE_IN_PROGRESS
    ));
    let e2 = srv.file_lease_epoch(f2.inode, job_a).unwrap();
    assert!(mount_a.session().pending_unacked_seqs().is_empty());
    assert_eq!(
        mount_a.debug_possible_orphan_count(),
        1,
        "replayed AcquireLease getting refusal error after disconnect must record possible_orphan"
    );
    assert!(mount_a.may_hold_any_lease());

    assert!(matches!(
        mount_b.open(f2.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == f2.inode && holder_job_id == job_a
    ));
    let out2 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        out2,
        vec![RecallOutcome::File(FileRecallOutcome::Released {
            inode: f2.inode,
            epoch: e2,
            chunks_published: 0,
            bytes_published: 0,
            progress_reports_sent: 0,
            locks_handed_over: 0,
            shared_mmap_revoked: false,
        })]
    );
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());

    // Case 2a: Dir AcquireDirLease attempt 0 applies + Disconnected; attempt 1 returns DirLeasePendingRecall.
    let d1 = mount_a.mkdir(ROOT_INODE, "disc_d1", 0o755, 0, 0).unwrap();
    {
        let mut st = transport_a.state.lock().unwrap();
        st.acquire_dir_faults.push_back((
            FaultMode::AfterApply,
            VolumeClientError::Disconnected("lost after apply".into()),
        ));
        st.acquire_dir_override_responses
            .push_back(VolumeResponse::DirLeasePendingRecall {
                holder_job_id: job_b,
            });
    }
    assert!(matches!(
        mount_a.acquire_dir_lease(d1.inode),
        Err(VolumeClientError::DirLeasePendingRecall { dir_inode, holder_job_id })
            if dir_inode == d1.inode && holder_job_id == job_b
    ));
    let de1 = srv.dir_lease_epoch(d1.inode, job_a).unwrap();
    assert!(mount_a.session().pending_unacked_seqs().is_empty());
    assert_eq!(
        mount_a.debug_possible_orphan_count(),
        1,
        "replayed AcquireDirLease getting DirLeasePendingRecall after disconnect must record possible_orphan"
    );
    assert!(mount_a.may_hold_any_lease());

    assert!(matches!(
        mount_b.acquire_dir_lease(d1.inode),
        Err(VolumeClientError::DirLeasePendingRecall { dir_inode, holder_job_id })
            if dir_inode == d1.inode && holder_job_id == job_a
    ));
    let out_d1 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        out_d1,
        vec![RecallOutcome::Dir(DirRecallOutcome::Released {
            dir_inode: d1.inode,
            epoch: de1,
            ops_flushed: 0,
        })]
    );
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());

    // Case 2b: Dir AcquireDirLease attempt 0 applies + Disconnected; attempt 1 returns PermissionDenied refusal.
    let d2 = mount_a.mkdir(ROOT_INODE, "disc_d2", 0o755, 0, 0).unwrap();
    {
        let mut st = transport_a.state.lock().unwrap();
        st.acquire_dir_faults.push_back((
            FaultMode::AfterApply,
            VolumeClientError::Disconnected("lost after apply".into()),
        ));
        st.acquire_dir_faults.push_back((
            FaultMode::BeforeApply,
            VolumeClientError::PermissionDenied("refused on replay".into()),
        ));
    }
    assert!(matches!(
        mount_a.acquire_dir_lease(d2.inode),
        Err(VolumeClientError::PermissionDenied(_))
    ));
    let de2 = srv.dir_lease_epoch(d2.inode, job_a).unwrap();
    assert!(mount_a.session().pending_unacked_seqs().is_empty());
    assert_eq!(
        mount_a.debug_possible_orphan_count(),
        1,
        "replayed AcquireDirLease getting refusal error after disconnect must record possible_orphan"
    );
    assert!(mount_a.may_hold_any_lease());

    assert!(matches!(
        mount_b.acquire_dir_lease(d2.inode),
        Err(VolumeClientError::DirLeasePendingRecall { dir_inode, holder_job_id })
            if dir_inode == d2.inode && holder_job_id == job_a
    ));
    let out_d2 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        out_d2,
        vec![RecallOutcome::Dir(DirRecallOutcome::Released {
            dir_inode: d2.inode,
            epoch: de2,
            ops_flushed: 0,
        })]
    );
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());
}

#[test]
fn acquire_disconnected_after_apply_replayed_at_same_epoch_returns_grant_without_orphan() {
    let srv = MockVolumeServer::new(330);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(330, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // 1. File AcquireLease: attempt 0 applies on server then disconnects before reply.
    //    Same-instance same-epoch reopen preserves applied_seqs, so attempt 1 receives
    //    the cached LeaseGranted with the original epoch, tracks the lease, and records
    //    no possible_orphan.
    let f1 = mount_a
        .create(ROOT_INODE, "same_epoch_file.bin", 0o644, 0, 0)
        .unwrap();
    let sid_before_file = mount_a.session_info().session_id;
    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_file_faults
        .push_back((
            FaultMode::AfterApply,
            VolumeClientError::Disconnected("lost file grant reply".into()),
        ));

    let h = mount_a
        .open(f1.inode, OpenFlags::EXCLUSIVE_WRITE)
        .expect("replayed file acquire at same epoch must return original grant from dedup table");
    let srv_file_epoch = srv.file_lease_epoch(f1.inode, job_a).unwrap();
    assert_ne!(
        mount_a.session_info().session_id,
        sid_before_file,
        "disconnect must have triggered a session reopen"
    );
    assert_eq!(
        mount_a.file_lease(f1.inode),
        Some((LeaseMode::Exclusive, srv_file_epoch))
    );
    assert_eq!(
        mount_a.debug_possible_orphan_count(),
        0,
        "replayed applied file acquire answered from dedup table must record no possible_orphan"
    );
    mount_a.close(h).unwrap();
    assert_eq!(mount_a.file_lease(f1.inode), None);
    assert!(!srv.has_file_lease(f1.inode, job_a));

    // 2. Dir AcquireDirLease: attempt 0 applies then disconnects before reply.
    //    Same-instance same-epoch reopen replays from applied_seqs, returns the original
    //    DirLeaseGranted, tracks the dir lease, and records no possible_orphan.
    let d1 = mount_a
        .mkdir(ROOT_INODE, "same_epoch_dir", 0o755, 0, 0)
        .unwrap();
    let sid_before_dir = mount_a.session_info().session_id;
    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_dir_faults
        .push_back((
            FaultMode::AfterApply,
            VolumeClientError::Disconnected("lost dir grant reply".into()),
        ));

    let granted_dir_epoch = mount_a
        .acquire_dir_lease(d1.inode)
        .expect("replayed dir acquire at same epoch must return original grant from dedup table");
    let srv_dir_epoch = srv.dir_lease_epoch(d1.inode, job_a).unwrap();
    assert_ne!(
        mount_a.session_info().session_id,
        sid_before_dir,
        "disconnect must have triggered a session reopen"
    );
    assert_eq!(granted_dir_epoch, srv_dir_epoch);
    assert_eq!(mount_a.dir_lease(d1.inode), Some(srv_dir_epoch));
    assert_eq!(
        mount_a.debug_possible_orphan_count(),
        0,
        "replayed applied dir acquire answered from dedup table must record no possible_orphan"
    );
}

#[test]
fn acquire_blob_io_or_not_leader_after_apply_records_possible_orphan() {
    let srv = MockVolumeServer::new(329);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(329, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(329, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    for (idx, err) in [
        VolumeClientError::BlobIo("auto-flush put_index failed".into()),
        VolumeClientError::NotLeader("auto-flush RootFlushed step-down".into()),
        VolumeClientError::InvalidArgument("auto-flush envelope overflow".into()),
    ]
    .into_iter()
    .enumerate()
    {
        // File lease:
        let file = mount_a
            .create(ROOT_INODE, &format!("post_commit_f{idx}.bin"), 0o644, 0, 0)
            .unwrap();
        transport_a
            .state
            .lock()
            .unwrap()
            .acquire_file_faults
            .push_back((FaultMode::AfterApply, err.clone()));
        assert_eq!(
            mount_a.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
            Err(err.clone())
        );
        let fe = srv.file_lease_epoch(file.inode, job_a).unwrap();
        assert_eq!(
            mount_a.debug_possible_orphan_count(),
            1,
            "AcquireLease error {err:?} after apply must record possible_orphan"
        );
        assert!(mount_a.may_hold_any_lease());

        assert!(matches!(
            mount_b.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
            Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
                if inode == file.inode && holder_job_id == job_a
        ));
        let out_f = mount_a.poll_and_handle_recalls(true).unwrap();
        assert_eq!(
            out_f,
            vec![RecallOutcome::File(FileRecallOutcome::Released {
                inode: file.inode,
                epoch: fe,
                chunks_published: 0,
                bytes_published: 0,
                progress_reports_sent: 0,
                locks_handed_over: 0,
                shared_mmap_revoked: false,
            })]
        );
        assert_eq!(mount_a.debug_possible_orphan_count(), 0);
        assert!(!mount_a.may_hold_any_lease());

        // Dir lease:
        let dir = mount_a
            .mkdir(ROOT_INODE, &format!("post_commit_d{idx}"), 0o755, 0, 0)
            .unwrap();
        transport_a
            .state
            .lock()
            .unwrap()
            .acquire_dir_faults
            .push_back((FaultMode::AfterApply, err.clone()));
        assert_eq!(mount_a.acquire_dir_lease(dir.inode), Err(err.clone()));
        let de = srv.dir_lease_epoch(dir.inode, job_a).unwrap();
        assert_eq!(
            mount_a.debug_possible_orphan_count(),
            1,
            "AcquireDirLease error {err:?} after apply must record possible_orphan"
        );
        assert!(mount_a.may_hold_any_lease());

        assert!(matches!(
            mount_b.acquire_dir_lease(dir.inode),
            Err(VolumeClientError::DirLeasePendingRecall { dir_inode, holder_job_id })
                if dir_inode == dir.inode && holder_job_id == job_a
        ));
        let out_d = mount_a.poll_and_handle_recalls(true).unwrap();
        assert_eq!(
            out_d,
            vec![RecallOutcome::Dir(DirRecallOutcome::Released {
                dir_inode: dir.inode,
                epoch: de,
                ops_flushed: 0,
            })]
        );
        assert_eq!(mount_a.debug_possible_orphan_count(), 0);
        assert!(!mount_a.may_hold_any_lease());
    }
}

#[test]
fn sync_mount_handles_waiting_file_recall_and_publishes_unleased_dirty_inode() {
    // Review sequence A: unleased dirty inode; an acquire for it is held in flight by the hook;
    // a file recall for that inode is delivered by one `poll_and_handle_recalls(true)` on another
    // thread (so it is deferred and the target is waiting); the acquire ends without a lease; no
    // further poll runs. `sync_mount()` must clear the waiting recall, publish the dirty data,
    // and leave nothing waiting or deferred.
    let srv = MockVolumeServer::new(330);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(330, job_a, PlacementEpoch(1)),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(330, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount_b
        .create(ROOT_INODE, "seq_a_unleased_dirty.txt", 0o644, 0, 0)
        .unwrap();

    // Write dirty bytes under an exclusive lease, then revoke on the service so `close()` fails
    // with `StaleLeaseEpoch`, leaving the inode unleased (`lease == None`) with dirty pages kept.
    let h1 = mount_a
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, e1) = mount_a.file_lease(file.inode).unwrap();
    mount_a.write(h1, 0, b"seq-a-dirty-payload").unwrap();
    srv.force_revoke_file_lease(file.inode, job_a);
    assert!(
        mount_a
            .close(h1)
            .expect_err("close after revocation must fail with StaleLeaseEpoch")
            .is_stale_lease_epoch()
    );
    assert!(mount_a.file_lease(file.inode).is_none());

    // Queue a file recall for the old epoch on the service.
    srv.queue_recall(
        job_a,
        RecallNotice::FileRecall {
            volume_id: 330,
            inode: file.inode,
            epoch: e1,
            reason: RecallReason::ExclusiveConflict,
        },
    );

    // Hold a fresh acquire for `file.inode` in flight on another thread, run one
    // `poll_and_handle_recalls(true)` while it is in flight so the recall is deferred and
    // `File(file.inode)` is inserted into `waiting_recalls`, then end the acquire without a lease.
    let entered = SyncTestLatch::new();
    let release = SyncTestLatch::new();
    let entered_hook = Arc::clone(&entered);
    let release_hook = Arc::clone(&release);
    {
        let mut st = transport_a.state.lock().unwrap();
        st.on_before_acquire_file = Some(Box::new(move || {
            entered_hook.signal();
            release_hook.wait("poll thread to defer FileRecall during sequence A acquire");
        }));
        st.acquire_file_faults.push_back((
            FaultMode::BeforeApply,
            VolumeClientError::LeasePendingRecall {
                inode: file.inode,
                holder_job_id: job_b,
            },
        ));
    }

    let _release_guard = SignalOnDrop(Arc::clone(&release));
    let (res_tx, res_rx) = std::sync::mpsc::channel();
    let mount_a_open = Arc::clone(&mount_a);
    let entered_abort = Arc::clone(&entered);
    let acquire_thread = thread::spawn(move || {
        let _entered_guard = SignalOnDrop(entered_abort);
        let res = mount_a_open.open(file.inode, OpenFlags::EXCLUSIVE_WRITE);
        let _ = res_tx.send(res);
    });

    entered.wait("sequence A acquire to enter hook");
    let poll_outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert!(
        poll_outcomes.is_empty(),
        "FileRecall during in-flight acquire must be deferred"
    );
    assert_eq!(
        mount_a.debug_recall_state_counts(),
        (1, 0, 1, 1, 0),
        "expected 1 in-flight acquire, 1 waiting recall, 1 deferred recall"
    );

    release.signal();
    let acquire_res = res_rx
        .recv_timeout(SYNC_RECALL_WAIT_TIMEOUT)
        .expect("timed out waiting for sequence A acquire thread");
    acquire_thread
        .join()
        .expect("sequence A acquire thread panicked");
    assert_eq!(
        acquire_res,
        Err(VolumeClientError::LeasePendingRecall {
            inode: file.inode,
            holder_job_id: job_b,
        })
    );

    // Acquire ended without a lease; no further poll runs before exit `sync_mount()`.
    assert!(mount_a.file_lease(file.inode).is_none());
    assert_eq!(mount_a.debug_recall_state_counts(), (0, 0, 1, 1, 0));

    let poll_count_before = srv.count_poll_recalls_for_job(job_a);
    assert_eq!(
        mount_a
            .sync_mount()
            .expect("sync_mount must clear waiting recall and publish unleased dirty inode"),
        0
    );
    assert_eq!(
        srv.count_poll_recalls_for_job(job_a),
        poll_count_before,
        "sync_mount must not send PollRecalls"
    );
    assert_eq!(
        mount_a.debug_recall_state_counts(),
        (0, 0, 0, 0, 0),
        "nothing may remain waiting, deferred, or pending after sync_mount"
    );
    assert!(mount_a.file_lease(file.inode).is_none());
    assert!(!srv.has_file_lease(file.inode, job_a));

    let hb = mount_b.open(file.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(
        mount_b.read(hb, 0, 64).unwrap(),
        b"seq-a-dirty-payload",
        "service must hold the published bytes"
    );
    mount_b.close(hb).unwrap();
}

#[test]
fn sync_mount_releases_lease_for_waiting_file_recall_with_dirty_data() {
    // Review sequence B (dirty case): waiting recall on an inode holding an exclusive lease with
    // dirty data. `sync_mount()` must publish the dirty bytes, send `ReleaseLease` for that epoch,
    // clear the local lease, and let another mount open the file for write at once.
    let srv = MockVolumeServer::new(331);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(331, job_a, PlacementEpoch(1)).with_max_reconnect_retries(0),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(331, job_b, PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    let f_dirty = mount_b
        .create(ROOT_INODE, "seq_b_dirty.txt", 0o644, 0, 0)
        .unwrap();
    let (h_dirty, e_dirty) = open_with_deferred_file_recall(
        &srv,
        &transport_a,
        &mount_a,
        &mount_b,
        job_a,
        f_dirty.inode,
    );
    mount_a.write(h_dirty, 0, b"seq-b-dirty-bytes").unwrap();
    // Simulate a transient close publish failure leaving the inode idle with dirty data and lease.
    transport_a.state.lock().unwrap().fault_decider = Some(Box::new(|req| {
        if matches!(req, VolumeRequest::Publish { .. }) {
            Some((
                FaultMode::BeforeApply,
                VolumeClientError::Disconnected("transient close outage".into()),
            ))
        } else {
            None
        }
    }));
    assert!(matches!(
        mount_a.close(h_dirty),
        Err(VolumeClientError::Disconnected(_))
    ));
    transport_a.state.lock().unwrap().fault_decider = None;
    assert_eq!(
        mount_a.file_lease(f_dirty.inode),
        Some((LeaseMode::Exclusive, e_dirty))
    );
    assert_eq!(mount_a.debug_recall_state_counts(), (0, 0, 1, 1, 0));

    let log_start = srv.rpc_log().len();
    let poll_count_before = srv.count_poll_recalls_for_job(job_a);
    assert_eq!(mount_a.sync_mount().unwrap(), 0);
    assert_eq!(srv.count_poll_recalls_for_job(job_a), poll_count_before);
    assert!(
        srv.rpc_log()[log_start..].iter().any(|r| matches!(
            r.request,
            VolumeRequest::ReleaseLease { inode, epoch }
                if inode == f_dirty.inode && epoch == e_dirty
        )),
        "sync_mount must send ReleaseLease for the deferred recall epoch (dirty case)"
    );
    assert!(mount_a.file_lease(f_dirty.inode).is_none());
    assert!(!srv.has_file_lease(f_dirty.inode, job_a));
    assert_eq!(mount_a.debug_recall_state_counts(), (0, 0, 0, 0, 0));

    let hb_dirty = mount_b
        .open(f_dirty.inode, OpenFlags::EXCLUSIVE_WRITE)
        .expect("mount_b must open dirty-recalled file for write at once after sync_mount");
    assert_eq!(mount_b.read(hb_dirty, 0, 64).unwrap(), b"seq-b-dirty-bytes");
    mount_b.close(hb_dirty).unwrap();
}

#[test]
fn sync_mount_releases_lease_for_waiting_file_recall_after_close_publish() {
    // Review sequence B (already-published case): waiting recall on an inode whose dirty data was
    // already published by `close()` while skipping the idle release due to `waiting_recalls`.
    let srv = MockVolumeServer::new(335);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(335, job_a, PlacementEpoch(1)),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(335, job_b, PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    let f_clean = mount_b
        .create(ROOT_INODE, "seq_b_clean.txt", 0o644, 0, 0)
        .unwrap();
    let (h_clean, e_clean) = open_with_deferred_file_recall(
        &srv,
        &transport_a,
        &mount_a,
        &mount_b,
        job_a,
        f_clean.inode,
    );
    mount_a
        .write(h_clean, 0, b"seq-b-published-on-close")
        .unwrap();
    // `close()` publishes using `e_clean`, then skips idle release because `waiting_recalls` is set.
    mount_a.close(h_clean).unwrap();
    assert_eq!(
        mount_a.file_lease(f_clean.inode),
        Some((LeaseMode::Exclusive, e_clean)),
        "close must have skipped idle release while recall was waiting"
    );
    assert_eq!(mount_a.debug_recall_state_counts(), (0, 0, 1, 1, 0));

    let log_start = srv.rpc_log().len();
    let poll_count_before = srv.count_poll_recalls_for_job(job_a);
    assert_eq!(mount_a.sync_mount().unwrap(), 0);
    assert_eq!(srv.count_poll_recalls_for_job(job_a), poll_count_before);
    assert!(
        srv.rpc_log()[log_start..].iter().any(|r| matches!(
            r.request,
            VolumeRequest::ReleaseLease { inode, epoch }
                if inode == f_clean.inode && epoch == e_clean
        )),
        "sync_mount must send ReleaseLease for the deferred recall epoch (already-published case)"
    );
    assert!(mount_a.file_lease(f_clean.inode).is_none());
    assert!(!srv.has_file_lease(f_clean.inode, job_a));
    assert_eq!(mount_a.debug_recall_state_counts(), (0, 0, 0, 0, 0));

    let hb_clean = mount_b
        .open(f_clean.inode, OpenFlags::EXCLUSIVE_WRITE)
        .expect("mount_b must open clean-recalled file for write at once after sync_mount");
    assert_eq!(
        mount_b.read(hb_clean, 0, 64).unwrap(),
        b"seq-b-published-on-close"
    );
    mount_b.close(hb_clean).unwrap();
}

#[test]
fn sync_mount_short_circuits_on_unreachable_deferred_recall_and_recovers() {
    let srv = MockVolumeServer::new(333);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(333, job_a, PlacementEpoch(1)).with_max_reconnect_retries(0),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(333, job_b, PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    // Two files with deferred FileRecalls + one standalone dirty file + one pending dir batch.
    let f1 = mount_b
        .create(ROOT_INODE, "unreach_f1.txt", 0o644, 0, 0)
        .unwrap();
    let f3 = mount_b
        .create(ROOT_INODE, "unreach_f3.txt", 0o644, 0, 0)
        .unwrap();
    let f2 = mount_b
        .create(ROOT_INODE, "unreach_f2.txt", 0o644, 0, 0)
        .unwrap();
    let dir1 = mount_b
        .mkdir(ROOT_INODE, "unreach_dir", 0o755, 0, 0)
        .unwrap();

    let (h1, e1) =
        open_with_deferred_file_recall(&srv, &transport_a, &mount_a, &mount_b, job_a, f1.inode);
    mount_a.write(h1, 0, b"deferred-dirty-1").unwrap();

    // Queue a second recall for f3 through the transport's push buffer so sync_mount sees two
    // local recalls (one deferred, one pushed) and must abort after the first transport failure
    // while preserving the second recall for recovery.
    let h3 = mount_a.open(f3.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, e3) = mount_a.file_lease(f3.inode).unwrap();
    mount_a.write(h3, 0, b"deferred-dirty-3").unwrap();
    transport_a
        .state
        .lock()
        .unwrap()
        .pushed_recalls
        .push(RecallNotice::FileRecall {
            volume_id: 333,
            inode: f3.inode,
            epoch: e3,
            reason: RecallReason::ExclusiveConflict,
        });

    let h2 = mount_a.open(f2.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount_a.write(h2, 0, b"standalone-dirty-2").unwrap();

    let d1 = mount_a.acquire_dir_lease(dir1.inode).unwrap();
    mount_a
        .create(dir1.inode, "batched_in_dir.txt", 0o644, 0, 0)
        .unwrap();

    // Service becomes unreachable; close all three file handles so they remain idle & dirty.
    let unreachable = Arc::new(AtomicBool::new(true));
    let failed_reqs: Arc<Mutex<Vec<VolumeRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let unreachable_hook = Arc::clone(&unreachable);
    let failed_reqs_hook = Arc::clone(&failed_reqs);
    transport_a.state.lock().unwrap().fault_decider = Some(Box::new(move |req| {
        if unreachable_hook.load(Ordering::Acquire) {
            failed_reqs_hook.lock().unwrap().push(req.clone());
            return Some((
                FaultMode::BeforeApply,
                VolumeClientError::Disconnected("service unreachable".into()),
            ));
        }
        None
    }));

    assert!(matches!(
        mount_a.close(h1),
        Err(VolumeClientError::Disconnected(_))
    ));
    assert!(matches!(
        mount_a.close(h3),
        Err(VolumeClientError::Disconnected(_))
    ));
    assert!(matches!(
        mount_a.close(h2),
        Err(VolumeClientError::Disconnected(_))
    ));
    failed_reqs.lock().unwrap().clear();

    // First sync_mount() while service is unreachable: must make ONE failed attempt (for f1's
    // deferred recall), skip the second deferred recall and both walks, and report all 3 dirty
    // inodes and 1 batched dir op still unpublished.
    let err = mount_a
        .sync_mount()
        .expect_err("sync_mount must fail while service is unreachable");
    let attempted = failed_reqs.lock().unwrap().clone();
    assert_eq!(
        attempted.len(),
        1,
        "sync_mount must stop after one transport-wide failure in the recall stage and skip the walks, attempted: {attempted:?}"
    );
    assert!(
        matches!(attempted[0], VolumeRequest::Publish { inode, .. } if inode == f1.inode),
        "expected the single failed attempt to be the deferred recall publish for f1, got: {attempted:?}"
    );
    let msg = err.to_string();
    assert!(
        msg.contains("3 dirty inode(s) still unpublished")
            && msg.contains("1 batched dir op(s) still unpublished"),
        "expected error to report all 3 dirty inodes and 1 batched dir op, got: {msg}"
    );

    // Service recovers; second sync_mount() must succeed, publish everything, and release leases.
    unreachable.store(false, Ordering::Release);
    let log_start = srv.rpc_log().len();
    assert_eq!(
        mount_a
            .sync_mount()
            .expect("second sync_mount must succeed once service returns"),
        1
    );
    assert!(
        srv.rpc_log()[log_start..].iter().any(|r| matches!(
            r.request,
            VolumeRequest::ReleaseLease { inode, epoch } if inode == f1.inode && epoch == e1
        )),
        "recovery sync_mount must release f1's recalled lease"
    );
    assert!(
        srv.rpc_log()[log_start..].iter().any(|r| matches!(
            r.request,
            VolumeRequest::ReleaseLease { inode, epoch } if inode == f3.inode && epoch == e3
        )),
        "recovery sync_mount must release f3's recalled lease"
    );
    assert!(mount_a.file_lease(f1.inode).is_none());
    assert!(mount_a.file_lease(f2.inode).is_none());
    assert!(mount_a.file_lease(f3.inode).is_none());
    assert_eq!(mount_a.debug_recall_state_counts(), (0, 0, 0, 0, 0));

    let hb1 = mount_b
        .open(f1.inode, OpenFlags::EXCLUSIVE_WRITE)
        .expect("mount_b must open f1 for write immediately after recovery sync_mount");
    assert_eq!(mount_b.read(hb1, 0, 64).unwrap(), b"deferred-dirty-1");
    mount_b.close(hb1).unwrap();

    let hb3 = mount_b
        .open(f3.inode, OpenFlags::EXCLUSIVE_WRITE)
        .expect("mount_b must open f3 for write immediately after recovery sync_mount");
    assert_eq!(mount_b.read(hb3, 0, 64).unwrap(), b"deferred-dirty-3");
    mount_b.close(hb3).unwrap();

    let hb2 = mount_b.open(f2.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(hb2, 0, 64).unwrap(), b"standalone-dirty-2");
    mount_b.close(hb2).unwrap();

    mount_a.handle_dir_recall(dir1.inode, d1).unwrap();
    assert!(mount_b.lookup(dir1.inode, "batched_in_dir.txt").is_ok());
}

#[test]
fn sync_mount_handles_transport_pushed_recall_without_polling() {
    let srv = MockVolumeServer::new(334);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(334, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(334, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount_b
        .create(ROOT_INODE, "pushed_recall.txt", 0o644, 0, 0)
        .unwrap();
    let h = mount_a
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, epoch) = mount_a.file_lease(file.inode).unwrap();
    mount_a.write(h, 0, b"pushed-recall-payload").unwrap();

    // Deliver recall through the transport's push buffer without ever calling poll_and_handle_recalls.
    transport_a
        .state
        .lock()
        .unwrap()
        .pushed_recalls
        .push(RecallNotice::FileRecall {
            volume_id: 334,
            inode: file.inode,
            epoch,
            reason: RecallReason::ExclusiveConflict,
        });

    let log_start = srv.rpc_log().len();
    assert_eq!(mount_a.sync_mount().unwrap(), 0);
    assert_eq!(
        srv.count_poll_recalls_for_job(job_a),
        0,
        "sync_mount must not send PollRecalls"
    );
    assert!(
        srv.rpc_log()[log_start..].iter().any(|r| matches!(
            r.request,
            VolumeRequest::ReleaseLease { inode, epoch: ep } if inode == file.inode && ep == epoch
        )),
        "sync_mount must handle transport-pushed recall and release the lease"
    );
    assert!(mount_a.file_lease(file.inode).is_none());
    assert!(!srv.has_file_lease(file.inode, job_a));

    let hb = mount_b.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).expect(
        "mount_b must open file for write at once after pushed recall handled by sync_mount",
    );
    assert_eq!(mount_b.read(hb, 0, 64).unwrap(), b"pushed-recall-payload");
    mount_b.close(hb).unwrap();
    mount_a.close(h).unwrap();
}

#[test]
fn finding3_sequence_a_no_deferred_truncate() {
    // Sequence A(a): truncate(f, 4096) races an in-flight flush_dir_batch that already snapshotted
    // size 0; afterwards Mount B grows f to 8192; Mount A lookup + sync_mount must not shrink f.
    {
        let srv = MockVolumeServer::new(413);
        let blobs = MockBlobStore::new();
        let transport_a = FaultHookTransport::new(Arc::clone(&srv));
        let mount_a = Arc::new(
            SharedVolumeMount::mount(
                MountConfig::new(413, JobId::new(1, 1), PlacementEpoch(1)),
                Arc::clone(&transport_a),
                Arc::clone(&blobs),
                Arc::clone(&blobs),
            )
            .unwrap(),
        );
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(413, JobId::new(1, 2), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let f = mount_a
            .create(ROOT_INODE, "race_a.bin", 0o644, 0, 0)
            .unwrap();

        let flush_entered = SyncTestLatch::new();
        let release_flush = SyncTestLatch::new();
        let _release_guard = SignalOnDrop(Arc::clone(&release_flush));
        {
            let entered = Arc::clone(&flush_entered);
            let release = Arc::clone(&release_flush);
            transport_a
                .state
                .lock()
                .unwrap()
                .on_before_publish_dir_batch = Some(Box::new(move || {
                entered.signal();
                release.wait("release PublishDirBatch in Sequence A(a)");
            }));
        }

        let m1 = Arc::clone(&mount_a);
        let t1 = thread::spawn(move || m1.flush_dir_batch(ROOT_INODE));
        flush_entered.wait("Thread 1 to enter PublishDirBatch in Sequence A(a)");

        let t2_started = SyncTestLatch::new();
        let m2 = Arc::clone(&mount_a);
        let t2_started_c = Arc::clone(&t2_started);
        let t2 = thread::spawn(move || {
            t2_started_c.signal();
            m2.truncate(f.inode, 4096)
        });
        t2_started.wait("Thread 2 to start truncate in Sequence A(a)");
        thread::sleep(Duration::from_millis(20));

        release_flush.signal();
        t1.join().unwrap().unwrap();
        t2.join().unwrap().unwrap();

        // Mount B now grows f to 8192 bytes.
        let hb = mount_b.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        let b_data = vec![0x44u8; 8192];
        mount_b.write(hb, 0, &b_data).unwrap();
        mount_b.close(hb).unwrap();

        let truncates_before = count_truncates_on(&srv, f.inode);
        let _ = mount_a.lookup(ROOT_INODE, "race_a.bin").unwrap();
        mount_a.sync_mount().unwrap();

        assert_eq!(
            count_truncates_on(&srv, f.inode),
            truncates_before,
            "Sequence A(a): sync_mount must not send a deferred Truncate"
        );
        verify_second_mount_file(&mount_b, f.inode, &b_data, "Sequence A(a)");
    }

    // Sequence A(b): restore_clone with a size-only SnapshotDirtyInode must NEVER send Truncate
    // for a file it did not create (both when parent published and Mount B grew it to 8192, and
    // when parent never published it).
    for parent_publishes_and_b_grows in [true, false] {
        let srv = MockVolumeServer::new(414);
        let blobs = MockBlobStore::new();
        let mount_parent = SharedVolumeMount::mount(
            MountConfig::new(414, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(414, JobId::new(1, 2), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount_parent.acquire_dir_lease(ROOT_INODE).unwrap();
        let f = mount_parent
            .create(ROOT_INODE, "clone_size_only.bin", 0o644, 0, 0)
            .unwrap();
        let hp = mount_parent
            .open(f.inode, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap();
        mount_parent.truncate(f.inode, 4096).unwrap();

        let snap = mount_parent.export_mount_state();
        assert!(
            snap.dirty_inodes
                .iter()
                .any(|d| d.inode == f.inode && d.dirty_extents.is_empty()),
            "snapshot must contain a size-only dirty_inode record"
        );

        let b_data = vec![0x55u8; 8192];
        if parent_publishes_and_b_grows {
            mount_parent.sync_mount().unwrap();
            let hb = mount_b.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
            mount_b.write(hb, 0, &b_data).unwrap();
            mount_b.close(hb).unwrap();
        }

        let clone = SharedVolumeMount::restore_clone(
            &snap,
            JobId::new(2, 1),
            PlacementEpoch(2),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let truncates_before = count_truncates_on(&srv, f.inode);
        assert!(
            !clone.has_unpublished_state(f.inode),
            "Sequence A(b) (published={parent_publishes_and_b_grows}): clone must not mark size-only dir-lease record unpublished"
        );
        clone.publish_dirty(f.inode).unwrap();
        clone.sync_mount().unwrap();
        clone.flush_all_and_release_idle().unwrap();
        clone.close(hp).unwrap();

        assert_eq!(
            count_truncates_on(&srv, f.inode),
            truncates_before,
            "Sequence A(b) (published={parent_publishes_and_b_grows}): clone must never send Truncate"
        );
        if parent_publishes_and_b_grows {
            verify_second_mount_file(&mount_b, f.inode, &b_data, "Sequence A(b)");
        }
        mount_parent.close(hp).unwrap();
    }

    // Sequence A(c): size-only file whose dir lease was revoked before publish: sync_mount and
    // publish_dirty must NOT send Truncate and must leave the inode counted as unpublished.
    {
        let srv = MockVolumeServer::new(415);
        let blobs = MockBlobStore::new();
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(415, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let f = mount_a
            .create(ROOT_INODE, "revoked_size_only.bin", 0o644, 0, 0)
            .unwrap();
        mount_a.truncate(f.inode, 4096).unwrap();
        srv.force_revoke_dir_lease(ROOT_INODE);

        let truncates_before = count_truncates_on(&srv, f.inode);
        let err = mount_a
            .sync_mount()
            .expect_err("Sequence A(c): revoked size-only dir-lease file must fail sync_mount");
        let msg = err.to_string();
        assert!(
            msg.contains("1 dirty inode(s) still unpublished")
                && msg.contains("1 batched dir op(s) discarded"),
            "Sequence A(c): unexpected error message: {msg}"
        );
        assert_eq!(
            count_truncates_on(&srv, f.inode),
            truncates_before,
            "Sequence A(c): sync_mount must never send Truncate for revoked size-only file"
        );
        // Subsequent publish_dirty and sync_mount also send zero Truncates and keep counting it.
        assert!(mount_a.publish_dirty(f.inode).is_err());
        assert!(mount_a.has_unpublished_state(f.inode));
        let err2 = mount_a.sync_mount().unwrap_err();
        assert!(
            err2.to_string()
                .contains("1 dirty inode(s) still unpublished"),
            "Sequence A(c) second sync_mount: {err2}"
        );
        assert_eq!(count_truncates_on(&srv, f.inode), truncates_before);
    }

    // Sequence A(c) variant: published file with lease revoked + chmod drift vs Mount B growth.
    {
        let srv = MockVolumeServer::new(416);
        let blobs = MockBlobStore::new();
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(416, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(416, JobId::new(1, 2), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let f = mount_b
            .create(ROOT_INODE, "revoked_file_lease.bin", 0o644, 0, 0)
            .unwrap();
        mount_b.truncate(f.inode, 4096).unwrap();

        let ha = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        srv.force_revoke_file_lease(f.inode, JobId::new(1, 1));
        mount_b.truncate(f.inode, 100).unwrap();
        let _ = mount_a
            .setattr(f.inode, Some(0o600), None, None, None, None, None)
            .unwrap();
        let hb = mount_b.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        let b_data = vec![0x66u8; 8192];
        mount_b.write(hb, 0, &b_data).unwrap();
        mount_b.close(hb).unwrap();

        let truncates_before = count_truncates_on(&srv, f.inode);
        mount_a.close(ha).unwrap();
        mount_a.sync_mount().unwrap();
        assert_eq!(count_truncates_on(&srv, f.inode), truncates_before);
        verify_second_mount_file(&mount_b, f.inode, &b_data, "Sequence A(c) file lease");
    }
}

#[test]
fn stop_handles_queued_deferred_and_transport_pushed_recalls() {
    let srv = MockVolumeServer::new(465);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(1, 1);
    let job_b = JobId::new(1, 2);

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(465, job_a, PlacementEpoch(1)).with_max_reconnect_retries(0),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(465, job_b, PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    let f_deferred = mount_b
        .create(ROOT_INODE, "stop_deferred.txt", 0o644, 0, 0)
        .unwrap();
    let f_pushed = mount_b
        .create(ROOT_INODE, "stop_pushed.txt", 0o644, 0, 0)
        .unwrap();
    let dir_pushed = mount_b
        .mkdir(ROOT_INODE, "stop_dir_pushed", 0o755, 0, 0)
        .unwrap();

    // 1. Deferred FileRecall behind an in-flight acquire, then write + close (while recall stays
    //    queued in `deferred_recalls` and `waiting_recalls` blocks close's idle lease release).
    let (h_def, _e_def) = open_with_deferred_file_recall(
        &srv,
        &transport_a,
        &mount_a,
        &mount_b,
        job_a,
        f_deferred.inode,
    );
    mount_a.write(h_def, 0, b"deferred-stop-payload").unwrap();
    mount_a.close(h_def).unwrap();
    assert!(
        mount_a.debug_recall_state_counts().3 >= 1,
        "deferred recall must be queued before stop: {:?}",
        mount_a.debug_recall_state_counts()
    );

    // 2. Transport-pushed FileRecall on an idle file lease (close failed publish, leaving dirty
    //    data + lease, or LocalOnly/open-closed) + transport-pushed DirRecall.
    let h_push = mount_a
        .open(f_pushed.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, e_push) = mount_a.file_lease(f_pushed.inode).unwrap();
    mount_a.write(h_push, 0, b"pushed-stop-payload").unwrap();
    transport_a.state.lock().unwrap().fault_decider = Some(Box::new(|req| {
        if matches!(req, VolumeRequest::Publish { .. }) {
            return Some((
                FaultMode::BeforeApply,
                VolumeClientError::Disconnected("transient close fault".into()),
            ));
        }
        None
    }));
    assert!(mount_a.close(h_push).is_err());
    transport_a.state.lock().unwrap().fault_decider = None;

    let d_epoch = mount_a.acquire_dir_lease(dir_pushed.inode).unwrap();
    mount_a
        .create(dir_pushed.inode, "batched.txt", 0o644, 0, 0)
        .unwrap();

    {
        let mut st = transport_a.state.lock().unwrap();
        st.pushed_recalls.push(RecallNotice::FileRecall {
            volume_id: 465,
            inode: f_pushed.inode,
            epoch: e_push,
            reason: RecallReason::ExclusiveConflict,
        });
        st.pushed_recalls.push(RecallNotice::DirRecall {
            volume_id: 465,
            dir_inode: dir_pushed.inode,
            epoch: d_epoch,
            reason: RecallReason::ExclusiveConflict,
        });
    }

    let polls_before = srv.count_poll_recalls_for_job(job_a);
    mount_a
        .flush_all_and_release_idle()
        .expect("stop path must drain deferred and transport-pushed recalls cleanly");

    assert_eq!(
        srv.count_poll_recalls_for_job(job_a),
        polls_before,
        "stop path must handle queued recalls without sending PollRecalls"
    );
    assert_eq!(
        mount_a.debug_recall_state_counts(),
        (0, 0, 0, 0, 0),
        "no deferred, waiting, or pending recalls may remain after stop"
    );
    assert!(
        transport_a.state.lock().unwrap().pushed_recalls.is_empty(),
        "transport-pushed recalls must have been drained during stop, not left for a poll"
    );

    let snap = mount_a.export_mount_state();
    assert!(snap.dirty_inodes.is_empty(), "{snap:?}");
    assert!(snap.held_file_leases.is_empty(), "{snap:?}");
    assert!(snap.held_dir_leases.is_empty(), "{snap:?}");
    assert!(snap.open_handles.is_empty(), "{snap:?}");

    let hb1 = mount_b
        .open(f_deferred.inode, OpenFlags::EXCLUSIVE_WRITE)
        .expect("mount_b must open f_deferred immediately after stop");
    assert_eq!(mount_b.read(hb1, 0, 64).unwrap(), b"deferred-stop-payload");
    mount_b.close(hb1).unwrap();

    let hb2 = mount_b
        .open(f_pushed.inode, OpenFlags::EXCLUSIVE_WRITE)
        .expect("mount_b must open f_pushed immediately after stop");
    assert_eq!(mount_b.read(hb2, 0, 64).unwrap(), b"pushed-stop-payload");
    mount_b.close(hb2).unwrap();

    assert!(mount_b.lookup(dir_pushed.inode, "batched.txt").is_ok());
}

#[test]
fn stop_per_inode_version_conflict_publishes_others_and_keeps_conflicting_lease() {
    let srv = MockVolumeServer::new(466);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(466, JobId::new(1, 1), PlacementEpoch(1))
            .with_extent_conflict_policy(ExtentConflictPolicy::FailClosed)
            .with_max_reconnect_retries(0),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(466, JobId::new(1, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Create f_conflict (lower inode) and f_ok (higher inode).
    let f_conflict = mount_b
        .create(ROOT_INODE, "conflict.txt", 0o644, 0, 0)
        .unwrap();
    let f_ok = mount_b.create(ROOT_INODE, "ok.txt", 0o644, 0, 0).unwrap();
    assert!(f_conflict.inode < f_ok.inode);

    // Mount A opens f_conflict with SharedWrite so Mount B can concurrently advance version 0 -> 1
    // while Mount A retains its SharedWrite lease and dirty page at base_version 0.
    let ha_c = mount_a
        .open(f_conflict.inode, OpenFlags::SHARED_WRITE)
        .unwrap();
    mount_a.write(ha_c, 0, b"mount-a-stale-write").unwrap();

    let hb_c = mount_b
        .open(f_conflict.inode, OpenFlags::SHARED_WRITE)
        .unwrap();
    mount_b.write(hb_c, 0, b"mount-b-wins").unwrap();
    mount_b.close(hb_c).unwrap();

    // Close ha_c -> fails with ExtentVersionConflict, leaving f_conflict dirty AND leased.
    assert!(matches!(
        mount_a.close(ha_c),
        Err(VolumeClientError::ExtentVersionConflict { .. })
    ));
    assert!(mount_a.file_lease(f_conflict.inode).is_some());

    // Leave f_ok dirty + leased by injecting a transient publish failure on close.
    let ha_ok = mount_a
        .open(f_ok.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(ha_ok, 0, b"healthy-inode-payload").unwrap();
    transport_a.state.lock().unwrap().fault_decider = Some(Box::new(|req| {
        if matches!(req, VolumeRequest::Publish { .. }) {
            return Some((
                FaultMode::BeforeApply,
                VolumeClientError::Disconnected("transient close fault".into()),
            ));
        }
        None
    }));
    assert!(mount_a.close(ha_ok).is_err());
    transport_a.state.lock().unwrap().fault_decider = None;

    let err = mount_a
        .flush_all_and_release_idle()
        .expect_err("stop path must fail when one inode has a version conflict");
    let msg = err.to_string();
    assert!(
        msg.contains("1 dirty inode(s) still unpublished"),
        "error must name what remains unpublished, got: {msg}"
    );

    // f_ok MUST still have been published and its lease released despite f_conflict failing first.
    let hb_ok = mount_b.open(f_ok.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(
        mount_b.read(hb_ok, 0, 64).unwrap(),
        b"healthy-inode-payload"
    );
    mount_b.close(hb_ok).unwrap();
    assert!(mount_a.file_lease(f_ok.inode).is_none());

    // The still-unpublished conflicting inode's lease MUST NOT have been released.
    assert!(
        mount_a.file_lease(f_conflict.inode).is_some(),
        "lease of still-unpublished inode must not be released"
    );
    assert!(mount_a.has_unpublished_state(f_conflict.inode));
}

#[test]
fn stop_unreachable_service_stops_after_one_attempt_and_recovers() {
    let srv = MockVolumeServer::new(467);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(467, JobId::new(1, 1), PlacementEpoch(1)).with_max_reconnect_retries(0),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(467, JobId::new(1, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Prepare 3 dirty closed files (with leases) and 2 leased directories with pending ops.
    let mut files = Vec::new();
    let mut handles = Vec::new();
    for i in 0..3 {
        let f = mount_a
            .create(ROOT_INODE, &format!("unreach_{i}.txt"), 0o644, 0, 0)
            .unwrap();
        let h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount_a
            .write(h, 0, format!("payload-{i}").as_bytes())
            .unwrap();
        files.push(f.inode);
        handles.push(h);
    }
    let d1 = mount_a.mkdir(ROOT_INODE, "d1", 0o755, 0, 0).unwrap();
    let d2 = mount_a.mkdir(ROOT_INODE, "d2", 0o755, 0, 0).unwrap();
    mount_a.acquire_dir_lease(d1.inode).unwrap();
    mount_a.acquire_dir_lease(d2.inode).unwrap();
    mount_a.create(d1.inode, "b1.txt", 0o644, 0, 0).unwrap();
    mount_a.create(d2.inode, "b2.txt", 0o644, 0, 0).unwrap();

    // Service becomes unreachable; close the 3 file handles so they remain idle & dirty.
    let unreachable = Arc::new(AtomicBool::new(true));
    let attempts: Arc<Mutex<Vec<VolumeRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let unreachable_hook = Arc::clone(&unreachable);
    let attempts_hook = Arc::clone(&attempts);
    transport_a.state.lock().unwrap().fault_decider = Some(Box::new(move |req| {
        if unreachable_hook.load(Ordering::Acquire) {
            attempts_hook.lock().unwrap().push(req.clone());
            return Some((
                FaultMode::BeforeApply,
                VolumeClientError::Disconnected("service unreachable".into()),
            ));
        }
        None
    }));

    for h in handles {
        assert!(matches!(
            mount_a.close(h),
            Err(VolumeClientError::Disconnected(_))
        ));
    }
    attempts.lock().unwrap().clear();

    // Stop while unreachable must make ONE failed attempt, not one per inode or per lease.
    let err = mount_a
        .flush_all_and_release_idle()
        .expect_err("stop path must fail while service is unreachable");
    let attempted = attempts.lock().unwrap().clone();
    assert_eq!(
        attempted.len(),
        1,
        "stop path must make exactly ONE failed attempt when service is unreachable, got: {attempted:?}"
    );
    let msg = err.to_string();
    assert!(
        msg.contains("3 dirty inode(s) still unpublished")
            && msg.contains("2 batched dir op(s) still unpublished"),
        "error must report all remaining dirty inodes and dir ops, got: {msg}"
    );

    // Service recovers -> retry succeeds and leaves export completely empty.
    unreachable.store(false, Ordering::Release);
    mount_a
        .flush_all_and_release_idle()
        .expect("stop retry must succeed after service recovers");

    let snap = mount_a.export_mount_state();
    assert!(snap.dirty_inodes.is_empty(), "{snap:?}");
    assert!(snap.held_file_leases.is_empty(), "{snap:?}");
    assert!(snap.held_dir_leases.is_empty(), "{snap:?}");
    assert!(snap.open_handles.is_empty(), "{snap:?}");
    assert_eq!(mount_a.debug_recall_state_counts(), (0, 0, 0, 0, 0));

    for (i, ino) in files.into_iter().enumerate() {
        let hb = mount_b.open(ino, OpenFlags::READ_ONLY).unwrap();
        assert_eq!(
            mount_b.read(hb, 0, 64).unwrap(),
            format!("payload-{i}").as_bytes()
        );
        mount_b.close(hb).unwrap();
    }
    assert!(mount_b.lookup(d1.inode, "b1.txt").is_ok());
    assert!(mount_b.lookup(d2.inode, "b2.txt").is_ok());
}

#[test]
fn sync_mount_succeeds_when_only_a_recall_is_unhandled_and_service_is_unreachable() {
    let srv = MockVolumeServer::new(469);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(469, JobId::new(1, 1), PlacementEpoch(1)).with_max_reconnect_retries(0),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // A clean file lease (nothing written) with a recall for it already received.
    let f = mount_a
        .create(ROOT_INODE, "clean_recalled.txt", 0o644, 0, 0)
        .unwrap();
    let h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, epoch) = mount_a.file_lease(f.inode).unwrap();
    transport_a
        .state
        .lock()
        .unwrap()
        .pushed_recalls
        .push(RecallNotice::FileRecall {
            volume_id: 469,
            inode: f.inode,
            epoch,
            reason: RecallReason::ExclusiveConflict,
        });

    let unreachable = Arc::new(AtomicBool::new(true));
    let attempts: Arc<Mutex<Vec<VolumeRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let unreachable_hook = Arc::clone(&unreachable);
    let attempts_hook = Arc::clone(&attempts);
    transport_a.state.lock().unwrap().fault_decider = Some(Box::new(move |req| {
        if unreachable_hook.load(Ordering::Acquire) {
            attempts_hook.lock().unwrap().push(req.clone());
            return Some((
                FaultMode::BeforeApply,
                VolumeClientError::Disconnected("service unreachable".into()),
            ));
        }
        None
    }));

    // Nothing is unpublished, so a sync has nothing to report, whatever happened to the recall.
    mount_a
        .sync_mount()
        .expect("sync_mount fails only when something is unpublished");
    let attempted = attempts.lock().unwrap().clone();
    assert!(
        attempted.len() <= 1,
        "at most one failed attempt for the queued recall, got: {attempted:?}"
    );
    assert!(
        !attempted
            .iter()
            .any(|req| matches!(req, VolumeRequest::Publish { .. })),
        "nothing to publish: {attempted:?}"
    );

    // Service recovers: the stop path converges with the handle closed.
    unreachable.store(false, Ordering::Release);
    mount_a.close(h).unwrap();
    mount_a
        .flush_all_and_release_idle()
        .expect("stop must succeed after service recovers");
    let snap = mount_a.export_mount_state();
    assert!(snap.dirty_inodes.is_empty(), "{snap:?}");
    assert!(snap.held_file_leases.is_empty(), "{snap:?}");
    assert!(snap.open_handles.is_empty(), "{snap:?}");
    assert_eq!(mount_a.debug_recall_state_counts(), (0, 0, 0, 0, 0));
}

#[test]
fn release_idle_leases_rules_stale_epoch_errors_and_short_circuit() {
    use std::sync::atomic::AtomicBool;

    struct ScriptedReleaseTransport {
        inner: Arc<MockVolumeServer>,
        stale_dir: Mutex<Option<InodeId>>,
        fail_file_io: Mutex<Option<InodeId>>,
        fail_publish: AtomicBool,
        disconnected: AtomicBool,
        release_attempts: Mutex<Vec<InodeId>>,
    }

    impl VolumeTransport for ScriptedReleaseTransport {
        fn send_request(
            &self,
            envelope: VolumeRequestEnvelope,
        ) -> Result<VolumeResponse, VolumeClientError> {
            match &envelope.request {
                VolumeRequest::ReleaseDirLease { dir_inode, .. } => {
                    self.release_attempts.lock().unwrap().push(*dir_inode);
                }
                VolumeRequest::ReleaseLease { inode, .. } => {
                    self.release_attempts.lock().unwrap().push(*inode);
                }
                _ => {}
            }
            if self.disconnected.load(Ordering::Relaxed) {
                return Err(VolumeClientError::Disconnected("service down".into()));
            }
            match &envelope.request {
                VolumeRequest::Publish { .. } if self.fail_publish.load(Ordering::Relaxed) => {
                    return Err(VolumeClientError::Remote {
                        code: rvisor_warden_volume::wire_code::IO,
                        message: "injected publish failure".into(),
                    });
                }
                VolumeRequest::ReleaseDirLease { dir_inode, epoch }
                    if *self.stale_dir.lock().unwrap() == Some(*dir_inode) =>
                {
                    return Err(VolumeClientError::StaleLeaseEpoch {
                        inode: *dir_inode,
                        expected: Some(*epoch + 1),
                        provided: *epoch,
                    });
                }
                VolumeRequest::ReleaseLease { inode, .. }
                    if *self.fail_file_io.lock().unwrap() == Some(*inode) =>
                {
                    return Err(VolumeClientError::Remote {
                        code: rvisor_warden_volume::wire_code::IO,
                        message: format!("injected release failure for {inode}"),
                    });
                }
                _ => {}
            }
            self.inner.send_request(envelope)
        }
    }

    let srv = MockVolumeServer::new(469);
    let blobs = MockBlobStore::new();
    let transport = Arc::new(ScriptedReleaseTransport {
        inner: Arc::clone(&srv),
        stale_dir: Mutex::new(None),
        fail_file_io: Mutex::new(None),
        fail_publish: AtomicBool::new(false),
        disconnected: AtomicBool::new(false),
        release_attempts: Mutex::new(Vec::new()),
    });
    let mount = SharedVolumeMount::mount(
        MountConfig::new(469, JobId::new(1, 1), PlacementEpoch(1)),
        Arc::clone(&transport),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // 1. Directory leases: one with pending batch (must stay), one empty (must release),
    //    one empty whose ReleaseDirLease gets StaleLeaseEpoch (counts as released).
    let d_busy = mount.mkdir(ROOT_INODE, "d_busy", 0o755, 0, 0).unwrap();
    let d_empty = mount.mkdir(ROOT_INODE, "d_empty", 0o755, 0, 0).unwrap();
    let d_stale = mount.mkdir(ROOT_INODE, "d_stale", 0o755, 0, 0).unwrap();
    mount.acquire_dir_lease(d_busy.inode).unwrap();
    mount
        .create(d_busy.inode, "batched.txt", 0o644, 0, 0)
        .unwrap();
    mount.acquire_dir_lease(d_empty.inode).unwrap();
    mount.acquire_dir_lease(d_stale.inode).unwrap();
    *transport.stale_dir.lock().unwrap() = Some(d_stale.inode);

    // 2. File leases across every busy / idle condition:
    let f_write = mount.create(ROOT_INODE, "f_write", 0o644, 0, 0).unwrap();
    let h_write = mount
        .open(f_write.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();

    let f_mmap = mount.create(ROOT_INODE, "f_mmap", 0o644, 0, 0).unwrap();
    let h_mmap = mount
        .open(f_mmap.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount.mmap_shared_writable(f_mmap.inode).unwrap();
    mount.close(h_mmap).unwrap();

    let f_lock = mount.create(ROOT_INODE, "f_lock", 0o644, 0, 0).unwrap();
    let h_lock = mount
        .open(f_lock.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    assert_eq!(
        mount
            .lock(f_lock.inode, 1, LockKind::Exclusive, 0, 16)
            .unwrap(),
        LockResult::Acquired
    );
    mount.close(h_lock).unwrap();

    let f_dirty = mount.create(ROOT_INODE, "f_dirty", 0o644, 0, 0).unwrap();
    let h_dirty = mount
        .open(f_dirty.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount.write(h_dirty, 0, b"still-dirty").unwrap();
    // Simulate a failed close so the file stays closed with dirty pages + held lease.
    transport.fail_publish.store(true, Ordering::Relaxed);
    assert!(mount.close(h_dirty).is_err());
    transport.fail_publish.store(false, Ordering::Relaxed);

    // Also test a file lease held with only a read-only handle open, plus an already-unlinked
    // dirty inode whose dirty pages drop cleanly on last close / release_idle_leases.
    let f_ro = mount.create(ROOT_INODE, "f_ro", 0o644, 0, 0).unwrap();
    let h_ro_w = mount.open(f_ro.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let h_ro_r = mount.open(f_ro.inode, OpenFlags::READ_ONLY).unwrap();
    *transport.fail_file_io.lock().unwrap() = Some(f_ro.inode);
    assert!(mount.close(h_ro_w).is_err());
    *transport.fail_file_io.lock().unwrap() = None;
    mount.release_idle_leases().unwrap();
    assert!(
        mount.file_lease(f_ro.inode).is_none(),
        "file lease with only a read-only handle open must be released"
    );
    mount.close(h_ro_r).unwrap();

    // Check state after the first `release_idle_leases()`:
    // - d_empty & d_stale released (stale epoch counted as released, 0 pending releases)
    // - d_busy kept (non-empty batch)
    // - f_write, f_mmap, f_lock, f_dirty all kept
    let snap = mount.export_mount_state();
    assert!(
        snap.held_dir_leases
            .iter()
            .any(|d| d.root_dir == d_busy.inode)
    );
    assert!(
        !snap
            .held_dir_leases
            .iter()
            .any(|d| d.root_dir == d_empty.inode)
    );
    assert!(
        !snap
            .held_dir_leases
            .iter()
            .any(|d| d.root_dir == d_stale.inode)
    );
    for busy_ino in [f_write.inode, f_mmap.inode, f_lock.inode, f_dirty.inode] {
        assert!(
            mount.file_lease(busy_ino).is_some(),
            "busy inode {busy_ino} must keep its file lease"
        );
    }
    assert_eq!(mount.debug_recall_state_counts().4, 0);

    // 3. Non-transport failure on one lease continues releasing other idle leases and reports first.
    let d1 = mount.mkdir(ROOT_INODE, "d_err1", 0o755, 0, 0).unwrap();
    let d2 = mount.mkdir(ROOT_INODE, "d_err2", 0o755, 0, 0).unwrap();
    mount.acquire_dir_lease(d1.inode).unwrap();
    mount.acquire_dir_lease(d2.inode).unwrap();
    // Create an idle file whose lease is queued as a failing ReleaseLease via fail_file_io:
    let f_fail = mount.create(ROOT_INODE, "f_fail", 0o644, 0, 0).unwrap();
    let hf = mount
        .open(f_fail.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    *transport.fail_file_io.lock().unwrap() = Some(f_fail.inode);
    assert!(mount.close(hf).is_err());
    // Pending release for f_fail fails with Remote(IO), but d1 and d2 MUST still be released!
    let err = mount.release_idle_leases().unwrap_err();
    assert!(matches!(err, VolumeClientError::Remote { .. }), "{err:?}");
    let snap = mount.export_mount_state();
    assert!(!snap.held_dir_leases.iter().any(|d| d.root_dir == d1.inode));
    assert!(!snap.held_dir_leases.iter().any(|d| d.root_dir == d2.inode));
    assert_eq!(mount.debug_recall_state_counts().4, 1);

    // Retry after clearing the injected IO error confirms the pending release.
    *transport.fail_file_io.lock().unwrap() = None;
    mount.release_idle_leases().unwrap();
    assert_eq!(mount.debug_recall_state_counts().4, 0);

    // 4. Transport-wide failure stops after ONE attempt across multiple empty dir leases,
    //    records the unconfirmed release in pending_releases, and succeeds on recovery.
    let d3 = mount.mkdir(ROOT_INODE, "d_disc1", 0o755, 0, 0).unwrap();
    let d4 = mount.mkdir(ROOT_INODE, "d_disc2", 0o755, 0, 0).unwrap();
    let d5 = mount.mkdir(ROOT_INODE, "d_disc3", 0o755, 0, 0).unwrap();
    mount.acquire_dir_lease(d3.inode).unwrap();
    mount.acquire_dir_lease(d4.inode).unwrap();
    mount.acquire_dir_lease(d5.inode).unwrap();

    transport.release_attempts.lock().unwrap().clear();
    transport.disconnected.store(true, Ordering::Relaxed);
    let err = mount.release_idle_leases().unwrap_err();
    assert!(
        matches!(err, VolumeClientError::Disconnected(_)),
        "expected Disconnected, got: {err:?}"
    );
    let distinct_attempts: std::collections::BTreeSet<InodeId> = transport
        .release_attempts
        .lock()
        .unwrap()
        .iter()
        .copied()
        .collect();
    assert_eq!(
        distinct_attempts,
        std::collections::BTreeSet::from([d3.inode]),
        "release_idle_leases must stop after 1 transport-wide failure and make zero attempts for d4/d5"
    );
    assert_eq!(mount.debug_recall_state_counts().4, 1);
    let mid_snap = mount.export_mount_state();
    assert!(
        mid_snap
            .held_dir_leases
            .iter()
            .any(|d| d.root_dir == d4.inode)
    );
    assert!(
        mid_snap
            .held_dir_leases
            .iter()
            .any(|d| d.root_dir == d5.inode)
    );

    transport.disconnected.store(false, Ordering::Relaxed);
    mount.release_idle_leases().unwrap();
    assert_eq!(mount.debug_recall_state_counts().4, 0);
    let snap = mount.export_mount_state();
    for dir_ino in [d3.inode, d4.inode, d5.inode] {
        assert!(!snap.held_dir_leases.iter().any(|d| d.root_dir == dir_ino));
    }

    // 5. Clean up busy resources and confirm everything releases cleanly.
    mount.close(h_write).unwrap();
    mount.munmap_shared(f_mmap.inode).unwrap();
    mount.unlock(f_lock.inode, 1, 0, 16).unwrap();
    mount.flush_all_and_release_idle().unwrap();
    let final_snap = mount.export_mount_state();
    assert!(final_snap.held_dir_leases.is_empty(), "{final_snap:?}");
    assert!(final_snap.held_file_leases.is_empty(), "{final_snap:?}");
    assert!(final_snap.dirty_inodes.is_empty(), "{final_snap:?}");
    assert!(final_snap.open_handles.is_empty(), "{final_snap:?}");
}

#[test]
fn concurrent_failing_opens_on_uncached_inode_release_orphaned_session_epoch() {
    let srv = MockVolumeServer::new(481);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(481, JobId::new(1, 1), PlacementEpoch(1))
                .with_max_reconnect_retries(0),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(481, JobId::new(2, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Create the file from `mount_b` so `f.inode` is uncached on `mount_a`.
    let f = mount_b
        .create(ROOT_INODE, "uncached.txt", 0o644, 0, 0)
        .unwrap();
    assert!(mount_a.cached_attr(f.inode).is_none());

    let a_in_getattr = SyncTestLatch::new();
    let allow_a_getattr_fail = SyncTestLatch::new();
    {
        let entered = Arc::clone(&a_in_getattr);
        let allow = Arc::clone(&allow_a_getattr_fail);
        let mut st = transport_a.state.lock().unwrap();
        st.on_before_getattr = Some(Box::new(move || {
            entered.signal();
            allow.wait("allow Open A Getattr failure");
        }));
        st.getattr_faults.push_back((
            FaultMode::BeforeApply,
            VolumeClientError::PermissionDenied("injected getattr failure for Open A".into()),
        ));
    }

    let mount_a_1 = Arc::clone(&mount_a);
    let open_a = thread::spawn(move || mount_a_1.open(f.inode, OpenFlags::EXCLUSIVE_WRITE));

    // Wait until Open A has acquired epoch E (tracked in session) and entered Getattr.
    a_in_getattr.wait("Open A entered Getattr after acquiring write lease");
    assert!(
        srv.has_file_lease(f.inode, JobId::new(1, 1)),
        "Open A must have acquired a file lease on the service before Getattr"
    );

    let b_in_acquire = SyncTestLatch::new();
    let allow_b_acquire_fail = SyncTestLatch::new();
    {
        let entered = Arc::clone(&b_in_acquire);
        let allow = Arc::clone(&allow_b_acquire_fail);
        let mut st = transport_a.state.lock().unwrap();
        st.on_before_acquire_file = Some(Box::new(move || {
            entered.signal();
            allow.wait("allow Open B AcquireLease failure");
        }));
        st.acquire_file_faults.push_back((
            FaultMode::BeforeApply,
            VolumeClientError::PermissionDenied("injected acquire failure for Open B".into()),
        ));
    }

    let mount_a_2 = Arc::clone(&mount_a);
    let open_b = thread::spawn(move || mount_a_2.open(f.inode, OpenFlags::EXCLUSIVE_WRITE));

    // Wait until Open B is also inside `InFlightAcquireGuard` (`in_flight_acquires == 2`).
    b_in_acquire.wait("Open B entered AcquireLease while Open A is in flight");

    // Let Open A fail first: its `release_file_lease_if_idle(Some(E))` sees `in_flight_acquires == 1`
    // and skips release.
    allow_a_getattr_fail.signal();
    assert!(
        open_a.join().unwrap().is_err(),
        "Open A must fail on injected Getattr error"
    );

    // Now let Open B fail: its `maybe_release_idle_lease` must fall back to the session's
    // tracked file lease epoch for the uncached inode and release E!
    allow_b_acquire_fail.signal();
    assert!(
        open_b.join().unwrap().is_err(),
        "Open B must fail on injected AcquireLease error"
    );

    assert!(
        !mount_a.may_hold_any_lease(),
        "session must not retain an orphaned file lease epoch after both opens fail"
    );
    assert!(
        mount_a.export_mount_state().held_file_leases.is_empty(),
        "held_file_leases must be empty"
    );
    assert!(
        !srv.has_file_lease(f.inode, JobId::new(1, 1)),
        "service must not retain an orphaned file lease after both opens fail"
    );
}
