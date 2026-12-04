use crate::harness::*;

#[test]
fn sparse_holes_partial_extent_rmw_and_truncate() {
    let srv = MockVolumeServer::new(11);
    let blobs = MockBlobStore::new();

    let mount = SharedVolumeMount::mount(
        MountConfig::new(11, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let attr = mount.create(ROOT_INODE, "sparse.dat", 0o644, 0, 0).unwrap();
    let h = mount.open(attr.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();

    // Write at offset 8192 leaving [0..8192) as a sparse hole.
    mount.write(h, 8192, b"0123456789abcdef").unwrap();
    let full = mount.read(h, 0, 8208).unwrap();
    assert_eq!(full.len(), 8208);
    assert!(full[..8192].iter().all(|&b| b == 0));
    assert_eq!(&full[8192..8208], b"0123456789abcdef");
    mount.close(h).unwrap();

    // Re-open on a fresh mount, perform partial-page RMW at [8196..8200], then close.
    let mount2 = SharedVolumeMount::mount(
        MountConfig::new(11, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let h2 = mount2.open(attr.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount2.write(h2, 8196, b"WXYZ").unwrap();
    assert_eq!(mount2.read(h2, 8192, 16).unwrap(), b"0123WXYZ89abcdef");
    mount2.close(h2).unwrap();

    // Verify published RMW + truncate shrinking cleanly.
    let h3 = mount.open(attr.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    assert_eq!(mount.read(h3, 8192, 16).unwrap(), b"0123WXYZ89abcdef");
    mount.truncate(attr.inode, 8200).unwrap();
    assert_eq!(mount.read(h3, 8192, 16).unwrap(), b"0123WXYZ");

    // Publish write at offset 0 (size 4) must NOT lower file size below 8200 (`B:F14.4`).
    mount.write(h3, 0, b"HEAD").unwrap();
    mount.close(h3).unwrap();

    let h4 = mount2.open(attr.inode, OpenFlags::READ_ONLY).unwrap();
    let final_bytes = mount2.read(h4, 0, 9000).unwrap();
    assert_eq!(final_bytes.len(), 8200);
    assert_eq!(&final_bytes[0..4], b"HEAD");
    assert!(final_bytes[4..8192].iter().all(|&b| b == 0));
    assert_eq!(&final_bytes[8192..8200], b"0123WXYZ");
    mount2.close(h4).unwrap();
}

#[test]
fn concurrent_same_extent_writers_policy_comparison_and_disjoint_rebase() {
    // Helper: two live SharedWrite mounts each lock and write a disjoint 256-byte slot inside
    // page 0 (`[0..256)` vs `[256..512)`), then A unlocks first (v1 -> v2) and B unlocks second.
    let run_two_writer_case =
        |policy: ExtentConflictPolicy| -> (Result<(), VolumeClientError>, Vec<u8>) {
            let srv = MockVolumeServer::new(101);
            let blobs = MockBlobStore::new();

            let mount_a = SharedVolumeMount::mount(
                MountConfig::new(101, JobId::new(0, 1), PlacementEpoch(1))
                    .with_extent_conflict_policy(policy),
                Arc::clone(&srv),
                Arc::clone(&blobs),
                Arc::clone(&blobs),
            )
            .unwrap();
            let mount_b = SharedVolumeMount::mount(
                MountConfig::new(101, JobId::new(0, 2), PlacementEpoch(1))
                    .with_extent_conflict_policy(policy),
                Arc::clone(&srv),
                Arc::clone(&blobs),
                Arc::clone(&blobs),
            )
            .unwrap();

            // Seed 512-byte file at extent version 1.
            let attr = mount_a
                .create(ROOT_INODE, "slots.bin", 0o644, 0, 0)
                .unwrap();
            let h_init = mount_a
                .open(attr.inode, OpenFlags::EXCLUSIVE_WRITE)
                .unwrap();
            mount_a.write(h_init, 0, &vec![b'0'; 512]).unwrap();
            mount_a.close(h_init).unwrap();

            // Both mounts open concurrently under SharedWrite and take disjoint POSIX byte-range locks.
            let h_a = mount_a.open(attr.inode, OpenFlags::SHARED_WRITE).unwrap();
            let h_b = mount_b.open(attr.inode, OpenFlags::SHARED_WRITE).unwrap();
            assert_eq!(
                mount_a
                    .lock(attr.inode, 1, LockKind::Exclusive, 0, 256)
                    .unwrap(),
                LockResult::Acquired
            );
            assert_eq!(
                mount_b
                    .lock(attr.inode, 2, LockKind::Exclusive, 256, 256)
                    .unwrap(),
                LockResult::Acquired
            );

            // Both buffer disjoint sub-page writes based on extent version 1.
            mount_a.write(h_a, 0, &vec![b'A'; 256]).unwrap();
            mount_b.write(h_b, 256, &vec![b'B'; 256]).unwrap();

            // A publishes first (v1 -> v2), then B unlocks/publishes against stale base v1.
            mount_a.unlock(attr.inode, 1, 0, 256).unwrap();
            let b_res = mount_b.unlock(attr.inode, 2, 256, 256);

            let reader = SharedVolumeMount::mount(
                MountConfig::new(101, JobId::new(0, 3), PlacementEpoch(1)),
                Arc::clone(&srv),
                Arc::clone(&blobs),
                Arc::clone(&blobs),
            )
            .unwrap();
            let h_r = reader.open(attr.inode, OpenFlags::READ_ONLY).unwrap();
            let final_bytes = reader.read(h_r, 0, 512).unwrap();
            reader.close(h_r).unwrap();
            (b_res, final_bytes)
        };

    // 1. FailClosed: B fails with ExtentVersionConflict(1 vs 2); A's bytes stay intact.
    let (res_fail, bytes_fail) = run_two_writer_case(ExtentConflictPolicy::FailClosed);
    assert!(
        matches!(
            res_fail,
            Err(VolumeClientError::ExtentVersionConflict {
                file_offset: 0,
                expected: 1,
                actual: 2,
                ..
            })
        ),
        "FailClosed must reject stale base version, got {res_fail:?}"
    );
    assert_eq!(&bytes_fail[0..256], &vec![b'A'; 256][..]);
    assert_eq!(&bytes_fail[256..512], &vec![b'0'; 256][..]);

    // 2. LastPublishWins: B succeeds but SILENTLY CLOBBERS A's [0..256) back to stale '0's!
    let (res_lpw, bytes_lpw) = run_two_writer_case(ExtentConflictPolicy::LastPublishWins);
    assert!(res_lpw.is_ok());
    assert_eq!(&bytes_lpw[0..256], &vec![b'0'; 256][..]);
    assert_eq!(&bytes_lpw[256..512], &vec![b'B'; 256][..]);

    // 3. RebaseSubPage (default): B rebases ONLY [256..512) onto v2; BOTH slots survive intact!
    let (res_rebase, bytes_rebase) = run_two_writer_case(ExtentConflictPolicy::RebaseSubPage);
    assert!(
        res_rebase.is_ok(),
        "RebaseSubPage must succeed: {res_rebase:?}"
    );
    assert_eq!(&bytes_rebase[0..256], &vec![b'A'; 256][..]);
    assert_eq!(&bytes_rebase[256..512], &vec![b'B'; 256][..]);

    // 4. Multi-threaded 4-sandbox stress test on 4 disjoint 256-byte slots inside page 0.
    let srv = MockVolumeServer::new(102);
    let blobs = MockBlobStore::new();
    let seed = SharedVolumeMount::mount(
        MountConfig::new(102, JobId::new(0, 10), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let attr = seed
        .create(ROOT_INODE, "four-slots.bin", 0o644, 0, 0)
        .unwrap();
    let h_seed = seed.open(attr.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    seed.write(h_seed, 0, &vec![0u8; 1024]).unwrap();
    seed.close(h_seed).unwrap();

    let barrier = Arc::new(std::sync::Barrier::new(4));
    let mut handles = Vec::new();
    for slot in 0u64..4 {
        let srv_t = Arc::clone(&srv);
        let blobs_t = Arc::clone(&blobs);
        let barrier_t = Arc::clone(&barrier);
        let inode = attr.inode;
        handles.push(thread::spawn(move || {
            let mount = SharedVolumeMount::mount(
                MountConfig::new(102, JobId::new(0, 20 + slot), PlacementEpoch(1))
                    .with_extent_conflict_policy(ExtentConflictPolicy::RebaseSubPage),
                srv_t,
                Arc::clone(&blobs_t),
                blobs_t,
            )
            .unwrap();
            let h = mount.open(inode, OpenFlags::SHARED_WRITE).unwrap();
            for round in 1u8..=8 {
                let off = slot * 256;
                assert_eq!(
                    mount
                        .lock(inode, 100 + slot, LockKind::Exclusive, off, 256)
                        .unwrap(),
                    LockResult::Acquired
                );
                let fill = (slot as u8) * 16 + round;
                mount.write(h, off, &vec![fill; 256]).unwrap();
                barrier_t.wait();
                mount.unlock(inode, 100 + slot, off, 256).unwrap();
                barrier_t.wait();
            }
            mount.close(h).unwrap();
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let hr = seed.open(attr.inode, OpenFlags::READ_ONLY).unwrap();
    let final_page = seed.read(hr, 0, 1024).unwrap();
    seed.close(hr).unwrap();
    for slot in 0usize..4 {
        let expected_fill = (slot as u8) * 16 + 8;
        assert_eq!(
            &final_page[slot * 256..(slot + 1) * 256],
            &vec![expected_fill; 256][..],
            "slot {slot} lost its final write"
        );
    }
}

#[test]
fn idle_release_timeout_after_commit_drops_local_lease_and_stops_polling() {
    let srv = MockVolumeServer::new(201);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(201, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(201, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount_a.create(ROOT_INODE, "f.txt", 0o644, 0, 0).unwrap();
    let h_a = mount_a.open(file.inode, OpenFlags::READ_WRITE).unwrap();
    mount_a.write(h_a, 0, b"v1").unwrap();

    // ReleaseLease commits on server, then reply times out before Mount A sees Unit.
    transport_a
        .state
        .lock()
        .unwrap()
        .release_file_faults
        .push_back((FaultMode::AfterApply, VolumeClientError::Timeout));
    assert_eq!(mount_a.close(h_a), Err(VolumeClientError::Timeout));
    assert!(
        mount_a.file_lease(file.inode).is_none(),
        "local lease must be unusable once ReleaseLease has been attempted"
    );
    assert!(mount_a.session().held_leases().is_empty());

    // Mount B writes v2 (no recall because server already committed A's release) and takes a
    // service-level exclusive lock on [0..4096).
    let h_b = mount_b.open(file.inode, OpenFlags::READ_WRITE).unwrap();
    mount_b.write(h_b, 0, b"v2-from-b").unwrap();
    mount_b.close(h_b).unwrap();
    assert_eq!(
        mount_b
            .lock(file.inode, 77, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );

    // Mount A opens READ_ONLY: must revalidate from service and see v2 (not stale v1).
    let h_a_ro = mount_a.open(file.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_a.read(h_a_ro, 0, 64).unwrap(), b"v2-from-b");
    mount_a.close(h_a_ro).unwrap();

    // Mount A tries to lock: must NOT grant a local lock from cache; must hit service and contend.
    assert_eq!(
        mount_a
            .lock(file.inode, 88, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Contended
    );

    // Next poll retries the pending ReleaseLease (server answers StaleLeaseEpoch), clearing it;
    // polling then stops.
    let polls_before = count_poll_recalls_on(&srv);
    let releases_before = srv
        .rpc_log()
        .iter()
        .filter(|r| matches!(r.request, VolumeRequest::ReleaseLease { .. }))
        .count();
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    let releases_after = srv
        .rpc_log()
        .iter()
        .filter(|r| matches!(r.request, VolumeRequest::ReleaseLease { .. }))
        .count();
    assert_eq!(
        releases_after,
        releases_before + 1,
        "poll_and_handle_recalls(true) must retry the unconfirmed ReleaseLease"
    );
    assert_eq!(count_poll_recalls_on(&srv), polls_before);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_before);

    mount_b.unlock(file.inode, 77, 0, 4096).unwrap();
}

#[test]
fn open_failed_fetch_getattr_does_not_leave_held_lease() {
    let srv = MockVolumeServer::new(208);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(208, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(208, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Create file via Mount B so Mount A does NOT have it cached (need_attr == true in open()).
    let file = mount_b
        .create(ROOT_INODE, "uncached.txt", 0o644, 0, 0)
        .unwrap();

    // Fail Getattr once with Timeout right after Mount A's AcquireLease succeeds.
    transport_a
        .state
        .lock()
        .unwrap()
        .getattr_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));

    assert_eq!(
        mount_a.open(file.inode, OpenFlags::READ_WRITE),
        Err(VolumeClientError::Timeout)
    );
    assert!(mount_a.file_lease(file.inode).is_none());
    assert!(
        mount_a.session().held_leases().is_empty(),
        "failed fetch_getattr in open() must not leave a tracked lease in session"
    );
    assert!(
        !srv.has_file_lease(file.inode, job_a),
        "failed fetch_getattr in open() must release the acquired lease on the server"
    );

    // Mount B can acquire Exclusive immediately, and Mount A sends zero PollRecalls.
    let hb = mount_b
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_b.close(hb).unwrap();

    let polls_before = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_before);
}

#[test]
fn concurrent_open_racing_idle_release_gets_new_epoch() {
    let srv = MockVolumeServer::new(213);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 1);

    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(213, job, PlacementEpoch(1)),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    let file = mount
        .create(ROOT_INODE, "race_idle.txt", 0o644, 0, 0)
        .unwrap();
    let h1 = mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, e1) = mount.file_lease(file.inode).unwrap();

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
    mount.close(h1).unwrap();

    let (h2, lease_after) = hook_out
        .lock()
        .unwrap()
        .take()
        .expect("on_before_release_file hook must have run");
    let (_, e2) = lease_after.expect("concurrent open must hold a lease");
    assert_ne!(e2, e1);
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
        .expect("ReleaseLease(E1) must precede AcquireLease");
    let acq_idx = slice
        .iter()
        .position(|r| matches!(r.request, VolumeRequest::AcquireLease { inode, .. } if inode == file.inode))
        .expect("AcquireLease must run after ReleaseLease(E1)");
    assert!(first_rel_idx < acq_idx);

    assert_eq!(
        mount.file_lease(file.inode),
        Some((LeaseMode::Exclusive, e2))
    );
    assert_eq!(srv.file_lease_epoch(file.inode, job), Some(e2));

    mount.write(h2, 0, b"written-under-e2").unwrap();
    mount.close(h2).unwrap();
    assert!(!srv.has_file_lease(file.inode, job));

    // Also verify that if the outer releaser's ReleaseLease(E3) fails with Timeout AFTER the
    // concurrent open flusher already confirmed E3, E3 is NOT re-inserted into pending_releases.
    let h3 = mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, e3) = mount.file_lease(file.inode).unwrap();
    let mount_hook2 = Arc::clone(&mount);
    let transport_hook2 = Arc::clone(&transport);
    let hook_out2 = Arc::new(Mutex::new(None));
    let hook_out2_clone = Arc::clone(&hook_out2);
    transport.state.lock().unwrap().on_before_release_file = Some(Box::new(move || {
        let h4 = mount_hook2.open(ino, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        let lease_after = mount_hook2.file_lease(ino);
        // Inject Timeout for the outer releaser's ReleaseLease(E3) after open already confirmed E3.
        transport_hook2
            .state
            .lock()
            .unwrap()
            .release_file_faults
            .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
        *hook_out2_clone.lock().unwrap() = Some((h4, lease_after));
    }));

    assert_eq!(mount.close(h3), Err(VolumeClientError::Timeout));
    let (h4, lease_after2) = hook_out2.lock().unwrap().take().unwrap();
    let (_, e4) = lease_after2.unwrap();
    assert!(e4 > e3);
    assert_eq!(srv.file_lease_epoch(file.inode, job), Some(e4));

    mount.close(h4).unwrap();
    assert!(!srv.has_file_lease(file.inode, job));

    // Polling must not retry already-confirmed E3 and must send zero PollRecalls.
    let log_start = srv.rpc_log().len();
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert!(
        srv.rpc_log()[log_start..].is_empty(),
        "already-confirmed E3 must not be re-inserted into pending_releases after outer timeout"
    );
}

#[test]
fn concurrent_shared_write_open_racing_idle_release_keeps_server_lease() {
    let srv = MockVolumeServer::new(214);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 1);

    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(214, job, PlacementEpoch(1)),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    let file = mount
        .create(ROOT_INODE, "race_shared.txt", 0o644, 0, 0)
        .unwrap();
    let h1 = mount.open(file.inode, OpenFlags::SHARED_WRITE).unwrap();
    let (mode1, e1) = mount.file_lease(file.inode).unwrap();
    assert_eq!(mode1, LeaseMode::SharedWrite);

    // While a second SHARED_WRITE open has entered InFlightAcquireGuard, passed
    // flush_pending_releases_for_target, and received E1 back from the service, h1 closes and
    // calls maybe_release_idle_lease: it must skip releasing E1 while the acquire is in flight.
    let mount_hook = Arc::clone(&mount);
    let closed_in_hook = Arc::new(Mutex::new(false));
    let closed_flag = Arc::clone(&closed_in_hook);
    transport.state.lock().unwrap().on_after_acquire_file = Some(Box::new(move |granted_ep| {
        assert_eq!(granted_ep, e1);
        mount_hook.close(h1).unwrap();
        *closed_flag.lock().unwrap() = true;
    }));

    let h2 = mount.open(file.inode, OpenFlags::SHARED_WRITE).unwrap();
    assert!(*closed_in_hook.lock().unwrap());

    assert_eq!(
        mount.file_lease(file.inode),
        Some((LeaseMode::SharedWrite, e1))
    );
    assert_eq!(
        srv.file_lease_epoch(file.inode, job),
        Some(e1),
        "maybe_release_idle_lease must not release E1 while a SharedWrite acquire is in flight"
    );

    // Subsequent write and close must publish cleanly under E1 and release it once idle.
    mount.write(h2, 0, b"shared-payload").unwrap();
    mount.close(h2).unwrap();
    assert!(!srv.has_file_lease(file.inode, job));

    let polls_before = count_poll_recalls_on(&srv);
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_before);
}

#[test]
fn open_failed_fetch_getattr_preserves_lease_shared_with_concurrent_opener() {
    let srv = MockVolumeServer::new(228);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(228, job_a, PlacementEpoch(1)),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(228, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // --- Variant A: second opener paused just before installing the lease in cache ---
    let file_a = mount_b
        .create(ROOT_INODE, "uncached_race_a.txt", 0o644, 0, 0)
        .unwrap();
    let file_a_ino = file_a.inode;

    let b_t2_paused = Arc::new(std::sync::Barrier::new(2));
    let b_t1_failed = Arc::new(std::sync::Barrier::new(2));
    let t2_handle: Arc<Mutex<Option<thread::JoinHandle<Result<_, VolumeClientError>>>>> =
        Arc::new(Mutex::new(None));

    let mount_a_for_hook = Arc::clone(&mount_a);
    let transport_for_hook = Arc::clone(&transport_a);
    let b_t2_paused_hook = Arc::clone(&b_t2_paused);
    let b_t1_failed_hook = Arc::clone(&b_t1_failed);
    let t2_handle_hook = Arc::clone(&t2_handle);

    let log_start_a = srv.rpc_log().len();
    transport_a.state.lock().unwrap().on_before_getattr = Some(Box::new(move || {
        // Install on_after_getattr for opener 2 so opener 2 pauses right before locking cache.
        let b_paused = Arc::clone(&b_t2_paused_hook);
        let b_failed = Arc::clone(&b_t1_failed_hook);
        transport_for_hook.state.lock().unwrap().on_after_getattr = Some(Box::new(move || {
            b_paused.wait();
            b_failed.wait();
        }));

        let m2 = Arc::clone(&mount_a_for_hook);
        let jh = thread::spawn(move || m2.open(file_a_ino, OpenFlags::EXCLUSIVE_WRITE));
        *t2_handle_hook.lock().unwrap() = Some(jh);

        // Wait until opener 2 has received e1 + Getattr and is paused before cache install.
        b_t2_paused_hook.wait();

        // Fail opener 1's Getattr with Timeout.
        transport_for_hook
            .state
            .lock()
            .unwrap()
            .getattr_faults
            .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    }));

    let open1_res = mount_a.open(file_a.inode, OpenFlags::EXCLUSIVE_WRITE);
    // Unblock opener 2 regardless of open1_res so the test cannot hang on failure.
    b_t1_failed.wait();
    let h2_a = t2_handle
        .lock()
        .unwrap()
        .take()
        .expect("opener 2 must have been spawned")
        .join()
        .unwrap()
        .unwrap();

    assert_eq!(open1_res, Err(VolumeClientError::Timeout));
    assert!(
        !srv.rpc_log()[log_start_a..]
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::ReleaseLease { inode, .. } if inode == file_a.inode)),
        "(Variant A) failed fetch_getattr must not send ReleaseLease while opener 2 is in flight"
    );
    let (mode_a, e_a) = mount_a
        .file_lease(file_a.inode)
        .expect("(Variant A) opener 2 must hold local lease");
    assert_eq!(mode_a, LeaseMode::Exclusive);
    assert_eq!(
        srv.file_lease_epoch(file_a.inode, job_a),
        Some(e_a),
        "(Variant A) mock must still hold epoch {e_a} for survivor"
    );
    mount_a.write(h2_a, 0, b"variant-a-ok").unwrap();
    assert_eq!(
        mount_a
            .lock(file_a.inode, 101, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );
    assert_eq!(mount_a.local_locks(file_a.inode).len(), 1);
    mount_a.unlock(file_a.inode, 101, 0, 4096).unwrap();
    mount_a.close(h2_a).unwrap();
    assert!(!srv.has_file_lease(file_a.inode, job_a));

    // --- Variant B: second opener already completed, wrote, and took a local lock ---
    let file_b = mount_b
        .create(ROOT_INODE, "uncached_race_b.txt", 0o644, 0, 0)
        .unwrap();
    let file_b_ino = file_b.inode;

    let mount_a_for_hook = Arc::clone(&mount_a);
    let transport_for_hook = Arc::clone(&transport_a);
    let h2_b_slot = Arc::new(Mutex::new(None));
    let h2_b_slot_clone = Arc::clone(&h2_b_slot);
    let log_start_b = srv.rpc_log().len();
    transport_a.state.lock().unwrap().on_before_getattr = Some(Box::new(move || {
        let h2 = mount_a_for_hook
            .open(file_b_ino, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap();
        mount_a_for_hook.write(h2, 0, b"variant-b-ok").unwrap();
        assert_eq!(
            mount_a_for_hook
                .lock(file_b_ino, 202, LockKind::Exclusive, 0, 4096)
                .unwrap(),
            LockResult::Acquired
        );
        *h2_b_slot_clone.lock().unwrap() = Some(h2);
        transport_for_hook
            .state
            .lock()
            .unwrap()
            .getattr_faults
            .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    }));

    assert_eq!(
        mount_a.open(file_b.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::Timeout)
    );
    let h2_b = h2_b_slot
        .lock()
        .unwrap()
        .take()
        .expect("opener 2 must have completed in hook");
    assert!(
        !srv.rpc_log()[log_start_b..]
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::ReleaseLease { inode, .. } if inode == file_b.inode)),
        "(Variant B) failed fetch_getattr must not send ReleaseLease when opener 2 holds the lease"
    );
    let (mode_b, e_b) = mount_a
        .file_lease(file_b.inode)
        .expect("(Variant B) survivor must keep local lease");
    assert_eq!(mode_b, LeaseMode::Exclusive);
    assert_eq!(
        srv.file_lease_epoch(file_b.inode, job_a),
        Some(e_b),
        "(Variant B) mock must still hold epoch {e_b} for survivor"
    );
    let locks_b = mount_a.local_locks(file_b.inode);
    assert_eq!(locks_b.len(), 1);
    assert_eq!(locks_b[0].owner, 202);
    assert_eq!(
        mount_a.dirty_bytes(file_b.inode),
        b"variant-b-ok".len() as u64
    );

    mount_a.unlock(file_b.inode, 202, 0, 4096).unwrap();
    mount_a.close(h2_b).unwrap();
    assert!(!srv.has_file_lease(file_b.inode, job_a));

    let hb_ro = mount_b.open(file_b.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(hb_ro, 0, 64).unwrap(), b"variant-b-ok");
    mount_b.close(hb_ro).unwrap();
}

#[test]
fn concurrent_reopen_if_unchanged_sends_single_open_session_and_stores_current_id() {
    let srv = MockVolumeServer::new(340);
    let transport = ReopenGateTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 40);

    let (session, _) = VolumeSession::open(
        340,
        job,
        PlacementEpoch(1),
        Vec::new(),
        Arc::clone(&transport),
    )
    .unwrap();
    let session = Arc::new(session);
    let initial_sid = session.info().session_id;
    assert_eq!(srv.active_session_id(job), Some(initial_sid));

    // Arm gate so both worker threads fail on `initial_sid` simultaneously, and pause the
    // first OpenSession after server execution so the second thread reaches reopen_lock
    // while the first OpenSession is in flight.
    {
        let mut st = transport.state.lock().unwrap();
        st.fail_gate_target = 2;
        st.fail_gate_arrived = 0;
        st.pause_next_open = true;
        st.release_open = false;
        st.open_calls = 0;
        st.open_max_concurrent = 0;
    }

    let s1 = Arc::clone(&session);
    let t1 = thread::spawn(move || s1.call(VolumeRequest::Getattr { inode: ROOT_INODE }));
    let s2 = Arc::clone(&session);
    let t2 = thread::spawn(move || s2.call(VolumeRequest::Getattr { inode: ROOT_INODE }));

    // Wait until the winning thread's OpenSession has executed on the mock and paused.
    transport.wait_cond(Duration::from_secs(5), "first reopen paused", |st| {
        st.open_paused_count == 1
    });
    // Give the losing thread time to reach `reopen_if_unchanged` and block on `reopen_lock`.
    thread::sleep(Duration::from_millis(50));
    {
        let mut st = transport.state.lock().unwrap();
        assert_eq!(
            st.open_calls, 1,
            "second thread must wait on reopen_lock and not send a concurrent OpenSession"
        );
        assert_eq!(st.open_max_concurrent, 1);
        st.release_open = true;
        transport.cv.notify_all();
    }

    let r1 = join_with_timeout(t1, Duration::from_secs(5), "worker t1").unwrap();
    let r2 = join_with_timeout(t2, Duration::from_secs(5), "worker t2").unwrap();
    assert!(matches!(r1, VolumeResponse::Getattr { .. }));
    assert!(matches!(r2, VolumeResponse::Getattr { .. }));

    let st = transport.state.lock().unwrap();
    assert_eq!(
        st.open_calls, 1,
        "exactly one OpenSession must be sent when two threads fail on the same session"
    );
    assert_eq!(st.open_max_concurrent, 1);
    drop(st);

    let stored_sid = session.info().session_id;
    assert_ne!(stored_sid, initial_sid);
    assert_eq!(
        Some(stored_sid),
        srv.active_session_id(job),
        "stored session_id must match the service's current active session"
    );

    // Subsequent call succeeds without another OpenSession.
    assert!(matches!(
        session
            .call(VolumeRequest::Getattr { inode: ROOT_INODE })
            .unwrap(),
        VolumeResponse::Getattr { .. }
    ));
    assert_eq!(transport.state.lock().unwrap().open_calls, 1);
}

#[test]
fn finding1_setattr_size_none_does_not_truncate_other_mount() {
    for b_grows in [true, false] {
        for trigger in [
            CleanupTrigger::SyncMount,
            CleanupTrigger::FlushAllAndReleaseIdle,
            CleanupTrigger::CloseWriteHandle,
            CleanupTrigger::Unlock,
        ] {
            let srv = MockVolumeServer::new(410);
            let blobs = MockBlobStore::new();
            let mount_a = SharedVolumeMount::mount(
                MountConfig::new(410, JobId::new(1, 1), PlacementEpoch(1)),
                Arc::clone(&srv),
                Arc::clone(&blobs),
                Arc::clone(&blobs),
            )
            .unwrap();
            let mount_b = SharedVolumeMount::mount(
                MountConfig::new(410, JobId::new(1, 2), PlacementEpoch(1)),
                Arc::clone(&srv),
                Arc::clone(&blobs),
                Arc::clone(&blobs),
            )
            .unwrap();

            let initial_bytes = if b_grows {
                vec![0x11u8; 100]
            } else {
                vec![0x33u8; 8192]
            };
            let f = mount_b
                .create(ROOT_INODE, "shared.bin", 0o644, 0, 0)
                .unwrap();
            let hb0 = mount_b.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
            mount_b.write(hb0, 0, &initial_bytes).unwrap();
            mount_b.close(hb0).unwrap();

            // Mount A caches f at its initial size without modifying it.
            let mut ha_write = None;
            match trigger {
                CleanupTrigger::SyncMount | CleanupTrigger::FlushAllAndReleaseIdle => {
                    assert_eq!(
                        mount_a.getattr(f.inode).unwrap().size,
                        initial_bytes.len() as u64
                    );
                }
                CleanupTrigger::CloseWriteHandle => {
                    let h = mount_a.open(f.inode, OpenFlags::SHARED_WRITE).unwrap();
                    ha_write = Some(h);
                }
                CleanupTrigger::Unlock => {
                    let h = mount_a.open(f.inode, OpenFlags::SHARED_WRITE).unwrap();
                    ha_write = Some(h);
                    assert_eq!(
                        mount_a
                            .lock(f.inode, 77, LockKind::Exclusive, 0, 16)
                            .unwrap(),
                        LockResult::Acquired
                    );
                }
            }

            // Mount B grows (100 -> 8192) or shrinks (8192 -> 100) and closes.
            let expected = if b_grows {
                let hb = mount_b.open(f.inode, OpenFlags::SHARED_WRITE).unwrap();
                let grown = vec![0x22u8; 8192];
                mount_b.write(hb, 0, &grown).unwrap();
                mount_b.close(hb).unwrap();
                grown
            } else {
                mount_b.truncate(f.inode, 100).unwrap();
                vec![0x33u8; 100]
            };

            let truncates_before = count_truncates_on(&srv, f.inode);

            // Mount A chmods (setattr with size: None).
            let attr_after_chmod = mount_a
                .setattr(f.inode, Some(0o600), None, None, None, None, None)
                .unwrap();
            assert_eq!(attr_after_chmod.size, expected.len() as u64);

            // Trigger Mount A's cleanup path.
            match trigger {
                CleanupTrigger::SyncMount => {
                    mount_a.sync_mount().unwrap();
                }
                CleanupTrigger::FlushAllAndReleaseIdle => {
                    mount_a.flush_all_and_release_idle().unwrap();
                }
                CleanupTrigger::CloseWriteHandle => {
                    mount_a.close(ha_write.take().unwrap()).unwrap();
                }
                CleanupTrigger::Unlock => {
                    mount_a.unlock(f.inode, 77, 0, 16).unwrap();
                    mount_a.close(ha_write.take().unwrap()).unwrap();
                }
            }

            let ctx = format!("finding1 (b_grows={b_grows}, trigger={trigger:?})");
            assert_eq!(
                count_truncates_on(&srv, f.inode),
                truncates_before,
                "{ctx}: Mount A must NOT send Truncate after chmod"
            );
            verify_second_mount_file(&mount_b, f.inode, &expected, &ctx);
            assert_eq!(
                mount_a.getattr(f.inode).unwrap().size,
                expected.len() as u64,
                "{ctx}: Mount A must observe B's size"
            );
        }
    }
}

#[test]
fn finding2_revalidating_dirty_shared_write_after_other_mount_shrinks() {
    for path in [
        RevalidatePath::Getattr,
        RevalidatePath::Lock,
        RevalidatePath::Open,
        RevalidatePath::Lookup,
    ] {
        let srv = MockVolumeServer::new(411);
        let blobs = MockBlobStore::new();
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(411, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(411, JobId::new(1, 2), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let f = mount_b
            .create(ROOT_INODE, "shrink_dirty.bin", 0o644, 0, 0)
            .unwrap();
        let hb = mount_b.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        let mut init = vec![0xAAu8; 8192];
        init[4096..8192].fill(0xBB);
        mount_b.write(hb, 0, &init).unwrap();
        mount_b.close(hb).unwrap();

        // Mount A opens with SharedWrite and dirties only [0..10) on page 0.
        let ha = mount_a.open(f.inode, OpenFlags::SHARED_WRITE).unwrap();
        mount_a.write(ha, 0, &[0xCCu8; 10]).unwrap();

        // Mount B shrinks f from 8192 to 4096 (page 0's extent version does not change).
        mount_b.truncate(f.inode, 4096).unwrap();
        let truncates_before = count_truncates_on(&srv, f.inode);

        // Mount A revalidates before publishing.
        let mut extra_ro = None;
        match path {
            RevalidatePath::Getattr => {
                let _ = mount_a.getattr(f.inode).unwrap();
            }
            RevalidatePath::Lock => {
                assert_eq!(
                    mount_a
                        .lock(f.inode, 88, LockKind::Exclusive, 0, 16)
                        .unwrap(),
                    LockResult::Acquired
                );
                mount_a.unlock(f.inode, 88, 0, 16).unwrap();
            }
            RevalidatePath::Open => {
                extra_ro = Some(mount_a.open(f.inode, OpenFlags::READ_ONLY).unwrap());
            }
            RevalidatePath::Lookup => {
                let _ = mount_a.lookup(ROOT_INODE, "shrink_dirty.bin").unwrap();
            }
        }

        // Publish Mount A's dirty page.
        mount_a.close(ha).unwrap();
        if let Some(hro) = extra_ro {
            mount_a.close(hro).unwrap();
        }
        mount_a.sync_mount().unwrap();

        let ctx = format!("finding2 (revalidate={path:?})");
        assert_eq!(
            count_truncates_on(&srv, f.inode),
            truncates_before,
            "{ctx}: publishing a dirty page must NOT send a size-raising Truncate"
        );
        let mut expected = vec![0xAAu8; 4096];
        expected[..10].fill(0xCC);
        verify_second_mount_file(&mount_b, f.inode, &expected, &ctx);
    }

    // Companion check: when Mount A's dirty page genuinely lies beyond B's shrink
    // (12288 -> 4096, A wrote [8192..8202)), Publish extends the file to 8202 without Truncate.
    {
        let srv = MockVolumeServer::new(412);
        let blobs = MockBlobStore::new();
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(412, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(412, JobId::new(1, 2), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let f = mount_b
            .create(ROOT_INODE, "shrink_dirty_ext.bin", 0o644, 0, 0)
            .unwrap();
        let hb = mount_b.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount_b.write(hb, 0, &vec![0x11u8; 12288]).unwrap();
        mount_b.close(hb).unwrap();

        let ha = mount_a.open(f.inode, OpenFlags::SHARED_WRITE).unwrap();
        mount_a.write(ha, 8192, &[0xDDu8; 10]).unwrap();

        mount_b.truncate(f.inode, 4096).unwrap();
        let truncates_before = count_truncates_on(&srv, f.inode);
        let _ = mount_a.getattr(f.inode).unwrap();
        mount_a.close(ha).unwrap();
        mount_a.sync_mount().unwrap();

        assert_eq!(count_truncates_on(&srv, f.inode), truncates_before);
        // Page 8192 was a partial write on top of pre-shrink page 2 (valid_len = 4096 -> 12288),
        // or if base_version matched 0 after hole, server size reflects the published extent end.
        // Here page 8192 had base_version 1 while server truncated it to version 0, so RebaseSubPage
        // rebases [0..10) onto empty server hole (len=10) -> file size becomes 8202!
        let mut expected = vec![0u8; 8202];
        expected[..4096].fill(0x11);
        expected[8192..8202].fill(0xDD);
        verify_second_mount_file(
            &mount_b,
            f.inode,
            &expected,
            "finding2 legitimate dirty extension after shrink",
        );
    }
}

#[test]
fn finding3_sequence_b_no_stale_publish_truncate() {
    let srv = MockVolumeServer::new(417);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(417, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(417, JobId::new(1, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let f = mount_b
        .create(ROOT_INODE, "seq_b.bin", 0o644, 0, 0)
        .unwrap();
    mount_b.truncate(f.inode, 4096).unwrap();

    // Mount A holds a SharedWrite lease at size 4096; B shrinks to 100; A chmods.
    let ha = mount_a.open(f.inode, OpenFlags::SHARED_WRITE).unwrap();
    mount_b.truncate(f.inode, 100).unwrap();
    mount_a
        .setattr(f.inode, Some(0o600), None, None, None, None, None)
        .unwrap();

    let trunc_entered = SyncTestLatch::new();
    let release_trunc = SyncTestLatch::new();
    let _release_guard = SignalOnDrop(Arc::clone(&release_trunc));
    let trunc_hit = Arc::new(AtomicBool::new(false));
    {
        let entered = Arc::clone(&trunc_entered);
        let release = Arc::clone(&release_trunc);
        let hit = Arc::clone(&trunc_hit);
        transport_a.state.lock().unwrap().on_before_truncate = Some(Box::new(move || {
            hit.store(true, Ordering::Release);
            entered.signal();
            release.wait("release stale Truncate in Sequence B");
        }));
    }

    let t1_done = SyncTestLatch::new();
    let m1 = Arc::clone(&mount_a);
    let t1_done_c = Arc::clone(&t1_done);
    let t1 = thread::spawn(move || {
        let res = m1.publish_dirty(f.inode);
        t1_done_c.signal();
        res
    });

    // Wait until either Thread 1 enters a deferred Truncate (at 8c3587a2) or finishes without one.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !trunc_hit.load(Ordering::Acquire) {
        if *t1_done.ready.lock().unwrap() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for Thread 1 in Sequence B"
        );
        thread::sleep(Duration::from_millis(1));
    }

    // Clear any unused hook so Thread 2's legitimate truncate proceeds immediately.
    transport_a.state.lock().unwrap().on_before_truncate = None;

    // Thread 2 writes 8192 bytes and publishes.
    let new_data = vec![0x77u8; 8192];
    mount_a.write(ha, 0, &new_data).unwrap();
    mount_a.publish_dirty(f.inode).unwrap();

    // Release Thread 1 if it was paused inside a deferred Truncate.
    release_trunc.signal();
    t1.join().unwrap().unwrap();

    assert!(
        !trunc_hit.load(Ordering::Acquire),
        "Sequence B: publish_inode_internal must never send a deferred Truncate"
    );
    verify_second_mount_file(&mount_b, f.inode, &new_data, "Sequence B");
    mount_a.close(ha).unwrap();
}

#[test]
fn finding5_getattr_returns_local_size_for_non_exclusive_dirty_inode() {
    let srv = MockVolumeServer::new(419);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(419, JobId::new(1, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let f = mount_a
        .create(ROOT_INODE, "shared_dirty.bin", 0o644, 0, 0)
        .unwrap();

    // 1. SharedWrite lease with unpublished extending write: getattr must return 5000, not 0.
    let ha = mount_a.open(f.inode, OpenFlags::SHARED_WRITE).unwrap();
    mount_a.write(ha, 0, &[0xABu8; 5000]).unwrap();
    assert_eq!(mount_a.cached_attr(f.inode).unwrap().size, 5000);
    assert_eq!(
        mount_a.getattr(f.inode).unwrap().size,
        5000,
        "finding5: getattr under SharedWrite must return local_size (5000)"
    );

    // 2. After restore_clone (unleased dirty inode): getattr must return 5000, not 0.
    let snap = mount_a.export_mount_state();
    let clone = SharedVolumeMount::restore_clone(
        &snap,
        JobId::new(2, 1),
        PlacementEpoch(2),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    assert_eq!(
        clone.getattr(f.inode).unwrap().size,
        5000,
        "finding5: getattr on cloned unleased dirty inode must return local_size (5000)"
    );

    // 3. After file lease revocation preserving dirty pages: getattr must return 5000, not 0.
    srv.force_revoke_file_lease(f.inode, JobId::new(1, 1));
    let _ = mount_a.publish_dirty(f.inode); // marks lease revoked preserving dirty
    assert!(mount_a.is_lease_revoked(f.inode));
    assert_eq!(
        mount_a.getattr(f.inode).unwrap().size,
        5000,
        "finding5: getattr after lease revocation must return local_size (5000)"
    );

    mount_a.close(ha).unwrap();
}

#[test]
fn publish_ephemeral_lease_released_on_upload_error_and_unexpected_response() {
    // (a) Dirty-snapshot upload failure after acquiring an ephemeral lease releases the lease,
    //     while a pre-existing lease held before publish is NOT released on upload failure.
    {
        let srv = MockVolumeServer::new(470);
        let blobs = MockBlobStore::new();
        let uploader = FailingBlobUploader::new(Arc::clone(&blobs));

        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(470, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&uploader),
            Arc::clone(&blobs),
        )
        .unwrap();

        let f = mount_a
            .create(ROOT_INODE, "ephemeral_upload_fail.bin", 0o644, 0, 0)
            .unwrap();
        let ha = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount_a.write(ha, 0, b"ephemeral-dirty-payload").unwrap();

        // Snapshot dirty state into a clone mount (which holds NO lease for `f.inode`).
        let snap = mount_a.export_mount_state();
        let clone = SharedVolumeMount::restore_clone(
            &snap,
            JobId::new(2, 1),
            PlacementEpoch(2),
            Arc::clone(&srv),
            Arc::clone(&uploader),
            Arc::clone(&blobs),
        )
        .unwrap();

        // First verify that when `mount_a` ALREADY holds a lease, an upload failure during
        // `publish_dirty` does NOT release `mount_a`'s existing lease.
        let held_before = mount_a
            .file_lease(f.inode)
            .expect("mount_a must hold write lease");
        uploader.set_fail_uploads(true);
        let err_existing = mount_a.publish_dirty(f.inode).unwrap_err();
        assert!(matches!(err_existing, VolumeClientError::BlobIo(_)));
        assert_eq!(
            mount_a.file_lease(f.inode),
            Some(held_before),
            "pre-existing lease must not be released on upload error"
        );

        // Revoke `mount_a`'s lease on the service without publishing (so extent version stays 0)
        // so `clone` can acquire an ephemeral lease and reach `upload_dirty_snapshots`.
        srv.force_revoke_file_lease(f.inode, JobId::new(1, 1));

        // Attempt an unleased publish from `clone` while uploads fail.
        let log_start = srv.rpc_log().len();
        let err = clone.publish_dirty(f.inode).unwrap_err();
        assert!(
            matches!(err, VolumeClientError::BlobIo(_)),
            "expected BlobIo error, got {err:?}"
        );

        let rpcs = &srv.rpc_log()[log_start..];
        assert!(
            rpcs.iter()
                .any(|r| matches!(r.request, VolumeRequest::AcquireLease { inode, .. } if inode == f.inode)),
            "expected ephemeral AcquireLease RPC, got {rpcs:?}"
        );
        assert!(
            rpcs.iter()
                .any(|r| matches!(r.request, VolumeRequest::ReleaseLease { inode, .. } if inode == f.inode)),
            "ephemeral lease must be released when dirty upload fails, got {rpcs:?}"
        );
        assert!(
            clone.file_lease(f.inode).is_none(),
            "clone must not retain ephemeral lease after upload failure"
        );
        assert!(
            !clone.may_hold_any_lease(),
            "clone session must not keep tracking released ephemeral lease"
        );

        // Service must immediately grant a fresh lease to another mount with no conflict/recall.
        uploader.set_fail_uploads(false);
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(470, JobId::new(1, 2), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let hb = mount_b
            .open(f.inode, OpenFlags::EXCLUSIVE_WRITE)
            .expect("service must grant lease immediately after ephemeral release");
        mount_b.close(hb).unwrap();
    }

    // (b) Unexpected `VolumeResponse` variant for `Publish` after acquiring an ephemeral lease
    //     also releases the ephemeral lease instead of leaking it until recall expiry.
    {
        struct UnexpectedPublishTransport {
            inner: Arc<MockVolumeServer>,
            inject_unexpected: AtomicBool,
        }

        impl VolumeTransport for UnexpectedPublishTransport {
            fn send_request(
                &self,
                envelope: VolumeRequestEnvelope,
            ) -> Result<VolumeResponse, VolumeClientError> {
                if self.inject_unexpected.load(Ordering::Acquire)
                    && matches!(envelope.request, VolumeRequest::Publish { .. })
                {
                    return Ok(VolumeResponse::Unit);
                }
                self.inner.send_request(envelope)
            }
        }

        let srv = MockVolumeServer::new(471);
        let blobs = MockBlobStore::new();
        let transport = Arc::new(UnexpectedPublishTransport {
            inner: Arc::clone(&srv),
            inject_unexpected: AtomicBool::new(false),
        });

        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(471, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let f = mount_a
            .create(ROOT_INODE, "ephemeral_unexpected_resp.bin", 0o644, 0, 0)
            .unwrap();
        let ha = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount_a.write(ha, 0, b"unexpected-resp-dirty").unwrap();

        let snap = mount_a.export_mount_state();
        srv.force_revoke_file_lease(f.inode, JobId::new(1, 1));

        let clone = SharedVolumeMount::restore_clone(
            &snap,
            JobId::new(2, 1),
            PlacementEpoch(2),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        transport.inject_unexpected.store(true, Ordering::Release);
        let log_start = srv.rpc_log().len();
        let err = clone.publish_dirty(f.inode).unwrap_err();
        assert!(
            matches!(err, VolumeClientError::UnexpectedResponse("Publish")),
            "expected UnexpectedResponse(\"Publish\"), got {err:?}"
        );

        let rpcs = &srv.rpc_log()[log_start..];
        assert!(
            rpcs.iter()
                .any(|r| matches!(r.request, VolumeRequest::AcquireLease { inode, .. } if inode == f.inode)),
            "expected ephemeral AcquireLease RPC, got {rpcs:?}"
        );
        assert!(
            rpcs.iter()
                .any(|r| matches!(r.request, VolumeRequest::ReleaseLease { inode, .. } if inode == f.inode)),
            "ephemeral lease must be released on unexpected Publish response, got {rpcs:?}"
        );
        assert!(clone.file_lease(f.inode).is_none());
        assert!(!clone.may_hold_any_lease());

        // Another mount can immediately acquire the lease without conflict/recall.
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(471, JobId::new(1, 2), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let hb = mount_b
            .open(f.inode, OpenFlags::EXCLUSIVE_WRITE)
            .expect("service must grant lease immediately after ephemeral release");
        mount_b.close(hb).unwrap();
    }
}

#[test]
fn sparse_2200_page_unleased_publish_with_expected_base_versions_chunks_within_relay_limit() {
    let server = MockVolumeServer::new(13);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(13, JobId::new(0, 1), PlacementEpoch(1))
            .with_extent_conflict_policy(ExtentConflictPolicy::FailClosed),
        Arc::clone(&server),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(13, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&server),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let ino = mount_a
        .create(ROOT_INODE, "sparse_unleased.bin", 0o644, 0, 0)
        .unwrap()
        .inode;
    let h = mount_a.open(ino, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let num_pages = 2200usize;
    for i in 0..num_pages {
        let off = (i as u64) * 8192;
        mount_a.write(h, off, &[(i % 239) as u8; 4096]).unwrap();
    }
    let published_bytes = mount_a.publish_dirty(ino).unwrap();
    assert_eq!(published_bytes, (num_pages * 4096) as u64);
    assert!(!mount_a.has_unpublished_state(ino));
    mount_a.close(h).unwrap();

    let mut publish_rpcs = 0usize;
    for call in server.rpc_log() {
        let frame_len = VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 1,
            seq: 1,
            request: call.request.clone(),
        })
        .encode_frame(1)
        .unwrap()
        .len();
        assert!(
            frame_len <= rvisor_warden_volume::transport::MAX_RELAY_FRAME_LEN,
            "RPC frame {frame_len} exceeded MAX_RELAY_FRAME_LEN"
        );
        if let VolumeRequest::Publish {
            expected_base_versions,
            ..
        } = &call.request
        {
            publish_rpcs += 1;
            assert!(
                expected_base_versions.is_some(),
                "FailClosed policy must send expected_base_versions"
            );
        }
    }
    assert!(
        publish_rpcs >= 2,
        "2,200 non-coalescible pages with expected_base_versions must chunk into >= 2 Publish RPCs, got {publish_rpcs}"
    );

    let attr_b = mount_b.lookup(ROOT_INODE, "sparse_unleased.bin").unwrap();
    assert_eq!(attr_b.size, ((num_pages - 1) as u64) * 8192 + 4096);
    let hb = mount_b.open(attr_b.inode, OpenFlags::READ_ONLY).unwrap();
    for i in [0usize, 500, 1600, 1650, 2199] {
        let off = (i as u64) * 8192;
        assert_eq!(
            mount_b.read(hb, off, 4096).unwrap(),
            vec![(i % 239) as u8; 4096]
        );
    }
    mount_b.close(hb).unwrap();
}

#[test]
fn extent_pagination_getattr_and_acquire_lease_reassemble_all_pages() {
    let srv = MockVolumeServer::new(490);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(490, JobId::new(1, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(490, JobId::new(2, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let f = mount_a
        .create(ROOT_INODE, "paged.bin", 0o644, 0, 0)
        .unwrap();
    let hw = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    for i in 0..10usize {
        mount_a
            .write(hw, (i as u64) * 8192, &[(i as u8) + 1; 4096])
            .unwrap();
    }
    mount_a.publish_dirty(f.inode).unwrap();
    mount_a.close(hw).unwrap();
    mount_a.release_idle_leases().unwrap();

    // Force small 3-extent pages -> 10 extents require 1 initial reply + 3 GetExtents RPCs.
    srv.state.lock().unwrap().max_extents_per_page = Some(3);
    srv.state.lock().unwrap().rpc_log.clear();

    // 1. Read-only open exercises Getattr + GetExtents pagination.
    let hr = mount_b.open(f.inode, OpenFlags::READ_ONLY).unwrap();
    for i in 0..10usize {
        let got = mount_b.read(hr, (i as u64) * 8192, 4096).unwrap();
        assert_eq!(got, vec![(i as u8) + 1; 4096], "page {i} mismatch");
    }
    let get_extents_ro = srv
        .state
        .lock()
        .unwrap()
        .rpc_log
        .iter()
        .filter(|r| matches!(r.request, VolumeRequest::GetExtents { .. }))
        .count();
    assert_eq!(get_extents_ro, 3);
    mount_b.close(hr).unwrap();

    // 2. Write open exercises AcquireLease + GetExtents pagination.
    srv.state.lock().unwrap().rpc_log.clear();
    let hbw = mount_b.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let get_extents_rw = srv
        .state
        .lock()
        .unwrap()
        .rpc_log
        .iter()
        .filter(|r| matches!(r.request, VolumeRequest::GetExtents { .. }))
        .count();
    assert_eq!(get_extents_rw, 3);
    assert_eq!(mount_b.read(hbw, 9 * 8192, 4096).unwrap(), vec![10u8; 4096]);
    mount_b.close(hbw).unwrap();
    mount_b.release_idle_leases().unwrap();
}

#[test]
fn acquire_lease_mid_pagination_error_releases_newly_granted_lease() {
    let srv = MockVolumeServer::new(491);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(491, JobId::new(1, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(491, JobId::new(2, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let f = mount_a
        .create(ROOT_INODE, "midfail.bin", 0o644, 0, 0)
        .unwrap();
    let hw = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    for i in 0..5usize {
        mount_a.write(hw, (i as u64) * 8192, &[0x55; 4096]).unwrap();
    }
    mount_a.publish_dirty(f.inode).unwrap();
    mount_a.close(hw).unwrap();
    mount_a.release_idle_leases().unwrap();

    {
        let mut st = srv.state.lock().unwrap();
        st.max_extents_per_page = Some(2);
        st.get_extents_overrides
            .push_back(Err(VolumeClientError::PermissionDenied(
                "injected GetExtents failure".into(),
            )));
    }

    let err = mount_b
        .open(f.inode, OpenFlags::EXCLUSIVE_WRITE)
        .expect_err("mid-pagination GetExtents failure must fail open");
    assert!(matches!(err, VolumeClientError::PermissionDenied(_)));
    assert!(
        !mount_b.may_hold_any_lease(),
        "mount_b must release newly acquired lease when continuation GetExtents fails"
    );
    assert!(
        !srv.has_file_lease(f.inode, JobId::new(2, 1)),
        "service must not keep an orphaned file lease after mid-pagination failure"
    );
}

#[test]
fn extent_pagination_rejects_malformed_empty_or_non_ascending_pages() {
    let srv = MockVolumeServer::new(492);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(492, JobId::new(1, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(492, JobId::new(2, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let f = mount_a
        .create(ROOT_INODE, "malformed.bin", 0o644, 0, 0)
        .unwrap();
    let hw = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    for i in 0..4usize {
        mount_a.write(hw, (i as u64) * 8192, &[0x33; 4096]).unwrap();
    }
    mount_a.publish_dirty(f.inode).unwrap();
    mount_a.close(hw).unwrap();
    mount_a.release_idle_leases().unwrap();

    let first_ext = srv.state.lock().unwrap().inodes[&f.inode]
        .extents
        .values()
        .next()
        .unwrap()
        .clone();

    // 1. Empty page with has_more=true fails closed.
    {
        let mut st = srv.state.lock().unwrap();
        st.max_extents_per_page = Some(2);
        st.get_extents_overrides
            .push_back(Ok(VolumeResponse::Extents {
                size: 4 * 8192,
                extents: Vec::new(),
                has_more: true,
            }));
    }
    let err1 = mount_b
        .open(f.inode, OpenFlags::READ_ONLY)
        .expect_err("empty page with has_more=true must fail closed");
    assert!(matches!(err1, VolumeClientError::InconsistentState(_)));

    // 2. Non-ascending offset (repeats offset 0 after page 1 ended at 8192) fails closed.
    {
        let mut st = srv.state.lock().unwrap();
        st.get_extents_overrides
            .push_back(Ok(VolumeResponse::Extents {
                size: 4 * 8192,
                extents: vec![first_ext],
                has_more: false,
            }));
    }
    let err2 = mount_b
        .open(f.inode, OpenFlags::READ_ONLY)
        .expect_err("non-ascending extent offset must fail closed");
    assert!(matches!(err2, VolumeClientError::InconsistentState(_)));
}
